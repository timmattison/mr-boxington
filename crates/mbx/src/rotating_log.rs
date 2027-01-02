//! JSON-lines logs that keep two generations of a limited size.
use jdx_err::Result;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The size that a generation of each log of mbx stays below.
pub(crate) const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// One log, named relative to the directory that holds it.
pub(crate) struct RotatingLog {
    pub(crate) file: &'static str,
    /// Where a full `file` goes. It replaces the generation before it.
    pub(crate) previous: &'static str,
    /// Taken without waiting before a rotation. `None` for a log whose writers
    /// already hold a lock of their own.
    pub(crate) lock: Option<&'static str>,
    /// A generation stays below this size, thus the two together stay below
    /// two times this size. Only a rotation that finds `lock` held lets a file
    /// grow past it.
    pub(crate) max_bytes: u64,
}

impl RotatingLog {
    /// Append `line`, which ends with its newline, in a single O_APPEND write,
    /// and rotate first when the file has no room for it. When the file ends in
    /// a torn line, end that one first, so that a reader loses only it.
    ///
    /// Best effort: the caller decides what a line that was not written costs.
    pub(crate) fn append(&self, dir: &Path, line: &[u8]) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(self.file);
        if self.is_full(&path, line) {
            self.rotate(dir, &path, line)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        if ends_in_a_torn_line(&mut file) {
            // In one write with the line, as another writer can come between two.
            write_line(&mut file, &[b"\n", line].concat())
        } else {
            write_line(&mut file, line)
        }
    }

    /// Whether `line`, and a newline before it, takes the file at `path` to the
    /// limit. An empty file never is full, because a rotation makes no more room
    /// for a longer line.
    fn is_full(&self, path: &Path, line: &[u8]) -> bool {
        let added = line.len() as u64 + 1;
        std::fs::metadata(path).is_ok_and(|metadata| {
            metadata.len() > 0 && metadata.len().saturating_add(added) >= self.max_bytes
        })
    }

    fn rotate(&self, dir: &Path, path: &Path, line: &[u8]) -> Result<()> {
        let mut lock = self
            .lock
            .map(|name| mbx_cache_core::open_shared_lock(&dir.join(name)))
            .transpose()?;
        let held = match &mut lock {
            Some(lock) => lock.try_lock()?,
            None => true,
        };
        // Another writer may have rotated the file before this one had the lock.
        if held && self.is_full(path, line) {
            // Replaces the previous generation. A writer that already opened
            // the old inode can lose its line if another rotation overtakes it.
            std::fs::rename(path, dir.join(self.previous))?;
        }
        Ok(())
    }
}

/// Whether the last write to `file` was cut short, as a full disk does. A file
/// that cannot be read counts as whole.
fn ends_in_a_torn_line(file: &mut File) -> bool {
    let mut last = [0];
    file.seek(SeekFrom::End(-1)).is_ok() && file.read_exact(&mut last).is_ok() && last != *b"\n"
}

fn write_line(file: &mut impl Write, line: &[u8]) -> Result<()> {
    if file.write(line)? != line.len() {
        // Do not retry the record. This newline is a separate append, so a
        // concurrent writer's line can still land before it and be lost.
        let _ = file.write(b"\n");
        jdx_err::bail!("short write to an event log");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_generations_stay_below_two_times_the_limit() {
        const LIMIT: u64 = 1000;
        let log = RotatingLog {
            file: "log.jsonl",
            previous: "log.jsonl.1",
            lock: None,
            max_bytes: LIMIT,
        };
        let dir = tempfile::tempdir().unwrap();
        let bytes = |name: &str| std::fs::metadata(dir.path().join(name)).map_or(0, |m| m.len());
        let mut rotations = 0;
        for number in 0..40_usize {
            let mut line = vec![b'x'; 100 + number * 7];
            line.push(b'\n');
            let before = bytes(log.file);
            log.append(dir.path(), &line).unwrap();
            rotations += usize::from(bytes(log.file) < before);
            assert!(
                bytes(log.file) + bytes(log.previous) < 2 * LIMIT,
                "after line {number}: {} and {} bytes",
                bytes(log.file),
                bytes(log.previous)
            );
        }
        assert!(rotations > 2, "the previous generation was replaced too");
    }

    /// Accounts that share a cache through a group each rotate its logs, so each
    /// one opens the lock for writing.
    #[cfg(unix)]
    #[test]
    fn a_rotation_leaves_a_lock_that_the_group_can_open() {
        use std::os::unix::fs::PermissionsExt as _;
        // The umask belongs to the process, and other tests create files too.
        const CHILD: &str = "MBX_TEST_ROTATING_LOG_UMASK";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rotating_log::tests::a_rotation_leaves_a_lock_that_the_group_can_open",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        // SAFETY: `umask` cannot fail, and this process runs only this test.
        unsafe { libc::umask(0o002) };
        let log = RotatingLog {
            file: "log.jsonl",
            previous: "log.jsonl.1",
            lock: Some("log.lock"),
            max_bytes: 10,
        };
        let dir = tempfile::tempdir().unwrap();
        log.append(dir.path(), b"first\n").unwrap();
        log.append(dir.path(), b"second\n").unwrap();

        let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
        assert_eq!(read(log.previous), b"first\n", "the log was rotated");
        let lock = std::fs::metadata(dir.path().join("log.lock")).unwrap();
        let mode = lock.permissions().mode() & 0o777;
        assert_eq!(mode, 0o664, "the lock has the mode {mode:o}");
    }

    /// A full disk can take a part of a line and then not even its newline.
    #[test]
    fn a_torn_line_does_not_spoil_the_next_one() {
        const LIMIT: u64 = 40;
        let log = RotatingLog {
            file: "log.jsonl",
            previous: "log.jsonl.1",
            lock: None,
            max_bytes: LIMIT,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(log.file);
        std::fs::write(&path, "{\"line\":1}\n{\"li").unwrap();

        log.append(dir.path(), b"{\"line\":2}\n").unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "{\"line\":1}\n{\"li\n{\"line\":2}\n");

        // What ends a torn line counts toward the limit too.
        let line = b"{\"line\":3}\n";
        let torn = LIMIT as usize - 1 - line.len();
        std::fs::write(&path, "x".repeat(torn)).unwrap();
        log.append(dir.path(), line).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), line);
    }

    #[test]
    fn short_append_salvages_framing_without_retrying_the_record() {
        #[derive(Default)]
        struct Writer {
            bytes: Vec<u8>,
            calls: usize,
            short: Option<usize>,
            fail_newline: bool,
        }
        impl Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if bytes == b"\n" && self.fail_newline {
                    return Err(std::io::Error::other("newline failed"));
                }
                let count = self.short.take().unwrap_or(bytes.len());
                self.bytes.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Writer {
            short: Some(3),
            ..Default::default()
        };
        assert!(write_line(&mut writer, b"{\"event\":1}\n").is_err());
        assert_eq!(writer.bytes, b"{\"e\n");
        assert_eq!(writer.calls, 2);
        write_line(&mut writer, b"{\"event\":2}\n").unwrap();
        assert_eq!(writer.calls, 3);
        let last = writer.bytes.split(|b| *b == b'\n').nth(1).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(last).unwrap()["event"],
            2
        );
        let mut failed = Writer {
            short: Some(3),
            fail_newline: true,
            ..Default::default()
        };
        assert!(write_line(&mut failed, b"{\"event\":1}\n").is_err());
        assert_eq!(failed.calls, 2);
        let mut normal = Writer::default();
        write_line(&mut normal, b"{}\n").unwrap();
        assert_eq!(normal.calls, 1);
    }
}
