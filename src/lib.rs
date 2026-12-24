//! Provider routing seam (Phase 2 of the provider-router initiative).
//!
//! `Provider` is the single dispatch surface the `Reviewer` consumes. Each provider
//! is a selector for one backend — never a network proxy that rewrites the request.
//! The cache-integrity invariant: the `anthropic-cli` provider (`ClaudeCliDispatch`)
//! forwards the prompt byte-identical to today's plumbing (argv/stdin/env unchanged).
//! Prompt-cache correctness for the Anthropic backend depends on never mutating that
//! request — a prior tool (Headroom) rewrote a request prefix and destroyed the
//! prompt cache; this module must never repeat that mistake.
//!
//! `Router` walks a config-ordered list of providers, short-circuiting on the first
//! success or the first genuine completion failure (`ProviderError::Failed`), and
//! falling through classified-`Unavailable` hops to the next provider. All hops
//! exhausted → an aggregated `Unavailable` naming each hop's classified reason.
//!
//! [`ProviderError::class`] says what kind of failure a reason is. A `Router` can also cool down
//! a rate-limited rung ([`Router::with_cooldown`]) and report each rung's outcome
//! ([`Router::with_observer`]).

use serde_json::Value;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// A provider dispatch failure. `Unavailable` is fail-open — the caller (a `Router`)
/// may try the next hop. `Failed` is a genuine bad completion from a reachable
/// backend — short-circuits the router (retrying elsewhere would not help).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    Unavailable(String),
    Failed(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::Unavailable(s) | ProviderError::Failed(s) => write!(f, "{s}"),
        }
    }
}

/// What kind of failure a [`ProviderError`] is, for callers that branch on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorClass {
    /// HTTP 429 from either rung, or a rung skipped while cooling down.
    RateLimited,
    /// HTTP 5xx.
    Server,
    /// Any other HTTP 4xx, such as a rejected key or an unknown model.
    Rejected,
    /// Connection refused, or timed out.
    Unreachable,
    /// The CLI did not start, exited non-zero, or could not be talked to.
    Process,
    /// The backend answered with something that is not a completion.
    Malformed,
    /// None of the above, including every reason this crate does not know.
    Other,
}

impl ErrorClass {
    /// Stable snake_case name, as printed by `cascadr --events`.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorClass::RateLimited => "rate_limited",
            ErrorClass::Server => "server",
            ErrorClass::Rejected => "rejected",
            ErrorClass::Unreachable => "unreachable",
            ErrorClass::Process => "process",
            ErrorClass::Malformed => "malformed",
            ErrorClass::Other => "other",
        }
    }
}

/// Every reason this crate builds, with its class. An entry ending in `_` or a space is the
/// prefix of a reason with a variable tail; every other entry matches a whole reason.
/// `conn_refused_or_timeout` covers every failed `curl` call, whatever the cause.
const REASON_CLASSES: &[(&str, ErrorClass)] = &[
    ("http_429", ErrorClass::RateLimited),
    ("http_5xx", ErrorClass::Server),
    ("http_4xx", ErrorClass::Rejected),
    ("anthropic_cli_http_429", ErrorClass::RateLimited),
    ("anthropic_cli_http_5xx", ErrorClass::Server),
    ("anthropic_cli_http_4xx", ErrorClass::Rejected),
    ("anthropic_cli_is_error", ErrorClass::Other),
    ("conn_refused_or_timeout", ErrorClass::Unreachable),
    ("openai_compat_malformed_response", ErrorClass::Malformed),
    ("openai_compat_bad_scheme", ErrorClass::Other),
    ("openai_compat_unconfigured", ErrorClass::Other),
    ("openai-compat payload serialization: ", ErrorClass::Other),
    (
        "subscription_hop_proxied_anthropic_base_url",
        ErrorClass::Other,
    ),
    (
        "subscription_hop_proxied_anthropic_api_url",
        ErrorClass::Other,
    ),
    ("subscription_hop_proxied", ErrorClass::Other),
    ("subscription_hop_bedrock", ErrorClass::Other),
    ("reviewer_process_failed_exit_", ErrorClass::Process),
    ("reviewer spawn failed: ", ErrorClass::Process),
    ("reviewer process has no PID", ErrorClass::Process),
    ("reviewer stdin write: ", ErrorClass::Process),
    ("reviewer I/O error: ", ErrorClass::Process),
    ("reviewer timed out after ", ErrorClass::Unreachable),
    ("cooling_down", ErrorClass::RateLimited),
    ("no_providers", ErrorClass::Other),
];

fn token_class(reason: &str) -> Option<ErrorClass> {
    REASON_CLASSES
        .iter()
        .find(|(token, _)| {
            if token.ends_with(['_', ' ']) {
                reason.starts_with(token)
            } else {
                reason == *token
            }
        })
        .map(|(_, class)| *class)
}

/// The class of one `label: reason` hop of a [`Router`]'s aggregated reason, or `None` when
/// `hop` has no label. Nested routers stack labels; a label holds no whitespace.
fn hop_class(hop: &str) -> Option<ErrorClass> {
    fn unlabel(text: &str) -> Option<&str> {
        let (label, rest) = text.split_once(": ")?;
        (!label.contains(char::is_whitespace)).then_some(rest)
    }
    let mut reason = unlabel(hop)?;
    loop {
        if let Some(class) = token_class(reason) {
            return Some(class);
        }
        match unlabel(reason) {
            Some(rest) => reason = rest,
            None => return Some(ErrorClass::Other),
        }
    }
}

fn reason_class(reason: &str) -> ErrorClass {
    if let Some(class) = token_class(reason) {
        return class;
    }
    let hops: Vec<ErrorClass> = reason.split("; ").filter_map(hop_class).collect();
    let any = |wanted: &[ErrorClass]| hops.iter().copied().find(|c| wanted.contains(c));
    any(&[ErrorClass::Server, ErrorClass::Unreachable])
        .or_else(|| any(&[ErrorClass::RateLimited]))
        .or_else(|| {
            let first = hops.first().copied()?;
            hops.iter().all(|c| *c == first).then_some(first)
        })
        .unwrap_or(ErrorClass::Other)
}

impl ProviderError {
    /// The failure's [`ErrorClass`], read from its reason. A reason this crate does not know
    /// is [`ErrorClass::Other`].
    ///
    /// A [`Router`]'s aggregated reason names several rungs. Its class is the first `Server` or
    /// `Unreachable` among them; failing that `RateLimited` if any rung was; failing that the
    /// class they all share; otherwise `Other`. So `RateLimited` means no rung can recover
    /// sooner than a rate limit lifts. [`Router::with_observer`] reports each rung's own class.
    pub fn class(&self) -> ErrorClass {
        match self {
            ProviderError::Unavailable(reason) | ProviderError::Failed(reason) => {
                reason_class(reason)
            }
        }
    }

    /// Whether the same call may succeed later: the class is `RateLimited`, `Server` or
    /// `Unreachable`.
    ///
    /// Every failed `curl` call reads as `Unreachable`, including a wrong address or a bad
    /// certificate that no retry fixes, so limit retries.
    pub fn is_transient(&self) -> bool {
        matches!(
            self.class(),
            ErrorClass::RateLimited | ErrorClass::Server | ErrorClass::Unreachable
        )
    }
}

/// The one non-deterministic seam. `Ok(raw_completion)` on success; `Err` classifies
/// the failure. No request-mutation hook is exposed here — `dispatch` takes the
/// caller's prompt verbatim and returns owned text; there is nowhere for a shared
/// interceptor to rewrite the request in transit (Task 3.2's guarantee).
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError>;

    /// Telemetry label for this hop (provider identity only — never a url/secret).
    fn label(&self) -> &'static str {
        "provider"
    }

    /// `dispatch`, but paired with the label of whichever hop actually served the call —
    /// not necessarily `self.label()` (attestr#1).
    ///
    /// For every leaf provider (`ClaudeCliDispatch`, `OpenAiCompat`) the two already agree,
    /// so the default here is correct for them unmodified: pair `dispatch`'s result with
    /// `self.label()`. `Router` is the one type where they disagree — its own `label()` is
    /// the constant `"router"` regardless of which hop answered, which makes a
    /// reviewer/author independence check compare `author="claude-…"` against
    /// `reviewer="router"` and never match, so it would pass on every call whether or not
    /// an independent reviewer actually ran. `Router` overrides this method to report the
    /// serving hop's own label instead of its own.
    async fn dispatch_with_label(
        &self,
        prompt: &str,
    ) -> Result<(String, &'static str), ProviderError> {
        let label = self.label();
        self.dispatch(prompt).await.map(|text| (text, label))
    }
}

// ---- classification helpers (M1: secrets never enter error/log text) ----

/// Classify an HTTP status per the M1 static-reason table (secrets never enter
/// error/log text): 429 first,
/// then 5xx, then the remaining 4xx. Anything outside 4xx/5xx is not classified by
/// this table (the caller falls back to a generic reason).
pub fn classify_http_status(status: u16) -> Option<&'static str> {
    match status {
        429 => Some("http_429"),
        500..=599 => Some("http_5xx"),
        400..=499 => Some("http_4xx"),
        _ => None,
    }
}

/// True when `status` must be treated as `ProviderError::Unavailable` (fail-open):
/// any non-2xx status is unavailable, only 2xx is available. Mirrors the vendored
/// parity fixture `tests/fixtures/provider_unavailable_cases.json`; set
/// `$CASCADR_PARITY_FIXTURE` to check an external copy for drift (e.g. against a driving loop's classifier).
pub fn is_unavailable_status(status: u16) -> bool {
    !(200..300).contains(&status)
}

