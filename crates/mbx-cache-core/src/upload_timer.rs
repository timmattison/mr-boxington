//! Times out a blob upload that has stopped moving, rather than a slow one.
//!
//! reqwest's read timeout runs once from the start of a request until the
//! response head, so it bounds how long a whole request body takes to send.
//! Blobs go up to hundreds of megabytes, and on a slow link a healthy upload
//! takes longer than any timeout short enough to notice a dead server. Blob
//! uploads therefore go through a client without that timeout, and are bounded
//! here by the time since the connection last took a piece of the body. The
//! last piece gets more time, because the client cannot see it arrive.

use crate::TransientRequest;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use jdx_err::Result;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// The largest piece an in-memory body is handed over in, so that sending one
/// shows progress too.
const CHUNK_BYTES: usize = 64 * 1024;

/// How many idle timeouts an upload may wait for the response head after the
/// last piece of its body.
///
/// The socket buffers then still hold up to about 6 MiB, and nothing shows
/// them drain. At the default idle timeout of 30 seconds, this is 2 minutes,
/// so 6 MiB need a link of about 0.42 Mbit/s.
///
/// The wait does not depend on how fast the upload went: a body that fits in
/// the buffers only shows how fast those fill, and a link can slow down.
const IDLE_TIMEOUTS_AFTER_BODY: u32 = 4;

/// The progress of one upload attempt.
pub(crate) struct UploadTimer {
    idle: Duration,
    /// When the upload last moved, shared with the newest body only. After a
    /// 401, the connection can still hold an earlier one.
    progressed_at: Mutex<Arc<Mutex<Instant>>>,
}

impl UploadTimer {
    pub(crate) fn new(idle: Duration) -> Self {
        Self {
            idle,
            progressed_at: Mutex::new(Arc::new(Mutex::new(Instant::now()))),
        }
    }

    /// Record that the upload moved.
    fn progressed(&self) {
        *self.progressed_at.lock().unwrap().lock().unwrap() = Instant::now();
    }

    /// When the upload last moved.
    fn progressed_at(&self) -> Instant {
        *self.progressed_at.lock().unwrap().lock().unwrap()
    }

    /// A request body that records each piece the connection takes from it.
    pub(crate) fn stream<S>(&self, stream: S) -> reqwest::Body
    where
        S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    {
        let progressed_at = Arc::new(Mutex::new(Instant::now()));
        *self.progressed_at.lock().unwrap() = Arc::clone(&progressed_at);
        reqwest::Body::wrap_stream(stream.inspect(move |_| {
            *progressed_at.lock().unwrap() = Instant::now();
        }))
    }

    /// A request body over bytes already in memory. It has no known length, so
    /// the request must set `Content-Length` itself.
    pub(crate) fn bytes(&self, mut bytes: Bytes) -> reqwest::Body {
        self.stream(futures_util::stream::iter(std::iter::from_fn(move || {
            (!bytes.is_empty()).then(|| Ok(bytes.split_to(bytes.len().min(CHUNK_BYTES))))
        })))
    }

    /// How long the upload may go without progress now.
    fn limit(&self) -> Duration {
        // The body holds `progressed_at` until the connection has taken its
        // last piece and drops it.
        if Arc::strong_count(&self.progressed_at.lock().unwrap()) > 1 {
            self.idle
        } else {
            self.idle.saturating_mul(IDLE_TIMEOUTS_AFTER_BODY)
        }
    }

    /// Run `attempt`, failing it once nothing has progressed for the idle
    /// timeout. That covers connecting and each piece of the request body.
    ///
    /// A piece counts when the connection takes it, not when the server reads
    /// it, so nothing counts while the socket buffers drain after the last
    /// piece. The wait for the response head therefore gets
    /// [`IDLE_TIMEOUTS_AFTER_BODY`] idle timeouts, counted from the last piece.
    /// A healthy upload still fails if its link needs longer than that to drain
    /// them, and a server that stops after the last piece is found that late.
    ///
    /// It does not cover the response body. The upload client has no read
    /// timeout, so whoever reads one has to bound each piece of it.
    pub(crate) async fn bound<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.progressed();
        let mut attempt = std::pin::pin!(attempt);
        loop {
            let deadline = self.progressed_at() + self.limit();
            if let Ok(result) = tokio::time::timeout_at(deadline, attempt.as_mut()).await {
                return result;
            }
            let limit = self.limit();
            if self.progressed_at().elapsed() >= limit {
                return Err(jdx_err::Report::new(TransientRequest::Other(
                    "the upload stopped making progress",
                ))
                .wrap_err(format!("upload made no progress for {limit:?}")));
            }
        }
    }
}

