//! `--version` / `-V` as a caller sees it.

use std::process::{Command, Stdio};

#[test]
fn version_flag_prints_name_and_version_without_reading_stdin() {
    for flag in ["--version", "-V"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_cascadr"))
            .arg(flag)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn cascadr");
        // Held open until the process exits, so a read of stdin would hang.
        let stdin = child.stdin.take();
        let out = child.wait_with_output().expect("wait for cascadr");
        drop(stdin);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            concat!("cascadr ", env!("CARGO_PKG_VERSION"), "\n"),
            "{flag}"
        );
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{flag}");
        assert_eq!(out.status.code(), Some(0), "{flag}");
    }
}