/// Classify a `claude -p --output-format json` stdout body. Returns a static classified
/// reason when the body is a well-formed error envelope (exit-0 rate-limit / overload —
/// subscription exhaustion), else None. NEVER echoes the body or any secret — static
/// reason only (M1).
///
/// `is_error: true` is not one condition. Measured, from a real `claude -p --output-format
/// json --model <typo>` run, exit 0:
///
/// ```json
/// {"is_error":true,"api_error_status":404,"terminal_reason":"api_error","subtype":"success",
///  "result":"There's an issue with the selected model …","total_cost_usd":0, …}
/// ```
///
/// A model-name typo and an exhausted subscription arrive in the same shape, and this
/// function used to answer `anthropic_cli_is_error` for both. That single token is what a
/// consumer keys its tier policy on: the assembly this crate was extracted from raises
/// `Max20Exhausted` on it and **latches** — skipping every remaining `claude-cli` rung and
/// dropping the whole cascade onto the paid one — so a typo in a model name reads as
/// subscription exhaustion and abandons the free tier for the rest of the attempt loop.
///
/// The envelope carries `api_error_status`, and this crate already owns the status taxonomy
/// ([`classify_http_status`]), so the reason now names the status when the envelope states
/// one. **Routing is unchanged**: every classified envelope is still `Unavailable` and still
/// fails over. Whether some of these should instead be [`ProviderError::Failed`] —
/// escalation-suppression — is a policy question this crate cannot answer from the status
/// alone, because `Failed` means *would reproduce on every rung* and a 404 for a model this
/// rung does not have says nothing about the next rung's models (cascadr#6).
///
/// **That 404 is now a committed fixture** (`tests/fixtures/is_error_unrecognized_model.json`,
/// unedited stdout, command recorded in the sibling `.command.txt`), captured deterministically
/// at zero cost — re-checked against this exact structural reasoning before being left
/// unclassified: `ClaudeCliDispatch`'s model comes from cascadr's own `--model` argument;
/// `OpenAiCompat`'s model comes from the independent `LLM_OPENAI_COMPAT_MODEL` env var
/// ([`OpenAiCompat::from_env`]). A 404 on one says nothing about the other — they are not the same
/// identifier space — so escalating past it is correct, not a wasted retry, and this status
/// stays `Unavailable` rather than becoming `Failed`. The same independence applies to a
/// captured 401/403 (separate credentials per rung) if one is ever captured; none has been.
///
/// **Not captured, and not classifiable on that account: usage-limit/rate-limit shapes.**
/// Producing one on demand means actually exhausting a Max20 subscription window, which isn't
/// something to do deliberately to harvest a fixture. `anthropic_cli_http_429` and the generic
/// `anthropic_cli_is_error` (no status, or a status outside the taxonomy — the shape the 2026-08-13
/// investigation on this issue found no captured sample of either) remain `Unavailable` and keep
/// failing over, unchanged, pending a real sample.
///
/// An envelope with no `api_error_status`, or one outside the taxonomy, keeps the generic
/// reason. Fail-open: an unrecognised error is still an error, and the cascade still moves.
pub fn classify_anthropic_cli(stdout: &str) -> Option<&'static str> {
    let v: Value = serde_json::from_str(stdout).ok()?;
    if v.get("is_error") != Some(&Value::Bool(true)) {
        return None;
    }
    let status = v.get("api_error_status").and_then(Value::as_u64);
    // Delegates *which* status falls in which bucket to the single table above and maps only
    // the names, so the two paths cannot disagree about 429 or about the 4xx/5xx boundary.
    // `anthropic_cli_reason_covers_every_http_bucket` fails if that table grows a bucket this
    // match does not name.
    let bucket = status
        .and_then(|s| u16::try_from(s).ok())
        .and_then(classify_http_status);
    Some(match bucket {
        Some("http_429") => "anthropic_cli_http_429",
        Some("http_5xx") => "anthropic_cli_http_5xx",
        Some("http_4xx") => "anthropic_cli_http_4xx",
        _ => "anthropic_cli_is_error",
    })
}

/// M2 SSRF guard: mirrors Python's `_validate_compat_url` exactly — https is
/// allowed anywhere (the compat proxy holds provider keys, never this process);
/// http is allowed only to loopback. No redirects are ever followed (M2), enforced
/// at the curl call site via `--no-location`, not here.
fn validate_compat_url(url: &str) -> Result<(), ProviderError> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(ProviderError::Unavailable(
            "openai_compat_bad_scheme".to_string(),
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let hostname = match host_port.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => host_port.split(':').next().unwrap_or(host_port),
    };
    match scheme {
        "https" => Ok(()),
        "http" if matches!(hostname, "127.0.0.1" | "localhost" | "::1") => Ok(()),
        _ => Err(ProviderError::Unavailable(
            "openai_compat_bad_scheme".to_string(),
        )),
    }
}

/// Extract `choices[0].message.content` from an OpenAI-compat chat-completions body.
/// Any shape mismatch is a static, body-free reason (M1 — never echo the response).
fn extract_completion(raw: &str) -> Result<String, ProviderError> {
    let malformed = || ProviderError::Unavailable("openai_compat_malformed_response".to_string());
    let value: Value = serde_json::from_str(raw).map_err(|_| malformed())?;
    value
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .map(str::to_string)
        .ok_or_else(malformed)
}

/// POST `body` to `url` via a `curl` subprocess (no HTTP client dependency; mirrors
/// how `ClaudeCliDispatch` shells out to `claude`). `--no-location` refuses redirects
/// (M2). Returns `(status, response_body)` on any completed request; only
/// connection-level failure or a hang classifies as `conn_refused_or_timeout`.
async fn curl_post_json(
    url: &str,
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), ProviderError> {
    use tokio::io::AsyncWriteExt;

    let conn_failure = || ProviderError::Unavailable("conn_refused_or_timeout".to_string());
    let malformed = || ProviderError::Unavailable("openai_compat_malformed_response".to_string());

    let mut cmd = tokio::process::Command::new("curl");
    cmd.args([
        "-sS",
        "--max-time",
        &timeout.as_secs().to_string(),
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
        "--data-binary",
        "@-",
        "--no-location",
        "-w",
        "\n%{http_code}",
        url,
    ])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    // Every path out of this function except the timeout branch used to drop the Child
    // without killing it — `child.id()` returning None, a stdin write failing, the
    // caller cancelling the future — leaving a detached curl running (cascadr#4). curl
    // spawns nothing, so killing the direct child is the whole job here.
    .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|_| conn_failure())?;

    // Capture the pid now — needed for a kill after the child is consumed by
    // wait_with_output (mirrors ClaudeCliDispatch's own timeout-kill pattern).
    let pid = child.id().ok_or_else(conn_failure)?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(body.as_bytes())
            .await
            .map_err(|_| conn_failure())?;
        // drop = EOF
    }

    match tokio::time::timeout(timeout + Duration::from_secs(2), child.wait_with_output()).await {
        Ok(Ok(output)) if output.status.success() => {
            let raw = String::from_utf8_lossy(&output.stdout).into_owned();
            let (body_part, status_line) = raw.rsplit_once('\n').ok_or_else(malformed)?;
            let status: u16 = status_line.trim().parse().map_err(|_| malformed())?;
            Ok((status, body_part.to_string()))
        }
        Ok(Ok(_non_zero_exit)) => Err(conn_failure()),
        Ok(Err(_io_err)) => Err(conn_failure()),
        Err(_elapsed) => {
            // SAFETY: pid is the curl child we just spawned above; ESRCH (already
            // exited) and EPERM (pid reused by an unrelated process) are accepted
            // no-ops — curl has no children of its own, so a single-process kill
            // (not a group kill) is sufficient here.
            #[cfg(unix)]
            {
                let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
            }
            Err(conn_failure())
        }
    }
}

// ---- anthropic-cli: byte-identical pass-through of today's ClaudeCliDispatch ----

/// Live dispatch: spawns `claude -p --output-format json`. Each call is a fresh
/// subprocess in its own process group so timeout-triggered SIGKILL leaves no
/// orphans. This is the `anthropic-cli` provider — a selector, never a proxy: the
/// argv, stdin, and filtered env are byte-identical to the pre-router plumbing.
pub struct ClaudeCliDispatch {
    pub model: String,
    pub timeout: Duration,
    pub work_dir: PathBuf,
    /// Pass `--dangerously-skip-permissions` to the child `claude`.
    ///
    /// **Defaults to `false`. Opt in explicitly, and only when the caller has
    /// arranged containment of its own.**
    ///
    /// The flag disables Claude Code's permission checks for the child, in
    /// [`Self::work_dir`], with the caller's credentials. That is defensible when
    /// the process is already inside a sandbox — which is what the original
    /// unconditional use assumed. But this is a published library: a consumer that
    /// links it (as `dotclaude-core` does, un-sandboxed) inherited that posture
    /// silently, in its own cwd, having never asked for it (cascadr#11).
    ///
    /// The decision belongs to whoever knows the containment story. That is the
    /// caller, never this crate.
    pub skip_permissions: bool,
}

impl ClaudeCliDispatch {
    /// Construct with permission checks **enabled** — the safe default.
    ///
    /// Prefer this over a struct literal: further fields can then be added without
    /// breaking callers, which a literal cannot survive.
    pub fn new(model: String, timeout: Duration, work_dir: PathBuf) -> Self {
        Self {
            model,
            timeout,
            work_dir,
            skip_permissions: false,
        }
    }
}

/// Argv for the child `claude -p`, minus the binary itself.
///
/// Extracted so the exact flag set is assertable without spawning a process. The
/// presence of `--dangerously-skip-permissions` is a security posture, and a
/// posture that is only observable by running the thing is one that regresses
/// unnoticed.
pub fn claude_argv(model: &str, skip_permissions: bool) -> Vec<String> {
    let mut argv = vec![
        "-p".to_string(),
        "--model".to_string(),
        model.to_string(),
        "--output-format".to_string(),
        "json".to_string(),
    ];
    if skip_permissions {
        argv.push("--dangerously-skip-permissions".to_string());
    }
    argv
}

// ---- env allowlist (spec security: blast-radius limiter) ----
const ENV_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TERM",
    "SHLVL",
    "PWD",
    "NODE_PATH",
    "CLAUDE_CODE_USE_BEDROCK",
];
const ENV_PREFIX: &[&str] = &["AWS_", "ANTHROPIC_", "NPM_CONFIG_"];

