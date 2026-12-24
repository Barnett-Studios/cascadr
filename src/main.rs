//! cascadr CLI — dispatch a prompt through the cost-ordered fail-open cascade.
//!
//! Builds the cascade from the environment: the `claude -p` (`anthropic-cli`) hop
//! first — invoked directly, **never proxied** (cache-integrity), then an
//! OpenAI-compatible rung if `LLM_OPENAI_COMPAT_URL` is set. Reads the prompt from
//! `--prompt` or stdin and prints the completion. `--events` prints one JSON object
//! per rung on stderr instead of the fallthrough line. Exit 0 on a completion, 1 if a
//! rung failed or every rung was unavailable, 64 on a usage error.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use cascadr::{
    ClaudeCliDispatch, ErrorClass, OpenAiCompat, Provider, ProviderError, RouteEvent, Router,
};

/// Prefixes a rung's `Failed` reason with its label, so the exit message names the rung.
struct Named(Box<dyn Provider>);

#[async_trait::async_trait]
impl Provider for Named {
    async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
        self.0.dispatch(prompt).await.map_err(|e| match e {
            ProviderError::Failed(reason) => {
                ProviderError::Failed(format!("{}: {reason}", self.0.label()))
            }
            unavailable => unavailable,
        })
    }

    fn label(&self) -> &'static str {
        self.0.label()
    }
}

fn failure_message(error: &ProviderError) -> String {
    match error {
        ProviderError::Unavailable(reason) => {
            format!("cascadr: every rung was unavailable: {reason}")
        }
        ProviderError::Failed(reason) => format!("cascadr: rung failed: {reason}"),
    }
}

fn print_event(event: &RouteEvent) {
    let line = serde_json::json!({
        "rung": event.rung,
        "position": event.position,
        "outcome": event.outcome.as_str(),
        "class": event.class.map(ErrorClass::as_str),
        "elapsed_ms": u64::try_from(event.elapsed.as_millis()).unwrap_or(u64::MAX),
    });
    // A closed stderr loses the event, not the completion.
    let _ = writeln!(std::io::stderr(), "{line}");
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();

    let mut model = String::from("sonnet");
    let mut prompt: Option<String> = None;
    let mut events = false;
    if let Some("--version" | "-V") = args.get(1).map(String::as_str) {
        let _ = writeln!(
            std::io::stdout(),
            concat!("cascadr ", env!("CARGO_PKG_VERSION"))
        );
        std::process::exit(0);
    }

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "usage: cascadr [--model <name>] [--prompt <text>] [--events]\n\
                     reads the prompt from --prompt or stdin; dispatches through the\n\
                     cost-ordered cascade (claude -p, then $LLM_OPENAI_COMPAT_URL if set).\n\
                     --events: one JSON object per rung on stderr.\n\
                     --version, -V (first argument only): print the version."
                );
                std::process::exit(0);
            }
            "--model" => {
                i += 1;
                match args.get(i) {
                    Some(v) => model = v.clone(),
                    None => usage_err("--model requires an argument"),
                }
            }
            "--prompt" => {
                i += 1;
                match args.get(i) {
                    Some(v) => prompt = Some(v.clone()),
                    None => usage_err("--prompt requires an argument"),
                }
            }
            "--events" => events = true,
            other => usage_err(&format!("unknown flag '{other}'")),
        }
        i += 1;
    }

    let prompt = prompt.unwrap_or_else(|| {
        let mut buf = String::new();
        let _ = std::io::stdin().read_to_string(&mut buf);
        buf
    });
    if prompt.trim().is_empty() {
        usage_err("empty prompt (pass --prompt or pipe via stdin)");
    }

    let timeout = Duration::from_secs(120);
    let work_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // Permission checks stay ON for the binary. `dotclaude`'s own sandboxed
    // measurement path opts in via the library, where the containment is known.
    let anthropic = ClaudeCliDispatch::new(model, timeout, work_dir);
    let mut providers: Vec<Box<dyn Provider>> = vec![Box::new(Named(Box::new(anthropic)))];
    if let Some(openai_compat) = OpenAiCompat::from_env(timeout) {
        providers.push(Box::new(Named(Box::new(openai_compat))));
    }
    let mut router = Router::new(providers);
    if events {
        router = router.with_observer(print_event);
    }

    match router.dispatch(&prompt).await {
        Ok(completion) => {
            print!("{completion}");
            std::process::exit(0);
        }
        Err(e) => {
            eprintln!("{}", failure_message(&e));
            std::process::exit(1);
        }
    }
}

fn usage_err(msg: &str) -> ! {
    eprintln!("cascadr: {msg}");
    std::process::exit(64);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rejecting;

    #[async_trait::async_trait]
    impl Provider for Rejecting {
        async fn dispatch(&self, _prompt: &str) -> Result<String, ProviderError> {
            Err(ProviderError::Failed("bad completion".to_string()))
        }
        fn label(&self) -> &'static str {
            "openai-compat"
        }
    }

    #[tokio::test]
    async fn a_failed_result_names_the_rung_that_failed() {
        let router = Router::new(vec![Box::new(Named(Box::new(Rejecting)))]);
        let error = router.dispatch("p").await.expect_err("the rung fails");
        assert_eq!(
            failure_message(&error),
            "cascadr: rung failed: openai-compat: bad completion"
        );
        assert_eq!(
            failure_message(&ProviderError::Unavailable("a: http_429".to_string())),
            "cascadr: every rung was unavailable: a: http_429"
        );
    }
}
