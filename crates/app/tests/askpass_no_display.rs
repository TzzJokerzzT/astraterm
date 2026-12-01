//! S7 (window half) and S9: the helper without a display.
//!
//! `ssh` and `sudo -A` treat any stdout as the password, so a missing compositor must
//! produce exactly one line of explanation on stderr, nothing on stdout and a non-zero
//! exit status: their own prompt then runs as it did before the feature.

use std::process::{Command, Output};

/// The one line the helper writes when it cannot host a window (S7).
const NO_DISPLAY: &str =
    "astraterm: cannot ask for a password: neither WAYLAND_DISPLAY nor DISPLAY is set";

/// Runs the helper with no display, and nothing else in the environment but `extra`.
fn run_without_display(extra: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_astraterm"));
    command
        .args(["--askpass", "Password:"])
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY");
    for (key, value) in extra {
        command.env(key, value);
    }
    command.output().expect("the astraterm binary runs")
}

#[test]
fn no_display_writes_one_line_to_stderr_and_nothing_to_stdout() {
    let output = run_without_display(&[]);

    assert!(
        output.stdout.is_empty(),
        "stdout is the password channel and must stay empty, got {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        !output.status.success(),
        "a missing display must not look like an answer: {:?}",
        output.status
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.trim_end(),
        NO_DISPLAY,
        "the helper explains the cause itself instead of surfacing a backend error"
    );
}

#[test]
fn no_display_exits_one_with_one_line_and_no_logging() {
    // `RUST_LOG=trace` is the loudest a caller can ask for. Nothing installs a logger in
    // this mode, so the only line on stderr is the explanation, whatever the environment
    // asks for (S7).
    let output = run_without_display(&[("RUST_LOG", "trace")]);

    assert_eq!(
        output.status.code(),
        Some(1),
        "every path that is not a password exits exactly 1: {:?}",
        output.status
    );
    assert!(
        output.stdout.is_empty(),
        "stdout carries the secret or nothing at all, got {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("{NO_DISPLAY}\n"),
        "exactly one line, and RUST_LOG=trace adds none: no logger runs in this mode"
    );
}