/// Allowlist the parent env for the child `claude -p`. Everything not in the exact
/// set or matching an allowed prefix is DROPPED (GH_TOKEN, OPENAI_*, …). BTreeMap
/// for deterministic order (test/golden stability). Re-exported unchanged from the
/// pre-router reviewer module — the golden `env` conformance cases assert this.
pub fn filter_child_env(parent: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    parent
        .iter()
        .filter(|(k, _)| {
            ENV_EXACT.contains(&k.as_str()) || ENV_PREFIX.iter().any(|p| k.starts_with(p))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The env var redirecting the subscription hop away from Anthropic's own endpoint, if
/// any. `None` means the hop is direct.
///
/// "Never proxy the subscription hop" is the cache-integrity invariant this crate exists
/// for (ADR-0028/0031), and until now it rested entirely on wiring discipline — nothing
/// could tell a direct `claude -p` from one pointed at a rewriting proxy (cascadr#9).
///
/// This is where the invariant is actually breakable in practice. `ENV_PREFIX` forwards
/// every `ANTHROPIC_*` var to the child by design, so one `ANTHROPIC_BASE_URL` in the
/// parent environment sends `claude -p` through LiteLLM — same argv, same stdin, and the
/// prompt cache gone, with nothing anywhere reporting it.
///
/// The rule is "an allowlisted var that names where the request goes", not a list of three
/// names: any `ANTHROPIC_*_BASE_URL` (plus the older `ANTHROPIC_API_URL` alias). A list
/// would be right today and silently short the day Claude Code adds a fourth. Under-flagging
/// is the safe direction here and stays consistent with the rest of this module — a redirect
/// var named something else is missed, never a direct hop refused.
///
/// An exported-but-empty value is not a redirect. That is how a shell says "nobody filled
/// this in", and refusing the subscription rung over it would cost the free hop for a
/// variable carrying no destination.
///
/// `CLAUDE_CODE_USE_BEDROCK` (cascadr#23) is a second way this hop stops being the
/// subscription: it does not proxy it, it replaces it — `claude -p` talks to Bedrock
/// with the `AWS_*` credentials `ENV_PREFIX` forwards by name, same argv, same stdin.
/// `ENV_EXACT` lists the variable deliberately, so under-flagging it is not an option
/// the way an unknown future variable is; the guard must see it.
///
/// Unlike the URL vars, this one is a boolean switch, not a destination, so "is it set"
/// is the wrong question — an operator who explicitly turned it off (`"0"`/`"false"`/
/// `"no"`/`"off"`, any case) must not lose the free rung over a switch that is OFF. The
/// direction that must stay safe is the other one: any value NOT in that known-falsy set
/// refuses, including one this list has never seen, because this flag chooses a
/// different cockpit entirely and treating an unrecognized value as "probably off" is
/// the fail-open mistake this guard exists to prevent.
fn is_known_falsy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

pub fn subscription_redirect(env: &BTreeMap<String, String>) -> Option<&'static str> {
    env.iter()
        .find(|(k, v)| {
            if k.as_str() == "CLAUDE_CODE_USE_BEDROCK" {
                !is_known_falsy(v)
            } else {
                !v.trim().is_empty()
                    && k.starts_with("ANTHROPIC_")
                    && (k.ends_with("_BASE_URL") || k.as_str() == "ANTHROPIC_API_URL")
            }
        })
        // The NAME only, never the value: the value is a url, and M1 keeps urls out of
        // every reason this crate emits.
        .map(|(k, _)| match k.as_str() {
            "ANTHROPIC_BASE_URL" => "subscription_hop_proxied_anthropic_base_url",
            "ANTHROPIC_API_URL" => "subscription_hop_proxied_anthropic_api_url",
            "CLAUDE_CODE_USE_BEDROCK" => "subscription_hop_bedrock",
            _ => "subscription_hop_proxied",
        })
}

/// Decide the outcome of a finished `claude -p` process.
///
/// **Exit status is authoritative: a non-zero exit is never served as success.**
///
/// The previous guard was `!success && stdout.is_empty()` — an AND — so a process
/// that exited non-zero but printed *anything* fell through to
/// `classify_anthropic_cli`, which returns `None` for non-envelope text, and was
/// then returned as `Ok(stdout)` (cascadr#2).
///
/// That fails in the dangerous direction for a cascade. `Router` treats `Ok` as a
/// served answer and stops trying further rungs, so a crashed, OOM-killed or
/// panicking `claude` produced a truncated or diagnostic string that was consumed
/// as though it were a reviewer verdict — instead of failing over to the next
/// provider. Empty stdout was the only shape that failed correctly, and it is the
/// shape a *clean* failure has; messy failures were the ones let through.
///
/// A recognised error envelope still wins over the generic exit-code message,
/// because it names the cause precisely (`anthropic_cli_is_error` rather than
/// `reviewer_process_failed_exit_1`).
///
/// Note this is deliberately stricter than "reject unless stdout is a recognised
/// envelope": a *success* envelope arriving with a non-zero exit is also rejected.
/// Trusting stdout over the exit code is the exact reasoning that produced this
/// bug, and on the reviewer path failing closed is free — the cascade simply moves
/// to the next rung.
pub(crate) fn classify_process_outcome(
    success: bool,
    code: Option<i32>,
    stdout: &str,
) -> Result<String, ProviderError> {
    if let Some(reason) = classify_anthropic_cli(stdout) {
        return Err(ProviderError::Unavailable(reason.to_string()));
    }
    if !success {
        let code = code.unwrap_or(-1);
        return Err(ProviderError::Unavailable(format!(
            "reviewer_process_failed_exit_{code}"
        )));
    }
    Ok(completion_text(stdout))
}

/// The completion itself, unwrapped from `claude -p --output-format json`'s envelope.
///
/// `Provider::dispatch` promises "the completion text", and the openai-compat rung already
/// delivered exactly that (`choices[0].message.content`) while this one returned the whole
/// `{"result": "…", "is_error": false, …}` object. A consumer therefore got a bare string or
/// a JSON envelope depending on which rung answered — and a mid-cascade failover changed the
/// shape underneath it (cascadr#8).
///
/// This is not a new rule, it is the same rule moved to the layer that owns it: attestr's
/// `reviewer::extract_text` unwraps `result` then `text` and otherwise passes the string
/// through, because the consumer had to compensate for exactly this. Keeping the two in step
/// matters more than the choice of keys — an unwrapper here that disagreed with the one there
/// would be its own defect. Consumers still holding that compensation are unaffected: an
/// already-unwrapped string has neither key, which is its documented passthrough case.
///
/// Fails open, deliberately. Anything that is not an envelope with a string under those keys
/// is returned untouched, because a completion is a completion and the alternative — refusing
/// a shape we did not anticipate — turns a served answer into a cascade failure.
fn completion_text(stdout: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(stdout) else {
        return stdout.to_string();
    };
    for key in ["result", "text"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            return s.to_string();
        }
    }
    stdout.to_string()
}

/// Resolve the `claude` binary path via `which`; fall back to `"claude"` (rely on PATH).
fn resolve_claude_binary() -> String {
    match std::process::Command::new("which").arg("claude").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => "claude".to_string(),
    }
}

#[async_trait::async_trait]
impl Provider for ClaudeCliDispatch {
    async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
        use tokio::io::AsyncWriteExt;

        let claude = resolve_claude_binary();
        // Collect parent env into a BTreeMap for deterministic order before filtering.
        let parent_env: BTreeMap<String, String> = std::env::vars().collect();
        let child_env = filter_child_env(&parent_env);

        // Refuse before spawning: a proxied subscription hop is not a cheaper hop, it is a
        // destroyed prompt cache that answers anyway — the one failure this crate is
        // supposed to make impossible, and the one that looks like success (cascadr#9).
        //
        // `Unavailable`, so the Router falls through to the next rung and prints the reason
        // rather than the whole cascade dying. Closed on the invariant, open on the cascade.
        if let Some(reason) = subscription_redirect(&child_env) {
            return Err(ProviderError::Unavailable(reason.to_string()));
        }

        let mut cmd = tokio::process::Command::new(&claude);
        // `--dangerously-skip-permissions` is present only when the caller opted in
        // (cascadr#11). filter_child_env remains the blast-radius control either way.
        cmd.args(claude_argv(&self.model, self.skip_permissions))
            .current_dir(&self.work_dir)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // The backstop for every exit that is not the timeout branch: a failed
            // `child.id()`, a failed stdin write, a cancelled future. Without it the Child
            // was dropped un-killed and a `claude -p` kept running detached, burning
            // subscription tokens past the point cascadr had given up on it (cascadr#4).
            // It kills the direct child only — see `kill_process_group` for descendants.
            .kill_on_drop(true);

        // Restore the allowlisted env vars after the clear.
        for (k, v) in &child_env {
            cmd.env(k, v);
        }

        // Own process group: kill(-pid, signal) covers claude and all its descendants,
        // ensuring no token-burning claude process survives a timeout.
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .map_err(|e| ProviderError::Unavailable(format!("reviewer spawn failed: {e}")))?;

        // Capture the pid now — needed for group-kill after the child is consumed by wait_with_output.
        let pid = child
            .id()
            .ok_or_else(|| ProviderError::Unavailable("reviewer process has no PID".to_string()))?;

        // Write prompt to stdin; dropping the handle signals EOF to claude.
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(prompt.as_bytes()).await {
                // kill_on_drop covers `claude` itself, but only itself. By this point the
                // process group exists and claude may already have spawned tools of its
                // own, so take the group while the pid is still in hand. Immediate
                // SIGKILL, not the timeout branch's TERM-then-KILL: nothing here has been
                // given a request to finish, so there is nothing to shut down gracefully
                // and no reason to make an error path wait 5s.
                #[cfg(unix)]
                {
                    let _ = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
                }
                return Err(ProviderError::Unavailable(format!(
                    "reviewer stdin write: {e}"
                )));
            }
            // drop = EOF
        }

        let ms = self.timeout.as_millis();
        match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                // M1 still holds: `classify_process_outcome` emits static reasons and
                // the numeric exit code only — never child stderr, which could carry
                // ANTHROPIC_* key material from an auth-error body.
                classify_process_outcome(output.status.success(), output.status.code(), &stdout)
            }
            Ok(Err(e)) => Err(ProviderError::Unavailable(format!(
                "reviewer I/O error: {e}"
            ))),
            Err(_elapsed) => {
                // Escalating kill on the whole process group (negative pid = pgid).
                // Safety: pid is a child we spawned; ESRCH (already exited) and
                // EPERM (pid reused by an unrelated process) are accepted no-ops.
                #[cfg(unix)]
                {
                    let _ = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) };
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    let _ = unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
                }
                Err(ProviderError::Unavailable(format!(
                    "reviewer timed out after {ms}ms"
                )))
            }
        }
    }

    fn label(&self) -> &'static str {
        "anthropic-cli"
    }
}

// ---- openai-compat: curl-subprocess HTTP provider ----

/// POSTs to `{base_url}/v1/chat/completions` via a `curl` subprocess (no new crate
/// dependency — cascadr stays HTTP-client-free). M1: only classified static
/// reasons ever leave this type — never the url, host, or response body. M2: scheme
/// allowlist (https anywhere, http only loopback) and no redirects followed.
pub struct OpenAiCompat {
    pub base_url: String,
    pub model: Option<String>,
    pub timeout: Duration,
}

impl OpenAiCompat {
    pub fn new(base_url: String, timeout: Duration) -> Self {
        Self {
            base_url,
            model: None,
            timeout,
        }
    }

    /// Build from `LLM_OPENAI_COMPAT_URL`, with the model from `LLM_OPENAI_COMPAT_MODEL`.
    /// `None` when the url is unset or blank, so callers (the engine's Router
    /// construction) add this hop only when it is configured.
    ///
    /// The model used to be unreachable this way — `new` leaves it `None`, and the payload
    /// omits the key entirely when it is, which most gateways answer with a 400 (cascadr#10).
    /// The whole env-configured rung therefore 400'd out of the box unless the gateway
    /// happened to have a default model, and the cascade reported that as a dead rung.
    ///
    /// The model stays optional: a gateway with a configured default is a real deployment,
    /// and requiring the variable would break it. An empty or whitespace-only value is
    /// treated as unset rather than sent as `""` — an empty string is how a shell exports a
    /// variable nobody filled in, and it is a 400 waiting to happen.
    pub fn from_env(timeout: Duration) -> Option<Self> {
        let url = std::env::var("LLM_OPENAI_COMPAT_URL").ok()?;
        let trimmed = url.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut provider = Self::new(trimmed.to_string(), timeout);
        provider.model = std::env::var("LLM_OPENAI_COMPAT_MODEL")
            .ok()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        Some(provider)
    }
}

