//! A caller tells the failures apart by `class()`, over the paths that spawn a child: a fake
//! `claude` and a fake `curl` on `PATH`.
//!
//! One test: it mutates `PATH`, which is process-global.

use cascadr::{ClaudeCliDispatch, ErrorClass, OpenAiCompat, Provider, Router};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FAKE_CURL: &str = r#"#!/bin/sh
for a in "$@"; do url="$a"; done
cat >/dev/null
case "$url" in
  *ratelimit/*) printf '{}\n429' ;;
  *badkey/*)    printf '{}\n401' ;;
  *boom/*)      printf '{}\n500' ;;
  *moved/*)     printf '{}\n302' ;;
  *garbage/*)   printf 'not json\n200' ;;
  *)            exit 7 ;;
esac
"#;

/// The case is the `--model` value, the third argument.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
case "$3" in
  noread) exit 0 ;;
  hang)   exec sleep 30 ;;
  *)      cat >/dev/null; exit 3 ;;
esac
"#;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn script(dir: &Path, name: &str, body: &str) {
    std::fs::create_dir_all(dir).expect("create stub dir");
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

async fn claude(model: &str, timeout: Duration, prompt: &str) -> (ErrorClass, String) {
    let error = ClaudeCliDispatch::new(model.to_string(), timeout, std::env::temp_dir())
        .dispatch(prompt)
        .await
        .expect_err("the fake claude never completes");
    (error.class(), error.to_string())
}

#[tokio::test]
async fn a_caller_tells_the_failures_apart_without_reading_strings() {
    let dir = TempDir(std::env::temp_dir().join(format!("cascadr-class-{}", std::process::id())));
    let good = dir.0.join("good");
    script(&good, "curl", FAKE_CURL);
    script(&good, "claude", FAKE_CLAUDE);
    let broken = dir.0.join("broken");
    script(&broken, "claude", "#!/nonexistent/interpreter\n");
    for var in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_URL",
        "CLAUDE_CODE_USE_BEDROCK",
    ] {
        std::env::remove_var(var);
    }
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", good.display()));

    for (case, class) in [
        ("ratelimit", ErrorClass::RateLimited),
        ("badkey", ErrorClass::Rejected),
        ("refused", ErrorClass::Unreachable),
        ("boom", ErrorClass::Server),
        ("garbage", ErrorClass::Malformed),
        // Redirects are not followed, and read as a rejection.
        ("moved", ErrorClass::Rejected),
    ] {
        let rung = OpenAiCompat::new(
            format!("http://127.0.0.1:9/{case}"),
            Duration::from_secs(30),
        );
        let direct = rung.dispatch("prompt").await.expect_err(case);
        assert_eq!(direct.class(), class, "{case}: {direct}");
        let routed = Router::new(vec![Box::new(rung)])
            .dispatch("prompt")
            .await
            .expect_err(case);
        assert_eq!(routed.class(), class, "{case} through a Router: {routed}");
    }

    let long = Duration::from_secs(30);
    let (class, reason) = claude("exit", long, "p").await;
    assert_eq!(class, ErrorClass::Process, "{reason}");

    // Larger than a pipe buffer, to a child that never reads it.
    let (class, reason) = claude("noread", long, &"x".repeat(8 << 20)).await;
    assert!(reason.starts_with("reviewer stdin write: "), "{reason}");
    assert_eq!(class, ErrorClass::Process, "{reason}");

    let (class, reason) = claude("hang", Duration::from_millis(200), "p").await;
    assert!(reason.starts_with("reviewer timed out after "), "{reason}");
    assert_eq!(class, ErrorClass::Unreachable, "{reason}");

    std::env::set_var("PATH", format!("{}:{path}", broken.display()));
    let (class, reason) = claude("any", long, "p").await;
    assert!(reason.starts_with("reviewer spawn failed: "), "{reason}");
    assert_eq!(class, ErrorClass::Process, "{reason}");
    std::env::set_var("PATH", path);
}