/// The next piece of an error response's body, or `None` once it ends, fails,
/// or sends nothing for `idle`.
pub(crate) async fn diagnostic_chunk(
    response: &mut reqwest::Response,
    idle: Duration,
) -> Option<Bytes> {
    tokio::time::timeout(idle, response.chunk())
        .await
        .ok()?
        .ok()?
}

#[cfg(test)]
mod tests {
    use super::test_server::{ANSWER_LIMIT, IDLE};
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_attempt_that_still_has_its_body_fails_after_one_idle_timeout() {
        let timer = UploadTimer::new(IDLE);
        let body = timer.bytes(Bytes::from_static(b"never taken"));
        let started_at = Instant::now();

        let error = timer
            .bound(async move {
                let _body = body;
                std::future::pending::<Result<()>>().await
            })
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("no progress for 60s"),
            "{error:?}"
        );
        assert_eq!(started_at.elapsed(), IDLE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_sent_again_gets_the_full_limit_after_its_last_piece() {
        let timer = UploadTimer::new(IDLE);
        // The server refused the first request before it had read the body, and
        // that connection still holds the rest.
        let _refused = timer.bytes(Bytes::from_static(b"never taken"));
        let body = timer.bytes(Bytes::from_static(b"taken"));
        let started_at = Instant::now();

        let error = timer
            .bound(async move {
                drop(body);
                std::future::pending::<Result<()>>().await
            })
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("no progress for 240s"),
            "{error:?}"
        );
        assert_eq!(started_at.elapsed(), ANSWER_LIMIT);
    }
}