#[async_trait::async_trait]
impl Provider for OpenAiCompat {
    async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
        let trimmed = self.base_url.trim();
        if trimmed.is_empty() {
            return Err(ProviderError::Unavailable(
                "openai_compat_unconfigured".to_string(),
            ));
        }
        let url = format!("{}/v1/chat/completions", trimmed.trim_end_matches('/'));
        validate_compat_url(&url)?;

        let mut payload = serde_json::json!({
            "messages": [{"role": "user", "content": prompt}],
            "temperature": 0,
            "stream": false,
        });
        if let Some(model) = &self.model {
            payload["model"] = Value::String(model.clone());
        }
        let body = serde_json::to_string(&payload).map_err(|e| {
            ProviderError::Failed(format!("openai-compat payload serialization: {e}"))
        })?;

        let (status, resp_body) = curl_post_json(&url, &body, self.timeout).await?;
        if is_unavailable_status(status) {
            let reason = classify_http_status(status).unwrap_or("http_4xx");
            return Err(ProviderError::Unavailable(reason.to_string()));
        }
        extract_completion(&resp_body)
    }

    fn label(&self) -> &'static str {
        "openai-compat"
    }
}

// ---- Router: config-ordered fallthrough over Unavailable hops ----

/// How one rung of a [`Router`] call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteOutcome {
    /// It answered, and the call ended.
    Served,
    /// It was unavailable, and the call moved on.
    Unavailable,
    /// It returned [`ProviderError::Failed`], and the call ended.
    Failed,
    /// It was not asked, because it is cooling down.
    Skipped,
}

impl RouteOutcome {
    /// Stable snake_case name, as printed by `cascadr --events`.
    pub fn as_str(self) -> &'static str {
        match self {
            RouteOutcome::Served => "served",
            RouteOutcome::Unavailable => "unavailable",
            RouteOutcome::Failed => "failed",
            RouteOutcome::Skipped => "skipped",
        }
    }
}

/// One rung's outcome, handed to a [`Router`]'s observer. It carries no prompt, completion,
/// reason text, URL or key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteEvent {
    /// The rung's [`Provider::label`].
    pub rung: &'static str,
    /// The rung's index in the cascade, from 0.
    pub position: usize,
    /// How the rung ended.
    pub outcome: RouteOutcome,
    /// The failure's class; `None` when the rung served. A skipped rung is `RateLimited`.
    pub class: Option<ErrorClass>,
    /// Time spent in the rung; zero when it was skipped.
    pub elapsed: Duration,
}

type Observer = Box<dyn Fn(&RouteEvent) + Send + Sync>;

/// Walks providers in config order. First `Ok` wins; a `Failed` short-circuits
/// (retrying elsewhere would not help — it is a completion failure, not an infra
/// one); an `Unavailable` hop is recorded and the walk continues. All-`Unavailable`
/// returns an aggregated `Unavailable` naming every hop's classified reason, and a
/// router with no providers returns `Unavailable("no_providers")`. Finite
/// walk, no retries — each provider gets at most one attempt per `dispatch` call.
pub struct Router {
    providers: Vec<Box<dyn Provider>>,
    cooldown: Option<Duration>,
    /// Position of each rung that has answered `RateLimited`, with when it last did.
    rate_limited: Mutex<BTreeMap<usize, Instant>>,
    observer: Option<Observer>,
}

impl Router {
    /// A cascade over `providers`, cheapest first, with no cooldown and no observer.
    pub fn new(providers: Vec<Box<dyn Provider>>) -> Self {
        Self {
            providers,
            cooldown: None,
            rate_limited: Mutex::default(),
            observer: None,
        }
    }

    /// Skip a rung for `window` after it answers [`ErrorClass::RateLimited`]. Off by default.
    ///
    /// A skipped rung is named `cooling_down` in the aggregated reason. When every rung is
    /// cooling down as a call starts, that call skips none of them. A `Failed` result with a
    /// `RateLimited` reason ends its call and cools the rung too.
    pub fn with_cooldown(mut self, window: Duration) -> Self {
        self.cooldown = Some(window);
        self
    }

    /// Hand each rung's [`RouteEvent`] to `observer`, in place of the stderr fallthrough line.
    /// Rungs after the one that ends a call get no event.
    ///
    /// `observer` runs on the dispatching task, after its rung and before the next one. A panic
    /// in it is caught (the panic hook still runs) and the call goes on. A slow observer delays
    /// the call by as long as it takes and cannot change the outcome; send the event to a
    /// channel if handling it blocks.
    pub fn with_observer(mut self, observer: impl Fn(&RouteEvent) + Send + Sync + 'static) -> Self {
        self.observer = Some(Box::new(observer));
        self
    }

    /// Which rungs this call skips: those inside their cooldown, unless that is all of them.
    fn skipped(&self) -> Vec<bool> {
        let marks = self
            .rate_limited
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cooling: Vec<bool> = (0..self.providers.len())
            .map(|i| {
                self.cooldown
                    .zip(marks.get(&i))
                    .is_some_and(|(window, at)| at.elapsed() < window)
            })
            .collect();
        if cooling.iter().all(|c| *c) {
            vec![false; cooling.len()]
        } else {
            cooling
        }
    }

    fn report(&self, event: RouteEvent) {
        match &self.observer {
            // An observer's panic is its own bug, and must not cost the caller the call.
            Some(observer) => drop(catch_unwind(AssertUnwindSafe(|| observer(&event)))),
            None if matches!(
                event.outcome,
                RouteOutcome::Unavailable | RouteOutcome::Skipped
            ) =>
            {
                let next = self
                    .providers
                    .get(event.position + 1)
                    .map_or("none", |p| p.label());
                eprintln!(
                    "[router] \u{26A0} {} unavailable \u{2192} {next}",
                    event.rung
                );
            }
            None => {}
        }
    }
}

