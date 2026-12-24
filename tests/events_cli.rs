//! `cascadr --events`, run as a process against a fake `claude` and a fake `curl` that only the
//! child sees on its `PATH`.
//!
//! One test: a second thread writing a script while this one spawns it would hit `ETXTBSY`.

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

const FAKE_CLAUDE: &str = r#"#!/bin/sh
cat >/dev/null
printf '{"is_error":true,"api_error_status":429,"result":"slow down"}'
"#;

const FAKE_CURL: &str = r#"#!/bin/sh
cat >/dev/null
printf '{"choices":[{"message":{"content":"paid answer"}}]}\n%s' "${FAKE_STATUS:-200}"
"#;

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(dir: &std::path::Path, args: &[&str], status: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cascadr"))
        .args(args)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .env("FAKE_STATUS", status)
        .env("ANTHROPIC_API_KEY", "sk-ant-SENTINEL-KEY")
        .env("LLM_OPENAI_COMPAT_URL", "https://SENTINEL-HOST.invalid/v1")
        .output()
        .expect("run cascadr")
}

fn assert_clean(text: &str) {
    for secret in ["SENTINEL", "://", "invalid", "slow down", "paid answer"] {
        assert!(!text.contains(secret), "stderr leaked {secret:?}: {text}");
    }
}

fn json_line(line: &str) -> serde_json::Value {
    let mut event: serde_json::Value =
        serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"));
    let elapsed = event
        .as_object_mut()
        .and_then(|o| o.remove("elapsed_ms"))
        .unwrap_or_else(|| panic!("no elapsed_ms: {line}"));
    assert!(elapsed.is_u64(), "elapsed_ms is not a whole number: {line}");
    event
}

#[test]
fn events_flag_replaces_the_fallthrough_line_with_json() {
    let dir = TempDir(std::env::temp_dir().join(format!("cascadr-events-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).expect("create stub dir");
    for (name, script) in [("claude", FAKE_CLAUDE), ("curl", FAKE_CURL)] {
        let path = dir.0.join(name);
        std::fs::write(&path, script).expect("write stub");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let prompt = ["--prompt", "SENTINEL-PROMPT"];

    let help = run(&dir.0, &["--help"], "200");
    assert!(String::from_utf8_lossy(&help.stdout).contains("--events"));

    let served = run(&dir.0, &["--events", prompt[0], prompt[1]], "200");
    let stderr = String::from_utf8_lossy(&served.stderr).into_owned();
    assert_eq!(served.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&served.stdout), "paid answer");
    assert_clean(&stderr);
    let events: Vec<_> = stderr.lines().map(json_line).collect();
    assert_eq!(
        events,
        [
            serde_json::json!({"rung": "anthropic-cli", "position": 0,
                "outcome": "unavailable", "class": "rate_limited"}),
            serde_json::json!({"rung": "openai-compat", "position": 1,
                "outcome": "served", "class": null}),
        ]
    );

    let exhausted = run(&dir.0, &["--events", prompt[0], prompt[1]], "401");
    let stderr = String::from_utf8_lossy(&exhausted.stderr).into_owned();
    assert_eq!(exhausted.status.code(), Some(1), "{stderr}");
    assert_clean(&stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 3, "{stderr}");
    assert_eq!(json_line(lines[1])["class"], "rejected");
    assert_eq!(
        lines[2],
        "cascadr: every rung was unavailable: anthropic-cli: anthropic_cli_http_429; \
         openai-compat: http_4xx"
    );

    let plain = run(&dir.0, &prompt, "200");
    assert_eq!(
        String::from_utf8_lossy(&plain.stderr),
        "[router] \u{26A0} anthropic-cli unavailable \u{2192} openai-compat\n",
        "without --events the fallthrough line is unchanged"
    );
}