#[cfg(test)]
pub(crate) mod test_server {
    use std::future::Future;
    use std::io::{BufRead, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;
    use tokio::time::Instant;
    use url::Url;

    const MIB: usize = 1024 * 1024;

    /// The idle timeout of the tests that move the clock.
    pub(crate) const IDLE: Duration = Duration::from_secs(60);

    /// How much a paced upload sends. At [`PER_MIB`] it takes 256 seconds of
    /// the test's clock.
    pub(crate) const PACED_BYTES: usize = 32 * MIB;

    /// How far the clock moves for each MiB of a paced upload. The timer cannot
    /// see the server read what the socket buffers hold, so those must hold
    /// less than the 7.5 MiB that [`IDLE`] is worth. They held 5.4 MiB at most.
    const PER_MIB: Duration = Duration::from_secs(8);

    // A paced upload outlasts both limits. The client may hand over the whole
    // body before it looks at its timer, and would then miss that a piece did
    // not count as progress.
    const _: () = assert!(
        PER_MIB.as_secs() * (PACED_BYTES / MIB) as u64 > ANSWER_LIMIT.as_secs(),
        "raise PACED_BYTES: a paced upload must take longer than ANSWER_LIMIT"
    );

    /// How long an upload may wait for the server after its last piece.
    pub(crate) const ANSWER_LIMIT: Duration = Duration::from_secs(4 * 60);

    /// How far from [`ANSWER_LIMIT`] the server answers or gives up. Timers are
    /// only exact to the millisecond.
    const ANSWER_MARGIN: Duration = Duration::from_secs(1);

    /// How far the clock moves before each of the four pieces of a receipt.
    /// Together they take longer than [`IDLE`], and two of them do not.
    const PER_RECEIPT_PIECE: Duration = Duration::from_secs(25);

    /// The receive buffer of the server, small so that an upload cannot hide
    /// in the socket buffers. Left alone, it grows to as much as 32 MiB on
    /// Linux, and the send buffer grows with it.
    const RECEIVE_BUFFER_BYTES: u32 = 256 * 1024;

    /// How long the server waits for the client in real time. The client's own
    /// timeouts cannot end a hang, because their clock stands still.
    const HANG: Duration = Duration::from_secs(120);

    /// The clock of the current test, which only the server moves.
    ///
    /// How long the machine takes for an upload then has no effect on what the
    /// client's timeouts see.
    #[derive(Clone)]
    pub(crate) struct TestClock {
        runtime: tokio::runtime::Handle,
        started_at: Instant,
        /// How often the client has run until it had nothing left to do.
        client_runs: Arc<(Mutex<u64>, Condvar)>,
    }

    impl TestClock {
        /// Stop the clock of this test's runtime.
        pub(crate) fn stop() -> Self {
            tokio::time::pause();
            Self {
                runtime: tokio::runtime::Handle::current(),
                started_at: Instant::now(),
                client_runs: Arc::default(),
            }
        }

        /// How far the server has moved the clock.
        pub(crate) fn elapsed(&self) -> Duration {
            self.started_at.elapsed()
        }

        /// Run the client side of a test.
        pub(crate) async fn run<T: Send + 'static>(
            &self,
            client: impl Future<Output = T> + Send + 'static,
        ) -> T {
            // A runtime with nothing to do moves a stopped clock to its next
            // timer, and waiting for the server counts as nothing to do. It
            // does not while a blocking task runs.
            let (release, held) = std::sync::mpsc::channel::<()>();
            let hold = tokio::task::spawn_blocking(move || {
                let _ = held.recv();
            });
            let client_runs = Arc::clone(&self.client_runs);
            let mut client = Box::pin(client);
            // A task of its own runs only when something it waits for happens.
            let result = tokio::spawn(std::future::poll_fn(move |context| {
                let polled = client.as_mut().poll(context);
                *client_runs.0.lock().unwrap() += 1;
                client_runs.1.notify_all();
                polled
            }))
            .await
            .unwrap();
            drop(release);
            hold.await.unwrap();
            result
        }

        /// Move the clock on, from the server's thread.
        fn advance(&self, by: Duration) {
            self.runtime.block_on(tokio::time::advance(by));
        }

        /// Let the client act on each timeout that the clock has passed.
        ///
        /// Without this, a response could reach it first and hide the timeout.
        fn let_timeouts_pass(&self) {
            // An idle runtime looks at its timers only once it is woken. A task
            // that yields runs again after that, and after the tasks whose
            // timeouts have passed. It is canceled if the test has ended.
            let looked = self.runtime.spawn(tokio::task::yield_now());
            let _ = self.runtime.block_on(looked);
        }

        /// Do what the client waits for, then wait until it has run.
        fn until_client_runs(&self, action: impl FnOnce()) {
            let (runs, changed) = &*self.client_runs;
            let before = *runs.lock().unwrap();
            action();
            let (_runs, waited) = changed
                .wait_timeout_while(runs.lock().unwrap(), HANG, |runs| *runs == before)
                .unwrap();
            assert!(!waited.timed_out(), "the client never took what was sent");
        }
    }

    /// What the server does with a blob upload.
    #[derive(Clone)]
    pub(crate) enum OnUpload {
        /// Take it, moving the clock on by [`PER_MIB`], then store it.
        Pace(TestClock),
        /// Take it, then store it just within [`ANSWER_LIMIT`]. The client
        /// cannot tell this from the last of its data taking that long to
        /// arrive: it has given its last piece, and sees nothing until the
        /// response.
        DrainSlowly(TestClock),
        /// Take it, then never answer, moving the clock on past
        /// [`ANSWER_LIMIT`].
        NeverAnswer(TestClock),
        /// Stop reading after the headers.
        Stall,
        /// Refuse it with a body that never arrives.
        RejectWithoutBody,
        /// Store it, then send a pack receipt in pieces, moving the clock on by
        /// [`PER_RECEIPT_PIECE`] before each.
        DribbleReceipt(TestClock),
    }

