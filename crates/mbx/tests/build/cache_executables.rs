//! `cache_executables`: test binaries and executables stay out of the store,
//! while proc macros and build scripts obey only `cache_links`.

use super::*;

const SETTING: &str = "cache_executables";
const VARIABLE: &str = "MBX_CACHE_EXECUTABLES";

/// `mbx` with no answer for the setting in its environment, which is what a
/// machine with no configuration has.
fn unconfigured_mbx() -> Command {
    let mut command = mbx_command();
    command.env_remove(VARIABLE);
    command
}

/// What `command`, given `mbx settings get`, prints for the setting.
fn setting_value(mut command: Command) -> String {
    let output = command
        .args(["settings", "get", SETTING])
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "`mbx settings get {SETTING}` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn the_setting_is_off_by_default() {
    assert_eq!(setting_value(unconfigured_mbx()), "false");
}

#[test]
fn the_environment_turns_the_setting_on_and_off() {
    for (value, expected) in [("1", "true"), ("0", "false")] {
        let mut command = unconfigured_mbx();
        command.env(VARIABLE, value);
        assert_eq!(setting_value(command), expected, "{VARIABLE}={value}");
    }
}

/// `mbx` whose global configuration is in `home`, on Linux and on macOS.
#[cfg(unix)]
fn mbx_configured_in(home: &Path) -> Command {
    let mut command = unconfigured_mbx();
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"));
    command
}

/// Write `value` for the setting to the global configuration in `home`.
#[cfg(unix)]
fn configure(home: &Path, value: &str) {
    let output = mbx_configured_in(home)
        .args(["settings", "set", SETTING, value])
        .output()
        .expect("mbx should run");
    assert!(
        output.status.success(),
        "`mbx settings set {SETTING} {value}` failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn the_configuration_file_holds_the_setting_and_the_environment_wins() {
    let home = tempfile::tempdir().unwrap();
    for (value, opposite) in [("true", "0"), ("false", "1")] {
        configure(home.path(), value);
        assert_eq!(setting_value(mbx_configured_in(home.path())), value);

        let mut command = mbx_configured_in(home.path());
        command.env(VARIABLE, opposite);
        assert_ne!(
            setting_value(command),
            value,
            "{VARIABLE}={opposite} should win over `{SETTING} = {value}`"
        );
    }
}
