//! Test binaries must not see the environment of whoever runs them.
//!
//! `test/clean-env.sh` starts them with a short list of variables, as
//! cargo's runner for this repository (`.cargo/config.toml`).
#![cfg(unix)]

use std::process::{Command, Stdio};

const PLANTED: &str = "planted-value-that-no-test-may-see";

/// Prints the arguments, then what this program and a child of it can see.
const PROBE: &str = "printf 'arguments:%s\\n' \"$*\"; env; sh -c env";

/// The runner, in the working directory that cargo sets.
fn runner() -> Command {
    let mut command = Command::new("bash");
    command.arg("test/clean-env.sh");
    command
}

#[test]
fn this_test_binary_was_started_by_the_runner() {
    // The mark is the process ID, which `exec` keeps.
    assert_eq!(
        std::env::var("TEST_ENV_CLEAN_PID").ok(),
        Some(std::process::id().to_string()),
        "run the tests with `cargo test` from inside the repository, so that \
         .cargo/config.toml starts them through test/clean-env.sh"
    );
    assert!(
        std::env::var_os("SHLVL").is_some(),
        "without SHLVL, Bash can load the ~/.bashrc of whoever runs the tests"
    );
}

/// Starts a program called `name` through the runner with made-up credentials
/// around it and returns what the program and its child see.
fn seen_by(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("termnav-clean-env-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // A link needs no executable file in a directory that can be mounted
    // noexec. It is Bash because `/bin/sh` can be BusyBox, which looks at the
    // name it was started with.
    let program = dir.join(name);
    let shell = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|entry| entry.join("bash"))
        .find(|path| path.is_file())
        .expect("Bash on PATH");
    std::os::unix::fs::symlink(shell, &program).unwrap();
    let output = runner()
        .arg(&program)
        .args(["-c", PROBE, "probe", "one", "two"])
        .env("GH_TOKEN", PLANTED)
        .env("FAKE_API_KEY", PLANTED)
        .env("FAKE_TOKEN_FILE", format!("/{PLANTED}"))
        .env("BASH_FUNC_planted%%", format!("() {{ : {PLANTED}\n}}"))
        .env("odd.token", PLANTED)
        .env("TEST_ENV_CLEAN_PID", "1")
        .output();
    std::fs::remove_dir_all(&dir).unwrap();
    let output = output.unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn a_test_binary_sees_no_credential_of_its_caller() {
    assert_clean(&seen_by("probe-0123456789abcdef"));
}

#[test]
fn a_doctest_sees_no_credential_of_its_caller() {
    assert_clean(&seen_by("rust_out"));
}

#[test]
fn a_path_that_env_would_misread_is_refused() {
    // Without the refusal `env` starts nothing and cargo reports a success.
    let status = runner()
        .arg("/a=b/probe-0123456789abcdef")
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

fn assert_clean(seen: &str) {
    assert!(seen.starts_with("arguments:one two\n"));
    assert!(seen.contains("\nPATH="));
    // Names only: outside this test the values could be real.
    let leaked: Vec<_> = seen
        .lines()
        .filter(|line| line.contains(PLANTED))
        .map(|line| line.split('=').next().unwrap_or_default())
        .collect();
    assert!(leaked.is_empty(), "visible in a test: {leaked:?}");
}

#[test]
fn cargo_run_keeps_the_settings_of_its_caller() {
    assert!(seen_by("termnav").contains(&format!("GH_TOKEN={PLANTED}")));
}

/// Outside of Linux nothing can promise this. For root nothing changes, and
/// without a `setpriv` that works the tests start all the same.
#[cfg(target_os = "linux")]
#[test]
fn a_test_of_an_ordinary_user_cannot_gain_privileges() {
    use std::os::unix::fs::MetadataExt as _;

    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let works = Command::new("setpriv")
        .args(["--no-new-privs", "env"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    let root = std::fs::metadata("/proc/self").unwrap().uid() == 0;
    if works && !root && status.contains("NoNewPrivs:") {
        assert!(status.contains("NoNewPrivs:\t1\n"), "sudo works in a test");
    }
}