#[async_trait::async_trait]
impl Provider for Router {
    async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
        self.dispatch_with_label(prompt).await.map(|(text, _)| text)
    }

    fn label(&self) -> &'static str {
        "router"
    }

    /// Overridden rather than left to the default: the default pairs the result with
    /// `self.label()`, which for `Router` is the constant `"router"` regardless of which
    /// hop served the call — exactly the gap attestr#1 named. Walks the same hops `dispatch`
    /// does, but returns the serving hop's own `dispatch_with_label` result, so a nested
    /// `Router` also propagates its real leaf's label rather than stopping at its own.
    async fn dispatch_with_label(
        &self,
        prompt: &str,
    ) -> Result<(String, &'static str), ProviderError> {
        if self.providers.is_empty() {
            return Err(ProviderError::Unavailable("no_providers".to_string()));
        }
        let mut reasons: Vec<String> = Vec::new();
        for (position, (provider, skip)) in self.providers.iter().zip(self.skipped()).enumerate() {
            let rung = provider.label();
            if skip {
                reasons.push(format!("{rung}: cooling_down"));
                self.report(RouteEvent {
                    rung,
                    position,
                    outcome: RouteOutcome::Skipped,
                    class: Some(ErrorClass::RateLimited),
                    elapsed: Duration::ZERO,
                });
                continue;
            }
            let started = Instant::now();
            let result = provider.dispatch_with_label(prompt).await;
            let (outcome, class) = match &result {
                Ok(_) => (RouteOutcome::Served, None),
                Err(e @ ProviderError::Unavailable(_)) => {
                    (RouteOutcome::Unavailable, Some(e.class()))
                }
                Err(e @ ProviderError::Failed(_)) => (RouteOutcome::Failed, Some(e.class())),
            };
            if self.cooldown.is_some() && class == Some(ErrorClass::RateLimited) {
                self.rate_limited
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(position, Instant::now());
            }
            self.report(RouteEvent {
                rung,
                position,
                outcome,
                class,
                elapsed: started.elapsed(),
            });
            match result {
                Ok(served) => return Ok(served),
                Err(ProviderError::Unavailable(reason)) => {
                    reasons.push(format!("{rung}: {reason}"));
                }
                Err(failed) => return Err(failed),
            }
        }
        Err(ProviderError::Unavailable(reasons.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // ---- cascadr#9: the subscription hop refuses a proxy -----------------------
    //
    // These assert on `subscription_redirect` over an env map rather than on a spawned
    // `claude`, for the reason `claude_argv` was extracted: an invariant only observable by
    // running the thing is one that regresses unnoticed. The map is the child's, post
    // `filter_child_env`, which is what actually reaches the process.

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_direct_hop_is_not_flagged() {
        // The control. Without it a function hard-wired to Some(_) passes every assertion
        // below while refusing the free rung on every call.
        let clean = env(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/home/x"),
            ("ANTHROPIC_API_KEY", "sk-not-a-url"),
            ("ANTHROPIC_MODEL", "sonnet"),
        ]);
        assert_eq!(
            subscription_redirect(&clean),
            None,
            "an ordinary environment must leave the subscription hop alone — this rung is \
             the free one, and refusing it wrongly costs money on every call"
        );
    }

    #[test]
    fn a_base_url_redirect_refuses_the_hop() {
        for var in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_URL",
            "ANTHROPIC_BEDROCK_BASE_URL",
            "ANTHROPIC_VERTEX_BASE_URL",
        ] {
            let e = env(&[("PATH", "/usr/bin"), (var, "http://127.0.0.1:4000")]);
            let reason = subscription_redirect(&e)
                .unwrap_or_else(|| panic!("{var} points the hop somewhere else and must fire"));
            assert!(
                reason.starts_with("subscription_hop_proxied"),
                "{var} gave {reason}"
            );
            assert!(
                !reason.contains("127.0.0.1") && !reason.contains("http"),
                "M1: the reason must name the variable, never its url — {var} gave {reason}"
            );
        }
    }

    #[test]
    fn claude_code_use_bedrock_refuses_the_hop() {
        // cascadr#23: `CLAUDE_CODE_USE_BEDROCK` is in `ENV_EXACT` by name, next to the
        // `AWS_` prefix that carries the credentials it needs. It does not proxy the
        // subscription — it replaces it with a different cockpit entirely — but the
        // effect on this invariant is identical: same argv, same stdin, no subscription
        // hop, and nothing reporting it.
        let e = env(&[
            ("PATH", "/usr/bin"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("AWS_ACCESS_KEY_ID", "AKIA_not_a_real_key"),
            ("AWS_REGION", "us-east-1"),
        ]);
        let reason = subscription_redirect(&e)
            .expect("CLAUDE_CODE_USE_BEDROCK points the hop at Bedrock and must fire");
        assert_eq!(reason, "subscription_hop_bedrock");
    }

    #[test]
    fn claude_code_use_bedrock_empty_is_not_a_redirect() {
        // Same "empty means nobody filled it in" convention as the url-redirect vars.
        let e = env(&[("PATH", "/usr/bin"), ("CLAUDE_CODE_USE_BEDROCK", "")]);
        assert_eq!(subscription_redirect(&e), None);
    }

    #[test]
    fn claude_code_use_bedrock_known_falsy_values_are_not_a_redirect() {
        // Unlike the URL-redirect vars, this one is a boolean switch, not a destination —
        // "0"/"false"/"no"/"off" (any case) mean the operator turned it OFF, and refusing
        // the free subscription rung over an explicitly-disabled switch would be wrong in
        // the expensive direction.
        for v in ["0", "false", "FALSE", "False", "no", "NO", "off", "Off"] {
            let e = env(&[("PATH", "/usr/bin"), ("CLAUDE_CODE_USE_BEDROCK", v)]);
            assert_eq!(
                subscription_redirect(&e),
                None,
                "CLAUDE_CODE_USE_BEDROCK={v:?} is explicitly falsy and must not refuse the hop"
            );
        }
    }

    #[test]
    fn claude_code_use_bedrock_unknown_value_still_refuses() {
        // Fail-safe, not fail-open: this flag chooses a different cockpit entirely, so an
        // unrecognized value is treated as "on" rather than silently trusted as "off". Only
        // the known-falsy set above is safe to pass through.
        let e = env(&[("PATH", "/usr/bin"), ("CLAUDE_CODE_USE_BEDROCK", "maybe")]);
        let reason = subscription_redirect(&e)
            .expect("an unrecognized CLAUDE_CODE_USE_BEDROCK value must refuse, not pass");
        assert_eq!(reason, "subscription_hop_bedrock");
    }

    #[test]
    fn an_empty_redirect_var_is_not_a_redirect() {
        // An exported-but-empty var is a shell saying "nobody filled this in". Treating it
        // as a proxy would forfeit the subscription rung over a variable with no
        // destination in it.
        let e = env(&[("PATH", "/usr/bin"), ("ANTHROPIC_BASE_URL", "   ")]);
        assert_eq!(subscription_redirect(&e), None);
    }

    #[test]
    fn the_guard_reads_the_env_the_child_actually_gets() {
        // `filter_child_env` forwards every ANTHROPIC_* var by design, which is precisely
        // why this hole exists — and why the guard must run on the filtered map. A guard
        // reading a map the child never sees is the vacuous kind.
        let parent = env(&[
            ("PATH", "/usr/bin"),
            ("ANTHROPIC_BASE_URL", "https://proxy.example/v1"),
            ("GH_TOKEN", "dropped"),
        ]);
        let child = filter_child_env(&parent);
        assert!(
            child.contains_key("ANTHROPIC_BASE_URL"),
            "the allowlist forwards it — if this ever stops being true the guard has moved, \
             not become unnecessary"
        );
        assert_eq!(
            subscription_redirect(&child),
            Some("subscription_hop_proxied_anthropic_base_url")
        );
    }

    // ---- cascadr#11: `--dangerously-skip-permissions` must be opt-in -----------
    //
    // The flag disables Claude Code's permission checks for the child process, in
    // the caller's `work_dir`, with the caller's credentials. It was passed
    // unconditionally, so every consumer of this crate inherited that posture
    // whether or not it had a sandbox. These assert on the argv rather than on the
    // bool, because the bool is not what reaches the process.

    #[test]
    fn default_construction_does_not_skip_permissions() {
        let d = ClaudeCliDispatch::new(
            "sonnet".to_string(),
            Duration::from_secs(1),
            PathBuf::from("/tmp"),
        );
        assert!(
            !d.skip_permissions,
            "the safe posture must be the one you get without asking"
        );
        let argv = claude_argv(&d.model, d.skip_permissions);
        assert!(
            !argv.iter().any(|a| a == "--dangerously-skip-permissions"),
            "default argv must not disable permission checks, got {argv:?}"
        );
    }

    #[test]
    fn argv_omits_the_flag_when_not_opted_in() {
        let argv = claude_argv("haiku", false);
        assert!(
            !argv.iter().any(|a| a == "--dangerously-skip-permissions"),
            "got {argv:?}"
        );
    }

    #[test]
    fn argv_includes_the_flag_only_on_explicit_opt_in() {
        let argv = claude_argv("haiku", true);
        assert!(
            argv.iter().any(|a| a == "--dangerously-skip-permissions"),
            "an explicit opt-in must still reach the child, got {argv:?}"
        );
    }

    #[test]
    fn argv_is_otherwise_unchanged_by_the_opt_in() {
        // Guard: proves the tests above discriminate on the one flag rather than
        // rejecting any argv at all. Everything except that flag is identical.
        let off = claude_argv("opus", false);
        let on = claude_argv("opus", true);
        assert_eq!(
            off,
            vec!["-p", "--model", "opus", "--output-format", "json"],
            "the invariant part of the argv changed"
        );
        assert_eq!(
            on.len(),
            off.len() + 1,
            "opting in must add exactly one argument, got {on:?}"
        );
        assert_eq!(&on[..off.len()], &off[..], "opting in must only append");
    }

    struct RecordingProvider {
        label: &'static str,
        result: std::sync::Mutex<Option<Result<String, ProviderError>>>,
        seen_prompt: std::sync::Mutex<Option<String>>,
    }

    impl RecordingProvider {
        fn new(label: &'static str, result: Result<String, ProviderError>) -> Self {
            Self {
                label,
                result: std::sync::Mutex::new(Some(result)),
                seen_prompt: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait::async_trait]
    impl Provider for RecordingProvider {
        async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
            *self.seen_prompt.lock().expect("lock poisoned") = Some(prompt.to_string());
            self.result
                .lock()
                .expect("lock poisoned")
                .take()
                .unwrap_or_else(|| {
                    Err(ProviderError::Unavailable(
                        "called-more-than-once".to_string(),
                    ))
                })
        }

        fn label(&self) -> &'static str {
            self.label
        }
    }

    #[test]
    fn provider_classify_http_status_matches_python_table() {
        assert_eq!(classify_http_status(429), Some("http_429"));
        assert_eq!(classify_http_status(500), Some("http_5xx"));
        assert_eq!(classify_http_status(503), Some("http_5xx"));
        assert_eq!(classify_http_status(504), Some("http_5xx"));
        assert_eq!(classify_http_status(401), Some("http_4xx"));
        assert_eq!(classify_http_status(404), Some("http_4xx"));
        assert_eq!(classify_http_status(400), Some("http_4xx"));
        assert_eq!(classify_http_status(200), None);
    }

    #[test]
    fn provider_is_unavailable_status_only_2xx_is_available() {
        assert!(!is_unavailable_status(200));
        assert!(!is_unavailable_status(204));
        assert!(!is_unavailable_status(299));
        assert!(is_unavailable_status(300));
        assert!(is_unavailable_status(429));
        assert!(is_unavailable_status(500));
        assert!(is_unavailable_status(400));
    }

    #[test]
    fn provider_validate_compat_url_allows_https_anywhere() {
        assert!(validate_compat_url("https://example.internal/v1/chat/completions").is_ok());
    }

    #[test]
    fn provider_validate_compat_url_allows_http_loopback_only() {
        assert!(validate_compat_url("http://127.0.0.1:8080/v1/chat/completions").is_ok());
        assert!(validate_compat_url("http://localhost:8080/v1/chat/completions").is_ok());
        assert!(validate_compat_url("http://[::1]:8080/v1/chat/completions").is_ok());
        assert!(validate_compat_url("http://example.internal/v1/chat/completions").is_err());
    }

    #[test]
    fn provider_validate_compat_url_rejects_bad_scheme() {
        assert!(validate_compat_url("ftp://example.com/v1/chat/completions").is_err());
        assert!(validate_compat_url("not-a-url").is_err());
    }

    #[test]
    // ── cascadr#2: a failed `claude` call must never be served as success ──────
    //
    // The exit guard was `!status.success() && stdout.is_empty()` — an AND. A
    // process that exited NON-ZERO but printed anything at all fell through to
    // `classify_anthropic_cli`, which returns `None` for non-envelope text, and
    // was then returned as `Ok(stdout)`.
    //
    // That is the dangerous direction for a cascade: the router treats `Ok` as a
    // served answer and stops, so a crashed/OOM-killed/panicking `claude` yields a
    // truncated or diagnostic string that is consumed as if it were a reviewer
    // verdict, instead of failing over to the next rung.
    //
    // Exit status is authoritative here. `classify_anthropic_cli` still wins when
    // it recognises an error envelope, because it names the failure precisely.
    fn nonzero_exit_with_non_envelope_stdout_is_not_success() {
        let out = classify_process_outcome(false, Some(1), "panicked at 'index out of bounds'");
        assert!(
            out.is_err(),
            "a non-zero exit that printed non-envelope stdout must NOT be served as Ok — \
             got Ok({:?})",
            out.ok()
        );
        match out {
            Err(ProviderError::Unavailable(r)) => assert_eq!(r, "reviewer_process_failed_exit_1"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// Partial JSON is the nastiest shape: it looks structured but is not an
    /// envelope, so the classifier declines it and the old guard passed it through.
    #[test]
    fn nonzero_exit_with_truncated_json_is_not_success() {
        let out = classify_process_outcome(false, Some(137), r#"{"is_error":fal"#);
        assert!(
            out.is_err(),
            "truncated JSON on a non-zero exit must not be served as Ok"
        );
        match out {
            Err(ProviderError::Unavailable(r)) => assert_eq!(r, "reviewer_process_failed_exit_137"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// A recognised error envelope keeps its specific reason even when the exit
    /// code is non-zero — the precise cause beats the generic one.
    #[test]
    fn error_envelope_keeps_its_specific_reason_on_nonzero_exit() {
        let out =
            classify_process_outcome(false, Some(1), r#"{"is_error":true,"result":"rate limit"}"#);
        match out {
            Err(ProviderError::Unavailable(r)) => assert_eq!(r, "anthropic_cli_is_error"),
            other => panic!("expected the envelope reason, got {other:?}"),
        }
    }

    /// Regression guard for the case the old code DID handle, so the fix cannot
    /// be mistaken for "reject everything".
    #[test]
    fn nonzero_exit_with_empty_stdout_still_reports_the_code() {
        match classify_process_outcome(false, Some(2), "") {
            Err(ProviderError::Unavailable(r)) => assert_eq!(r, "reviewer_process_failed_exit_2"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    /// The success path must stay intact: exit 0 is the ordinary reviewer answer.
    ///
    /// It used to assert the whole envelope came back verbatim, which is what cascadr#8
    /// was — the openai rung returned bare content for the same call. What must survive
    /// verbatim is the *completion*, not the transport around it.
    #[test]
    fn zero_exit_returns_the_completion() {
        let body = r#"{"is_error":false,"result":"looks fine"}"#;
        assert_eq!(
            classify_process_outcome(true, Some(0), body).unwrap(),
            "looks fine"
        );
    }

    /// Shape parity across the rungs, asserted as an equality rather than twice against a
    /// literal: the claim is that the two agree, and two separate assertions can both be
    /// updated to a new-but-still-divergent pair without anyone noticing.
    #[test]
    fn both_rungs_yield_the_same_shape_for_the_same_completion() {
        const COMPLETION: &str = "the reviewer's actual answer";
        let claude = classify_process_outcome(
            true,
            Some(0),
            &serde_json::json!({"is_error": false, "result": COMPLETION}).to_string(),
        )
        .expect("a clean claude run is a completion");
        let openai = extract_completion(
            &serde_json::json!({"choices": [{"message": {"content": COMPLETION}}]}).to_string(),
        )
        .expect("a well-formed compat body is a completion");
        assert_eq!(
            claude, openai,
            "a mid-cascade failover must not change the payload shape under the consumer"
        );
        assert_eq!(claude, COMPLETION);
    }

    /// The fail-open half. Anything that is not a recognised envelope is a completion as-is
    /// — including a bare string a consumer's own unwrapper already extracted, which is why
    /// moving the unwrap into this crate does not double-unwrap for them.
    #[test]
    fn a_non_envelope_completion_passes_through_untouched() {
        for raw in [
            "plain prose from a model that was not asked for json",
            r#"{"choices":[{"message":{"content":"an unrelated shape"}}]}"#,
            r#"{"result":{"nested":"not a string"}}"#,
            "",
        ] {
            assert_eq!(classify_process_outcome(true, Some(0), raw).unwrap(), raw);
        }
    }

    /// `text` as well as `result`, because attestr's `extract_text` unwraps both and the two
    /// unwrappers disagreeing would be its own defect.
    #[test]
    fn the_text_key_is_unwrapped_too() {
        let body = r#"{"text":"answered under the other key"}"#;
        assert_eq!(
            classify_process_outcome(true, Some(0), body).unwrap(),
            "answered under the other key"
        );
    }

    /// An unknown exit code (signal death — `status.code()` is None) must still be
    /// a failure rather than falling through.
    #[test]
    fn signal_death_with_output_is_not_success() {
        let out = classify_process_outcome(false, None, "partial output before SIGKILL");
        match out {
            Err(ProviderError::Unavailable(r)) => assert_eq!(r, "reviewer_process_failed_exit_-1"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn classify_anthropic_cli_is_error() {
        assert_eq!(
            classify_anthropic_cli(r#"{"is_error":true,"result":"rate limit"}"#),
            Some("anthropic_cli_is_error")
        );
    }

    /// The shape a real `claude -p --output-format json` error envelope has, hand-authored
    /// from a measured run (`--model <typo>`, exit 0) with the session/uuid/usage noise
    /// dropped. The fields that matter are `is_error` and `api_error_status`.
    fn cli_error_envelope(status: Option<u16>) -> String {
        let mut v = serde_json::json!({
            "is_error": true,
            "terminal_reason": "api_error",
            // Measured, and worth keeping in the fixture: the envelope says `success` here
            // while `is_error` is true, so `subtype` is not the discriminator it looks like.
            "subtype": "success",
            "result": "diagnostic prose",
            "total_cost_usd": 0,
        });
        if let Some(s) = status {
            v["api_error_status"] = serde_json::json!(s);
        }
        v.to_string()
    }

    #[test]
    fn an_error_envelope_reports_the_status_it_carries() {
        // The defect: a model-name typo (404) and an exhausted subscription both answered
        // `anthropic_cli_is_error`, and a consumer that latches its tier policy on that token
        // abandons the free rungs on a config error.
        for (status, want) in [
            (404, "anthropic_cli_http_4xx"),
            (400, "anthropic_cli_http_4xx"),
            (429, "anthropic_cli_http_429"),
            (503, "anthropic_cli_http_5xx"),
        ] {
            assert_eq!(
                classify_anthropic_cli(&cli_error_envelope(Some(status))),
                Some(want),
                "status {status}"
            );
        }
    }

    #[test]
    fn a_captured_real_envelope_classifies_the_same_as_the_hand_authored_fixture() {
        // cascadr#6, round 3: `cli_error_envelope` above is "hand-authored from a measured
        // run" — this test grounds that claim in an actual committed artifact instead of
        // prose. `tests/fixtures/is_error_unrecognized_model.json` is the UNEDITED stdout of
        // `echo hi | claude -p --model this-model-does-not-exist-xyz --output-format json`
        // (command recorded in the sibling `.command.txt`), captured at zero cost — the
        // model-name check rejects before any inference call (`duration_api_ms:0`).
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/is_error_unrecognized_model.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("fixture must exist at {}: {e}", path.display()));
        assert_eq!(
            classify_anthropic_cli(&raw),
            Some("anthropic_cli_http_4xx"),
            "the real captured envelope must classify exactly as the hand-authored one does"
        );
    }

    #[test]
    fn an_error_envelope_without_a_status_keeps_the_generic_reason() {
        // Fail-open, and the reason this is a separate test: exhaustion envelopes are the
        // ones this crate exists to fail over on, and no measurement here says they carry
        // `api_error_status`. An envelope that does not state a status, or states one outside
        // the taxonomy, must still classify — narrowing to "only a known status is an error"
        // would strand the free rung on the shape nobody has sampled.
        for body in [
            cli_error_envelope(None),
            cli_error_envelope(Some(200)),
            cli_error_envelope(Some(999)),
            r#"{"is_error":true,"result":"rate limit"}"#.to_string(),
        ] {
            assert_eq!(
                classify_anthropic_cli(&body),
                Some("anthropic_cli_is_error"),
                "body {body}"
            );
        }
    }

    #[test]
    fn anthropic_cli_reason_covers_every_http_bucket() {
        // Drift, so the enumeration is deliberately SHARED with the table under test — the
        // point is that the two paths agree, not that either is complete. Sweeping the u16
        // domain rather than listing the buckets means a new one added to
        // `classify_http_status` shows up here instead of falling silently into the generic
        // arm, which is where the 4xx/5xx split would quietly stop being reported.
        use std::collections::BTreeSet;
        let buckets: BTreeSet<&str> = (0..=1023u16).filter_map(classify_http_status).collect();
        assert!(!buckets.is_empty(), "the status table classifies nothing");
        for bucket in &buckets {
            let status = (0..=1023u16)
                .find(|s| classify_http_status(*s) == Some(bucket))
                .expect("a bucket the sweep produced has a status that produces it");
            let got = classify_anthropic_cli(&cli_error_envelope(Some(status)));
            assert_eq!(
                got,
                Some(format!("anthropic_cli_{bucket}").as_str()),
                "status {status} classifies as {bucket} over HTTP but {got:?} in an envelope \
                 — a bucket this crate knows about is being reported generically"
            );
        }
    }

    #[test]
    fn classify_anthropic_cli_normal() {
        assert_eq!(
            classify_anthropic_cli(r#"{"is_error":false,"result":"ok"}"#),
            None
        );
    }

    #[test]
    fn classify_anthropic_cli_non_json() {
        assert_eq!(classify_anthropic_cli("not json"), None);
    }

    #[tokio::test]
    async fn router_fails_over_on_anthropic_cli_is_error() {
        // Exercises the Router fail-over semantics for an is_error-classified hop:
        // the first hop yields the exact Unavailable that ClaudeCliDispatch::dispatch
        // now returns when classify_anthropic_cli detects an exit-0 error envelope
        // (subscription exhaustion), and the Router must fall through to the second hop's
        // success rather than surfacing the first hop's failure.
        let is_error_reason = classify_anthropic_cli(r#"{"is_error":true,"result":"overloaded"}"#)
            .expect("well-formed is_error envelope must classify");
        let first = RecordingProvider::new(
            "anthropic-cli",
            Err(ProviderError::Unavailable(is_error_reason.to_string())),
        );
        let second = RecordingProvider::new("second", Ok("fallback-success".to_string()));
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch("prompt").await;
        assert_eq!(out, Ok("fallback-success".to_string()));
    }

    #[tokio::test]
    async fn provider_router_returns_first_ok() {
        let first =
            RecordingProvider::new("first", Err(ProviderError::Unavailable("down".to_string())));
        let second = RecordingProvider::new("second", Ok("hello".to_string()));
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch("prompt").await;
        assert_eq!(out, Ok("hello".to_string()));
    }

    /// attestr#1: a reviewer/author independence check compares harness labels. Before
    /// this, `Router::label()` is the constant `"router"` no matter which hop served the
    /// call, so the check would compare against `"router"` and never match — passing on
    /// every call whether or not an independent reviewer actually ran. This asserts the
    /// label `dispatch_with_label` reports is the *serving hop's own label*, not the
    /// router's.
    #[tokio::test]
    async fn router_reports_the_serving_hops_label_not_its_own() {
        let first =
            RecordingProvider::new("first", Err(ProviderError::Unavailable("down".to_string())));
        let second = RecordingProvider::new("second", Ok("hello".to_string()));
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch_with_label("prompt").await;
        assert_eq!(
            out,
            Ok(("hello".to_string(), "second")),
            "must report the hop that actually answered, not the Router's own constant label"
        );
    }

    /// A `Router` nested inside another `Router` (a cascade of cascades) must still
    /// propagate the real leaf's label all the way up, not stop at the inner `Router`'s
    /// own constant label either.
    #[tokio::test]
    async fn a_nested_router_still_reports_the_real_leafs_label() {
        let leaf = RecordingProvider::new("leaf", Ok("deep-success".to_string()));
        let inner_router = Router::new(vec![Box::new(leaf)]);
        let outer = Router::new(vec![Box::new(inner_router)]);
        let out = outer.dispatch_with_label("prompt").await;
        assert_eq!(out, Ok(("deep-success".to_string(), "leaf")));
    }

    #[tokio::test]
    async fn provider_router_short_circuits_on_failed() {
        let first = RecordingProvider::new(
            "first",
            Err(ProviderError::Failed("bad completion".to_string())),
        );
        let second = RecordingProvider::new("second", Ok("must-not-be-reached".to_string()));
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch("prompt").await;
        assert_eq!(
            out,
            Err(ProviderError::Failed("bad completion".to_string()))
        );
    }

    /// `dispatch_with_label` must fail exactly the way `dispatch` does — an error carries
    /// no label (there is nothing that served), so the two must be the same `Err`, not a
    /// label-shaped variant of it.
    #[tokio::test]
    async fn dispatch_with_label_short_circuits_on_failed_identically_to_dispatch() {
        let first = RecordingProvider::new(
            "first",
            Err(ProviderError::Failed("bad completion".to_string())),
        );
        let second = RecordingProvider::new("second", Ok("must-not-be-reached".to_string()));
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch_with_label("prompt").await;
        assert_eq!(
            out,
            Err(ProviderError::Failed("bad completion".to_string()))
        );
    }

    /// cascadr#3's option (a) — "a rung's output can be rejected and escalation forced by
    /// the caller" — is available today by composition, and this proves it through the
    /// public surface rather than asserting it in prose.
    ///
    /// A wrapper that delegates, scores, and converts an unacceptable completion into
    /// `Failed` stops the cascade at that rung. Nothing is shipped for this: the wrapper IS
    /// the hook, and the scoring function belongs to the caller — cascadr has no basis for
    /// one, since it never looks at content.
    #[tokio::test]
    async fn a_caller_can_force_escalation_by_composition() {
        struct QualityGate<P: Provider> {
            inner: P,
            min_len: usize,
        }
        #[async_trait::async_trait]
        impl<P: Provider> Provider for QualityGate<P> {
            async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
                let text = self.inner.dispatch(prompt).await?;
                if text.len() < self.min_len {
                    // Not `Unavailable`: the rung answered. Retrying elsewhere is the
                    // caller's call, and this caller has decided the answer settles it.
                    return Err(ProviderError::Failed("completion too short".to_string()));
                }
                Ok(text)
            }
            fn label(&self) -> &'static str {
                "quality-gate"
            }
        }

        let gated = QualityGate {
            inner: RecordingProvider::new("cheap", Ok("no".to_string())),
            min_len: 20,
        };
        let expensive = RecordingProvider::new("expensive", Ok("must-not-be-reached".to_string()));
        let router = Router::new(vec![Box::new(gated), Box::new(expensive)]);
        assert_eq!(
            router.dispatch("prompt").await,
            Err(ProviderError::Failed("completion too short".to_string())),
            "a caller's own gate must be able to end the cascade on content — the Router \
             honours Failed from ANY implementation, not only the two in this crate"
        );

        // The control: the same gate, an answer that passes it, and the cascade completes
        // normally. Without this a gate that rejected everything satisfies the assertion
        // above while making the cheap rung useless.
        let gated_ok = QualityGate {
            inner: RecordingProvider::new("cheap", Ok("a long enough completion".to_string())),
            min_len: 20,
        };
        let router = Router::new(vec![Box::new(gated_ok)]);
        assert_eq!(
            router.dispatch("prompt").await,
            Ok("a long enough completion".to_string())
        );
    }

    #[tokio::test]
    async fn provider_router_aggregates_reasons_when_all_unavailable() {
        let first = RecordingProvider::new(
            "first",
            Err(ProviderError::Unavailable("http_429".to_string())),
        );
        let second = RecordingProvider::new(
            "second",
            Err(ProviderError::Unavailable(
                "conn_refused_or_timeout".to_string(),
            )),
        );
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch("prompt").await;
        match out {
            Err(ProviderError::Unavailable(msg)) => {
                assert!(msg.contains("first: http_429"), "{msg}");
                assert!(msg.contains("second: conn_refused_or_timeout"), "{msg}");
            }
            other => panic!("expected aggregated Unavailable, got {other:?}"),
        }
    }

    /// Same exhaustion path as `provider_router_aggregates_reasons_when_all_unavailable`,
    /// through `dispatch_with_label` — must aggregate identically, with no label attached
    /// to the error (nothing served the call).
    #[tokio::test]
    async fn dispatch_with_label_aggregates_reasons_identically_to_dispatch_when_all_unavailable() {
        let first = RecordingProvider::new(
            "first",
            Err(ProviderError::Unavailable("http_429".to_string())),
        );
        let second = RecordingProvider::new(
            "second",
            Err(ProviderError::Unavailable(
                "conn_refused_or_timeout".to_string(),
            )),
        );
        let router = Router::new(vec![Box::new(first), Box::new(second)]);
        let out = router.dispatch_with_label("prompt").await;
        match out {
            Err(ProviderError::Unavailable(msg)) => {
                assert!(msg.contains("first: http_429"), "{msg}");
                assert!(msg.contains("second: conn_refused_or_timeout"), "{msg}");
            }
            other => panic!("expected aggregated Unavailable, got {other:?}"),
        }
    }

    /// A hand-written `Provider` (not the `RecordingProvider` test double) that never
    /// touches `dispatch_with_label` — only `dispatch` and `label()` — must still report
    /// its own label correctly when it is a `Router` hop, proving the *default*
    /// implementation (pairing `dispatch`'s result with `label()`) works for a realistic
    /// implementor, not just the double built for these tests.
    struct CustomLabeledProvider;

    #[async_trait::async_trait]
    impl Provider for CustomLabeledProvider {
        async fn dispatch(&self, _prompt: &str) -> Result<String, ProviderError> {
            Ok("from-custom-leaf".to_string())
        }

        fn label(&self) -> &'static str {
            "custom-leaf"
        }
    }

    #[tokio::test]
    async fn a_provider_with_only_a_custom_label_reports_it_through_the_router() {
        let router = Router::new(vec![Box::new(CustomLabeledProvider)]);
        let out = router.dispatch_with_label("prompt").await;
        assert_eq!(out, Ok(("from-custom-leaf".to_string(), "custom-leaf")));
    }

    #[tokio::test]
    async fn provider_router_forwards_prompt_byte_identical_no_mutation_seam() {
        // The Router/Provider seam takes `&str` in, returns owned `String` out —
        // there is no request-object hook a shared interceptor could attach to.
        // This proves the seam forwards the prompt verbatim; combined with
        // `provider_anthropic_cli_sends_byte_identical_request` (integration test)
        // that proves ClaudeCliDispatch's own argv/stdin/env are unchanged, the two
        // together close the cache-integrity guard end to end.
        let marker = "SENTINEL-PROMPT-\u{1F512}-do-not-rewrite-this-prefix";
        let recording = RecordingProvider::new(marker, Ok("ok".to_string()));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        struct Capturing {
            inner: RecordingProvider,
            seen: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        }
        #[async_trait::async_trait]
        impl Provider for Capturing {
            async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError> {
                *self.seen.lock().expect("lock poisoned") = Some(prompt.to_string());
                self.inner.dispatch(prompt).await
            }
        }
        let capturing = Capturing {
            inner: recording,
            seen: seen.clone(),
        };
        let router = Router::new(vec![Box::new(capturing)]);
        router
            .dispatch(marker)
            .await
            .expect("single-hop router with an Ok provider must succeed");
        assert_eq!(
            seen.lock().expect("lock poisoned").as_deref(),
            Some(marker),
            "router must forward the prompt unchanged — no transform seam exists"
        );
    }

    // ---- error classes ---------------------------------------------------------

    fn unavailable(reason: &str) -> ProviderError {
        ProviderError::Unavailable(reason.to_string())
    }

    #[test]
    fn each_reason_has_its_class() {
        use ErrorClass::*;
        for (reason, class) in [
            ("http_429", RateLimited),
            ("anthropic_cli_http_429", RateLimited),
            ("cooling_down", RateLimited),
            ("http_5xx", Server),
            ("anthropic_cli_http_5xx", Server),
            ("http_4xx", Rejected),
            ("anthropic_cli_http_4xx", Rejected),
            ("conn_refused_or_timeout", Unreachable),
            ("reviewer timed out after 100ms", Unreachable),
            ("reviewer_process_failed_exit_1", Process),
            ("reviewer spawn failed: x", Process),
            ("reviewer process has no PID", Process),
            ("reviewer stdin write: x", Process),
            ("reviewer I/O error: x", Process),
            ("openai_compat_malformed_response", Malformed),
            ("anthropic_cli_is_error", Other),
            ("subscription_hop_bedrock", Other),
            ("openai_compat_bad_scheme", Other),
            ("no_providers", Other),
            ("something a custom provider said", Other),
            ("upstream said: http_429", Other),
            ("first; http_429", Other),
            // A Router's aggregate: Server or Unreachable, then RateLimited, then the
            // class all rungs share.
            ("a: http_429; b: anthropic_cli_http_429", RateLimited),
            ("a: http_429; b: conn_refused_or_timeout", Unreachable),
            ("a: subscription_hop_bedrock; b: http_429", RateLimited),
            ("a: cooling_down; b: http_5xx", Server),
            ("a: http_4xx; b: http_4xx", Rejected),
            ("a: http_4xx; b: openai_compat_malformed_response", Other),
            ("router: a: http_5xx; b: http_4xx", Server),
            ("a: reviewer spawn failed: x", Process),
        ] {
            let transient = matches!(class, RateLimited | Server | Unreachable);
            for error in [
                unavailable(reason),
                ProviderError::Failed(reason.to_string()),
            ] {
                assert_eq!(error.class(), class, "{reason}");
                assert_eq!(error.is_transient(), transient, "{reason}");
            }
        }
    }

    /// Drives the paths that build a `ProviderError` without a child `claude`; those are
    /// driven by `tests/error_class.rs`.
    #[tokio::test]
    async fn every_reason_this_crate_builds_has_a_class_entry() {
        let mut built: Vec<ProviderError> = Vec::new();
        for url in ["not-a-url", "ftp://host/x"] {
            built.extend(validate_compat_url(url).err());
        }
        for body in ["not json", "{}"] {
            built.extend(extract_completion(body).err());
        }
        for base in ["", "ftp://host", "http://127.0.0.1:9"] {
            let rung = OpenAiCompat::new(base.to_string(), Duration::from_secs(5));
            built.extend(rung.dispatch("prompt").await.err());
        }
        for status in 0..=1023u16 {
            built.extend(classify_http_status(status).map(unavailable));
            let envelope = cli_error_envelope(Some(status));
            built.extend(classify_process_outcome(true, Some(0), &envelope).err());
        }
        built.extend(classify_process_outcome(false, Some(1), "").err());
        for var in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_URL",
            "ANTHROPIC_VERTEX_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
        ] {
            built.extend(subscription_redirect(&env(&[(var, "1")])).map(unavailable));
        }
        built.extend(Router::new(Vec::new()).dispatch("prompt").await.err());
        let (limited, _) = Scripted::rung("limited", Err("http_429"));
        let router = Router::new(vec![limited, Scripted::rung("down", Err("http_5xx")).0])
            .with_cooldown(Duration::from_secs(60));
        built.extend(router.dispatch("prompt").await.err());
        let cooled = router.dispatch("prompt").await.expect_err("both down");
        assert!(
            cooled.to_string().contains("limited: cooling_down"),
            "{cooled}"
        );
        built.push(cooled);
        // These need a child `claude` or cannot be triggered: the text their sites format.
        for reason in [
            "reviewer spawn failed: e",
            "reviewer process has no PID",
            "reviewer stdin write: e",
            "reviewer I/O error: e",
            "reviewer timed out after 1ms",
            "openai-compat payload serialization: e",
        ] {
            built.push(unavailable(reason));
        }

        let leaves: Vec<String> = built
            .iter()
            .flat_map(|e| {
                let text = e.to_string();
                text.split("; ")
                    .map(|hop| match hop.split_once(": ") {
                        Some(("limited" | "down", reason)) => reason.to_string(),
                        _ => hop.to_string(),
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        for reason in &leaves {
            assert!(
                token_class(reason).is_some(),
                "no class entry for {reason:?}"
            );
        }
        for (token, _) in REASON_CLASSES {
            assert!(
                leaves.iter().any(|reason| reason.starts_with(token)),
                "entry {token:?} is reached by no path driven here"
            );
        }

        let source = include_str!("lib.rs");
        let production = source.split("\nmod tests {").next().unwrap_or(source);
        assert_eq!(
            production.matches("ProviderError::Unavailable(").count()
                + production.matches("ProviderError::Failed(").count(),
            25,
            "a ProviderError site was added or removed: drive its reason above and give it \
             a REASON_CLASSES entry, then update this count"
        );
    }

    // ---- cooldown and routing events ------------------------------------------

    /// A rung that gives the same answer every time and counts how often it is asked.
    struct Scripted {
        label: &'static str,
        answer: Result<&'static str, &'static str>,
        calls: Arc<AtomicUsize>,
    }

    impl Scripted {
        fn rung(
            label: &'static str,
            answer: Result<&'static str, &'static str>,
        ) -> (Box<dyn Provider>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let rung = Self {
                label,
                answer,
                calls: calls.clone(),
            };
            (Box::new(rung), calls)
        }
    }

    #[async_trait::async_trait]
    impl Provider for Scripted {
        async fn dispatch(&self, _prompt: &str) -> Result<String, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer.map(str::to_string).map_err(unavailable)
        }
        fn label(&self) -> &'static str {
            self.label
        }
    }

    fn count(calls: &AtomicUsize) -> usize {
        calls.load(Ordering::SeqCst)
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn a_rate_limited_rung_is_skipped_until_the_cooldown_ends() {
        let (limited, asked) = Scripted::rung("limited", Err("http_429"));
        let router =
            Router::new(vec![limited, Scripted::rung("ok", Ok("answer")).0]).with_cooldown(MINUTE);
        for _ in 0..2 {
            assert_eq!(router.dispatch("p").await, Ok("answer".to_string()));
        }
        assert_eq!(count(&asked), 1);
        tokio::time::advance(MINUTE - Duration::from_millis(1)).await;
        assert!(router.dispatch("p").await.is_ok());
        assert_eq!(count(&asked), 1, "still inside the window");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(router.dispatch("p").await.is_ok());
        assert_eq!(count(&asked), 2, "the window has ended");
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_rate_limit_cools_a_rung_and_only_when_asked_for() {
        for (reason, cooldown, expected) in [
            ("http_429", None, 2),
            ("http_5xx", Some(MINUTE), 2),
            ("conn_refused_or_timeout", Some(MINUTE), 2),
            ("anthropic_cli_http_429", Some(MINUTE), 1),
        ] {
            let (first, asked) = Scripted::rung("first", Err(reason));
            let mut router = Router::new(vec![first, Scripted::rung("ok", Ok("a")).0]);
            if let Some(window) = cooldown {
                router = router.with_cooldown(window);
            }
            for _ in 0..2 {
                assert!(router.dispatch("p").await.is_ok());
            }
            assert_eq!(count(&asked), expected, "{reason} {cooldown:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_rate_limited_failed_result_cools_its_rung() {
        let limited = ProviderError::Failed("http_429".to_string());
        let router = Router::new(vec![
            Box::new(RecordingProvider::new("limited", Err(limited.clone()))),
            Scripted::rung("down", Err("http_5xx")).0,
        ])
        .with_cooldown(MINUTE);
        assert_eq!(router.dispatch("p").await, Err(limited));
        assert_eq!(
            router.dispatch("p").await,
            Err(unavailable("limited: cooling_down; down: http_5xx"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn when_every_rung_is_cooling_down_they_are_all_tried_in_order() {
        let (one, first) = Scripted::rung("one", Err("http_429"));
        let (two, second) = Scripted::rung("two", Err("anthropic_cli_http_429"));
        let router = Router::new(vec![one, two]).with_cooldown(MINUTE);
        let expected = unavailable("one: http_429; two: anthropic_cli_http_429");
        for call in 1..=2 {
            assert_eq!(router.dispatch("p").await, Err(expected.clone()));
            assert_eq!((count(&first), count(&second)), (call, call));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cooldown_holds_across_concurrent_calls() {
        let (limited, asked) = Scripted::rung("limited", Err("http_429"));
        let router = Arc::new(
            Router::new(vec![limited, Scripted::rung("ok", Ok("answer")).0])
                .with_cooldown(MINUTE * 60),
        );
        let calls: Vec<_> = (0..64)
            .map(|_| {
                let router = router.clone();
                tokio::spawn(async move { router.dispatch("p").await })
            })
            .collect();
        for call in calls {
            assert_eq!(call.await.expect("task"), Ok("answer".to_string()));
        }
        let after_the_burst = count(&asked);
        assert!(router.dispatch("p").await.is_ok());
        assert_eq!(count(&asked), after_the_burst);
    }

    type Seen = Arc<Mutex<Vec<RouteEvent>>>;

    fn recording(router: Router) -> (Router, Seen) {
        let seen = Seen::default();
        let sink = seen.clone();
        let router = router.with_observer(move |event| {
            sink.lock().expect("lock").push(event.clone());
        });
        (router, seen)
    }

    fn summary(seen: &Seen) -> Vec<(&'static str, usize, RouteOutcome, Option<ErrorClass>)> {
        seen.lock()
            .expect("lock")
            .drain(..)
            .map(|e| (e.rung, e.position, e.outcome, e.class))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn an_observer_gets_one_event_per_rung_the_call_considered() {
        use RouteOutcome::*;
        let (router, seen) = recording(
            Router::new(vec![
                Scripted::rung("limited", Err("http_429")).0,
                Scripted::rung("ok", Ok("a")).0,
                Scripted::rung("unreached", Ok("b")).0,
            ])
            .with_cooldown(MINUTE),
        );
        assert!(router.dispatch("p").await.is_ok());
        assert_eq!(
            summary(&seen),
            [
                ("limited", 0, Unavailable, Some(ErrorClass::RateLimited)),
                ("ok", 1, Served, None),
            ]
        );
        assert!(router.dispatch("p").await.is_ok());
        assert_eq!(
            summary(&seen),
            [
                ("limited", 0, Skipped, Some(ErrorClass::RateLimited)),
                ("ok", 1, Served, None),
            ]
        );

        let failing = RecordingProvider::new("bad", Err(ProviderError::Failed("no".into())));
        let (router, seen) = recording(Router::new(vec![Box::new(failing)]));
        assert!(router.dispatch("p").await.is_err());
        assert_eq!(
            summary(&seen),
            [("bad", 0, Failed, Some(ErrorClass::Other))]
        );
        assert_eq!(
            [Served, Unavailable, Failed, Skipped].map(RouteOutcome::as_str),
            ["served", "unavailable", "failed", "skipped"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_times_its_rung() {
        struct Slow;
        #[async_trait::async_trait]
        impl Provider for Slow {
            async fn dispatch(&self, _prompt: &str) -> Result<String, ProviderError> {
                tokio::time::sleep(MINUTE).await;
                Ok("done".to_string())
            }
        }
        let (router, seen) = recording(Router::new(vec![Box::new(Slow)]));
        assert!(router.dispatch("p").await.is_ok());
        assert_eq!(seen.lock().expect("lock")[0].elapsed, MINUTE);
    }

    #[tokio::test]
    async fn an_event_carries_no_prompt_completion_url_or_key() {
        let leaky = "http://SENTINEL-host/?key=sk-SENTINEL";
        let (router, seen) = recording(Router::new(vec![
            Scripted::rung("down", Err(leaky)).0,
            Scripted::rung("ok", Ok("SENTINEL-completion")).0,
        ]));
        assert!(router.dispatch("SENTINEL-prompt").await.is_ok());
        let events = format!("{:?}", seen.lock().expect("lock"));
        assert!(events.contains("down"), "{events}");
        assert!(!events.contains("SENTINEL"), "{events}");
    }

    #[tokio::test]
    async fn a_panicking_observer_does_not_break_the_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let router = Router::new(vec![
            Scripted::rung("down", Err("http_5xx")).0,
            Scripted::rung("ok", Ok("answer")).0,
        ])
        .with_observer(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            panic!("observer bug");
        });
        assert_eq!(router.dispatch("p").await, Ok("answer".to_string()));
        assert_eq!(count(&calls), 2, "later events are still delivered");
    }

    /// The documented cost of a slow observer: it runs before the next rung starts, so it
    /// delays the call and changes nothing else.
    #[tokio::test]
    async fn a_slow_observer_delays_the_call_and_keeps_its_result() {
        type Log = Arc<Mutex<Vec<String>>>;
        struct Logged(&'static str, Result<&'static str, &'static str>, Log);
        #[async_trait::async_trait]
        impl Provider for Logged {
            async fn dispatch(&self, _prompt: &str) -> Result<String, ProviderError> {
                self.2.lock().expect("lock").push(format!("ask {}", self.0));
                self.1.map(str::to_string).map_err(unavailable)
            }
            fn label(&self) -> &'static str {
                self.0
            }
        }
        let log = Log::default();
        let sink = log.clone();
        let router = Router::new(vec![
            Box::new(Logged("a", Err("http_5xx"), log.clone())),
            Box::new(Logged("b", Ok("answer"), log.clone())),
        ])
        .with_observer(move |e| {
            std::thread::sleep(Duration::from_millis(20));
            sink.lock().expect("lock").push(format!("saw {}", e.rung));
        });
        assert_eq!(router.dispatch("p").await, Ok("answer".to_string()));
        assert_eq!(
            *log.lock().expect("lock"),
            ["ask a", "saw a", "ask b", "saw b"]
        );
    }

    #[tokio::test]
    async fn an_empty_router_says_no_providers() {
        assert_eq!(
            Router::new(Vec::new()).dispatch("prompt").await,
            Err(ProviderError::Unavailable("no_providers".to_string()))
        );
    }

    #[test]
    fn provider_unavailable_cases_fixture_matches_classification() {
        // Parity fixture: cascadr's canonical unavailable-status table. Vendored
        // under tests/fixtures/ so the crate is standalone; set
        // $CASCADR_PARITY_FIXTURE to check an external copy for drift (e.g. a
        // driving loop's own classifier).
        let path = std::env::var("CASCADR_PARITY_FIXTURE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/provider_unavailable_cases.json")
            });
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("fixture must exist at {}: {e}", path.display()));
        let table: Value = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("fixture must be valid JSON: {e}"));
        let obj = table.as_object().expect("fixture must be a JSON object");
        assert!(!obj.is_empty(), "fixture must not be empty");
        for (case, expected) in obj {
            let expected_unavailable = expected
                .as_bool()
                .unwrap_or_else(|| panic!("case {case} value must be a bool"));
            let actual_unavailable = match case.strip_prefix("http_") {
                Some(code_str) => {
                    let status: u16 = code_str
                        .parse()
                        .unwrap_or_else(|_| panic!("case {case} must encode a status code"));
                    is_unavailable_status(status)
                }
                // conn_refused / timeout: no HTTP response is ever received — always
                // classified Unavailable(conn_refused_or_timeout).
                None => true,
            };
            assert_eq!(
                actual_unavailable, expected_unavailable,
                "case {case} classification mismatch"
            );
        }
    }
}