    /// A server that advertises zstd and blob pack uploads and treats every
    /// upload as `on_upload` says.
    pub(crate) fn upload_server(on_upload: OnUpload) -> Url {
        let listener = listener();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                stream.set_read_timeout(Some(HANG)).unwrap();
                let on_upload = on_upload.clone();
                std::thread::spawn(move || serve(stream, on_upload));
            }
        });
        url.parse().unwrap()
    }

    /// A listener whose connections have a receive buffer of
    /// [`RECEIVE_BUFFER_BYTES`], which has to be set before it listens.
    fn listener() -> TcpListener {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(RECEIVE_BUFFER_BYTES).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(128).unwrap().into_std().unwrap();
        listener.set_nonblocking(false).unwrap();
        listener
    }

    fn serve(stream: TcpStream, on_upload: OnUpload) {
        let mut reader = std::io::BufReader::new(stream);
        let request = line(&mut reader);
        let mut length = None;
        loop {
            let header = line(&mut reader);
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let (status, body) = if request.starts_with("GET") {
            (
                "200 OK",
                serde_json::json!({
                    "protocol": {"major": 1},
                    "features": {"blob_pack_uploads": true},
                    "compressors": ["zstd"],
                    "limits": {"max_batch_items": 100, "max_pack_bytes": 1u64 << 30},
                })
                .to_string(),
            )
        } else {
            match on_upload {
                OnUpload::Pace(clock) => {
                    take_body(&mut reader, length, |taken| {
                        clock.advance(PER_MIB.mul_f64(taken as f64 / MIB as f64));
                    });
                    clock.let_timeouts_pass();
                    if request.starts_with("POST") {
                        ("200 OK", r#"{"created":1,"existing":0}"#.to_string())
                    } else {
                        ("201 Created", String::new())
                    }
                }
                OnUpload::DrainSlowly(clock) => {
                    take_body(&mut reader, length, |_| {});
                    clock.advance(ANSWER_LIMIT - ANSWER_MARGIN);
                    clock.let_timeouts_pass();
                    ("201 Created", String::new())
                }
                OnUpload::NeverAnswer(clock) => {
                    take_body(&mut reader, length, |_| {});
                    clock.advance(ANSWER_LIMIT - ANSWER_MARGIN);
                    clock.let_timeouts_pass();
                    clock.advance(2 * ANSWER_MARGIN);
                    clock.let_timeouts_pass();
                    return;
                }
                OnUpload::DribbleReceipt(clock) => {
                    take_body(&mut reader, length, |_| {});
                    let receipt = r#"{"created":1,"existing":0}"#;
                    let mut send = |bytes: &[u8]| {
                        clock.until_client_runs(|| {
                            let _ = reader.get_mut().write_all(bytes);
                        });
                    };
                    send(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            receipt.len()
                        )
                        .as_bytes(),
                    );
                    for piece in receipt.as_bytes().chunks(receipt.len().div_ceil(4)) {
                        clock.advance(PER_RECEIPT_PIECE);
                        send(piece);
                    }
                    return;
                }
                OnUpload::Stall => {
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
                OnUpload::RejectWithoutBody => {
                    let _ = write!(
                        reader.get_mut(),
                        "HTTP/1.1 403 Forbidden\r\ncontent-length: 100\r\n\r\n"
                    );
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
            }
        };
        let _ = write!(
            reader.get_mut(),
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    fn line(reader: &mut impl BufRead) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    }

    /// Read a request body, chunked when it declared no length, calling `taken`
    /// with the size of each piece of it.
    fn take_body(reader: &mut impl BufRead, length: Option<usize>, mut taken: impl FnMut(usize)) {
        if let Some(length) = length {
            return take(reader, length, &mut taken);
        }
        loop {
            let size = usize::from_str_radix(line(reader).trim(), 16).unwrap();
            take(reader, size, &mut taken);
            // Each chunk, and the empty last one, ends in CRLF.
            take(reader, 2, &mut |_| {});
            if size == 0 {
                break;
            }
        }
    }

    fn take(reader: &mut impl Read, mut length: usize, taken: &mut impl FnMut(usize)) {
        let mut piece = vec![0; length.min(64 * 1024)];
        while length > 0 {
            let next = length.min(piece.len());
            reader.read_exact(&mut piece[..next]).unwrap();
            length -= next;
            taken(next);
        }
    }
}
