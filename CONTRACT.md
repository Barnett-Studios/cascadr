# cascadr — Contract

cascadr is the **Router** component: `dispatch(prompt) → completion` over a cost-ordered,
fail-open cascade. Library crate + thin CLI.

## The cache-integrity invariant (why the Router can't be a proxy)

> No rung proxies a subscription cockpit's credentials. The `anthropic-cli` (`claude -p`) hop is
> invoked as a direct child process, never through a network proxy — a proxy on that path breaks
> Anthropic prompt-cache integrity. An OpenAI-compatible gateway (LiteLLM, OpenRouter) may fill the
> *paid* rungs, but it **cannot** replace the never-proxied subscription hop. This is the one part
> of the Router that stays ours; everything else is swappable.

`ClaudeCliDispatch` enforces its half: if the child's environment carries an
`ANTHROPIC_*_BASE_URL` (or `ANTHROPIC_API_URL`) with a non-empty value, or `CLAUDE_CODE_USE_BEDROCK`
with any value other than a known-falsy one (`"0"`/`"false"`/`"no"`/`"off"`, case-insensitive, same
as empty), `dispatch` returns `Unavailable("subscription_hop_proxied_…")` /
`Unavailable("subscription_hop_bedrock")` **without spawning**, and the Router advances to the next
rung. `CLAUDE_CODE_USE_BEDROCK` does not proxy the subscription — it replaces it with Bedrock, using
the `AWS_*` credentials `ENV_PREFIX` forwards by name — but it is refused for the same reason: same
argv, same stdin, no subscription hop, nothing reporting it. The reason names the variable, never
its value — a url never enters a classified reason.

The two checks differ because the vars differ: a URL var is a destination, so empty is the only
"nobody filled this in" shape and anything else refuses. `CLAUDE_CODE_USE_BEDROCK` is a boolean
switch, so "is it set" is the wrong question — an operator who explicitly turned it off must not
lose the free rung — but the safe direction flips too: the falsy set is a fixed, known list, and
anything NOT in it refuses, including a value this list has never seen. Trusting an unrecognized
value as "probably off" would be the fail-open mistake this guard exists to prevent.

The rule is "an allowlisted var that names where the request goes", not a fixed list of names, and
it under-flags rather than over-flags: a redirect var named something else is missed; a direct hop is
never refused. `CLAUDE_CODE_USE_BEDROCK` is deliberately named in `ENV_EXACT`, so it does not fall
under that under-flagging allowance — it is checked explicitly (cascadr#23). What this still does
**not** cover is a third-party `Provider` in the first slot that proxies the subscription itself, or
any other Claude Code redirect switch (e.g. a Vertex equivalent) not yet in `ENV_EXACT` — the check
lives in the hop this crate spawns, over the names that hop is actually given.

## Fail-open semantics

`Router::dispatch` walks the providers in order and returns the first `Ok(completion)`. A rung that
is *unavailable* (down, non-2xx, rate-limited, an `anthropic-cli` `is_error` body, or a
subprocess rung that **exited non-zero**) maps to `ProviderError::Unavailable` and the Router
advances to the next rung. Only when **every** rung is unavailable does `dispatch` return an error.
A router with no rungs returns `Unavailable("no_providers")`.
A genuine task failure (a real completion that happens to be wrong) is a completion, not an
unavailability — it surfaces downstream, not swallowed.

`Router::dispatch_with_label` walks the same hops and returns the same completion, paired with
the **serving hop's own label** — never the Router's own constant `"router"` — through any depth
of `Router`-inside-`Router` nesting (attestr#1: an independence check compares harness labels,
and `author="…"` vs `reviewer="router"` would never match, passing on every call). An error from
either method carries no label; a label only exists once something has actually answered. Any
`Provider` that overrides `dispatch_with_label` directly (rather than taking the default, which
pairs `dispatch`'s result with `label()`) must keep it consistent with `dispatch`:
`self.dispatch(p) == self.dispatch_with_label(p).map(|(s, _)| s)` for every `p`, always. `Router`
is the one type in this crate that overrides it, precisely to replace its own label with the
leaf's.

### Availability failover, not a quality router

**cascadr never inspects a completion's content, and never escalates because an answer was
poor.** A reachable rung's `Ok` ends the cascade. That is a scope, not an oversight: OpenRouter's
price/quality tiers and LiteLLM's model-group routing decide *which* model should answer; cascadr
decides *whether the cheap hop answered at all*, and the one hop it exists for
([`ClaudeCliDispatch`](#the-cache-integrity-invariant-why-the-router-cant-be-a-proxy)) is the one
those tools structurally cannot cover.

`ProviderError::Failed` is the escalation-**suppression** signal: a reachable backend produced a
result that is not worth retrying elsewhere, so the Router returns it instead of advancing. Only
`OpenAiCompat` raises it today, on a payload that will not serialize — correctly, since no other
rung would serialize it either.

**A caller that does want to gate on quality already can, by composition:** implement `Provider`
as a wrapper that delegates, scores the completion, and returns `Ok` or `Failed`. Placed after a
rung it ends the cascade; the trait is public and the Router honours the variant from any
implementation, which `a_caller_can_force_escalation_by_composition` proves through the public
surface. No hook is shipped for it because a wrapper is the hook, and the scoring function is the
caller's — cascadr has no basis for one.

## Error classes

`ProviderError::class()` returns an `ErrorClass` (`#[non_exhaustive]`), read from the reason.
`is_transient()` is true for `RateLimited`, `Server` and `Unreachable`.

Every failed `curl` call reads `conn_refused_or_timeout`, so `Unreachable`: refused or timed out, but
also a host that does not resolve, a bad certificate or a malformed URL, which no retry fixes. A
caller should limit its retries. A 3xx answer is not followed; it reads `http_4xx`, so `Rejected`.

| Class | Reasons |
|---|---|
| `RateLimited` | `http_429`, `anthropic_cli_http_429`, `cooling_down` |
| `Server` | `http_5xx`, `anthropic_cli_http_5xx` |
| `Rejected` | `http_4xx`, `anthropic_cli_http_4xx` |
| `Unreachable` | `conn_refused_or_timeout` (also when `curl` itself cannot start), `reviewer timed out after …` |
| `Process` | `reviewer spawn failed: …`, `reviewer process has no PID`, `reviewer stdin write: …`, `reviewer I/O error: …`, `reviewer_process_failed_exit_…` |
| `Malformed` | `openai_compat_malformed_response` |
| `Other` | `anthropic_cli_is_error`, `subscription_hop_…`, `openai_compat_bad_scheme`, `openai_compat_unconfigured`, `openai-compat payload serialization: …`, `no_providers`, and every reason this crate does not know |

A `Router`'s aggregated reason (`label: reason; label: reason`) has one class: the first `Server`
or `Unreachable` rung's; failing that `RateLimited` if any rung was; failing that the class all
rungs share; otherwise `Other`. So a `RateLimited` cascade is one where no rung can recover sooner
than a rate limit lifts. A custom provider's reason of the form `word: known_reason` reads as such
a rung. A routing event carries each rung's own class.

## Cooldown

`Router::with_cooldown(window)` is off by default. A rung whose error class is `RateLimited` is
skipped by that `Router` for `window` and named `cooling_down` in the aggregated reason. When every
rung is cooling down as a call starts, that call tries them all in order. When only some are, the
skipped ones are not asked, even if every other rung is unavailable. The state is shared by
concurrent calls; a call already in a rung is not interrupted. A `Failed` result with a
`RateLimited` reason ends its call and cools the rung too.

## Routing events

`Router::with_observer(f)` hands `f` one `RouteEvent` per rung the call considered: `rung` (label),
`position` (from 0), `outcome` (`Served`, `Unavailable`, `Failed`, `Skipped`), `class` (`None`
when served) and `elapsed` (zero when skipped). Rungs after the one that ends the call get none,
and neither does an empty router. No event carries the prompt, the completion, a reason string, a
URL or a key. With an observer set, that `Router` prints no `[router] ⚠ …` line; without one the
line is printed for each unavailable or skipped rung.

The observer runs inline, after its rung and before the next. A panic in it is caught and the call
goes on (the process's panic hook still runs; under `panic = "abort"` nothing is caught). A slow
observer delays the call by as long as it takes and cannot change the outcome.

## One completion shape, whichever rung answers

`Ok(String)` is the **completion text**, never a provider's transport envelope. The
`anthropic-cli` rung unwraps `{"result": …}` (and `{"text": …}`) from
`claude -p --output-format json`; the openai-compat rung already returned
`choices[0].message.content`. Before cascadr#8 a consumer got a JSON envelope or a bare string
depending on which rung answered, and a mid-cascade failover changed the shape underneath it.

The unwrap fails open: anything that is not a recognised envelope with a string under those keys
is the completion as-is. That includes a string a consumer's own unwrapper already extracted, so
a consumer still compensating for the old divergence is unaffected — those keys are simply absent.
The keys match attestr's `reviewer::extract_text`, which existed *because* of this divergence;
two unwrappers that disagreed would be their own defect.

For a subprocess rung the **exit status is authoritative**: a non-zero exit is never an
`Ok(completion)`, whatever it printed on stdout. Stdout is consulted only to give the failure a more
precise name. Trusting stdout over the exit code is what made a crashed `claude` serve its panic
message as a reviewer verdict (cascadr#2).

**An `is_error` envelope names the status it carries.** The envelope states one in
`api_error_status`, so the reason is `anthropic_cli_http_429` / `_http_5xx` / `_http_4xx`, mapped
through the same `classify_http_status` table the HTTP rung uses so the two cannot disagree about
429 or about the 4xx/5xx boundary. An envelope with no status, or one outside that table, keeps the
generic `anthropic_cli_is_error`.

This is a *naming* guarantee, not a routing one: every classified envelope is still `Unavailable`
and still fails over. It exists because the token is what a consumer keys a tier policy on, and one
token for every error meant a model-name typo (`api_error_status: 404`, exit 0) was indistinguishable
from an exhausted subscription — enough, in the assembly this crate was extracted from, to latch
"Max20 exhausted" and abandon the free rungs for the rest of an attempt loop (cascadr#6).

**Escalation suppression (making a status `Failed` instead of `Unavailable`) remains undecided,
on purpose, and that 404 is why.** `anthropic-cli`'s model comes from cascadr's own `--model`
argument; `openai-compat`'s model comes from the independent `LLM_OPENAI_COMPAT_MODEL` env var —
not the same identifier space, so a 404 "unrecognized model" on one rung says nothing about the
other, and suppressing escalation on it would wrongly abandon a rung that might well answer.
The same independence holds for a captured 401/403 (separate credentials per rung), should one
ever be captured. `tests/fixtures/is_error_unrecognized_model.json` is the real, unedited artifact
this reasoning was re-checked against (cascadr#6) — committed specifically so the next person
re-litigating this has a real sample to argue from, not only prose. Usage-limit/rate-limit shapes
remain unclassified for a different reason: producing one on demand means actually exhausting a
Max20 window, which is not something to do deliberately to harvest a fixture.

## Subprocess lifetime

**A rung that has given up does not leave its process running.** Every spawned command sets
`kill_on_drop`, so a dispatch that returns `Err` — or a future the caller simply drops — takes its
child with it. Only the timeout branch used to kill anything, so a failed `child.id()`, a failed
stdin write, or a cancellation left a detached `claude -p` spending subscription tokens with nobody
left to read its answer (cascadr#4).

The `anthropic-cli` rung runs its child in **its own process group**, and kills the whole group on
both the timeout path (SIGTERM, then SIGKILL after 5s) and the stdin-write failure (SIGKILL
immediately — nothing there has been given a request to finish, so there is nothing to shut down
gracefully and no reason to make an error path wait).

Stated residual: `kill_on_drop` signals the direct child only. If the future is **dropped** — rather
than returning through one of those two paths — after `claude` has spawned tools of its own, those
descendants are reparented rather than killed. The token-spending process itself always dies.

## Library API

```rust
pub trait Provider: Send + Sync {
    async fn dispatch(&self, prompt: &str) -> Result<String, ProviderError>;
    fn label(&self) -> &'static str { "provider" }   // telemetry only — never a url/secret
    // default: pairs dispatch()'s result with label(); Router overrides this to report
    // the serving hop's own label instead of its own constant "router" (see above).
    async fn dispatch_with_label(&self, prompt: &str)
        -> Result<(String, &'static str), ProviderError>;
}
pub struct ClaudeCliDispatch {
    pub model: String, pub timeout: Duration, pub work_dir: PathBuf,
    pub skip_permissions: bool,          // default false — see below
}
impl ClaudeCliDispatch { pub fn new(model: String, timeout: Duration, work_dir: PathBuf) -> Self; }
pub fn claude_argv(model: &str, skip_permissions: bool) -> Vec<String>;
pub struct OpenAiCompat { /* … */ }   // from_env: $LLM_OPENAI_COMPAT_URL + $LLM_OPENAI_COMPAT_MODEL
pub struct Router { /* … */ }         // Router::new(Vec<Box<dyn Provider>>)
impl Router {
    pub fn with_cooldown(self, window: Duration) -> Self;
    pub fn with_observer(self, observer: impl Fn(&RouteEvent) + Send + Sync + 'static) -> Self;
}
pub enum ProviderError { Unavailable(String), /* … */ }
impl ProviderError { pub fn class(&self) -> ErrorClass; pub fn is_transient(&self) -> bool; }
pub enum ErrorClass { RateLimited, /* … */ }   // non_exhaustive; as_str()
pub struct RouteEvent { pub rung, position, outcome, class, elapsed }   // non_exhaustive
pub enum RouteOutcome { Served, Unavailable, Failed, Skipped }          // non_exhaustive; as_str()
pub fn classify_http_status(status: u16) -> Option<&'static str>;
pub fn is_unavailable_status(status: u16) -> bool;
pub fn classify_anthropic_cli(stdout: &str) -> Option<&'static str>;
pub fn filter_child_env(parent: &BTreeMap<String,String>) -> BTreeMap<String,String>;
```

### The permissions posture is the caller's to choose

`--dangerously-skip-permissions` is passed to the child `claude` **only when
`skip_permissions` is set**, and it defaults to `false`. The flag disables Claude Code's
permission checks for the child, in `work_dir`, with the caller's credentials.

That is defensible when the process is already contained — which is what this crate's original
unconditional use assumed, because it grew out of a sandboxed measurement harness. It is not an
assumption a library may make on a consumer's behalf: a consumer that merely links cascadr
inherited the posture silently, in its own cwd, having never asked for it (cascadr#11). Only the
caller knows the containment story, so only the caller may opt in.

`ClaudeCliDispatch::new` is the supported constructor and yields the safe posture. Prefer it over a
struct literal — further fields can then be added without breaking you.

`filter_child_env` is the credential-filtering seam beside the Router: only an allowlisted
set of env vars crosses into the `claude -p` child, so an unrelated host secret cannot leak into
the subscription hop.

## CLI

```
cascadr [--model <name>] [--prompt <text>] [--events]   # prompt also read from stdin
cascadr --version | -V                                  # first argument only
```

Exit `0` completion · `1` a rung failed (`cascadr: rung failed: <label>: <reason>`) or all rungs
unavailable · `64` usage. Built from env: `claude -p` rung (needs `claude` on PATH) then
`$LLM_OPENAI_COMPAT_URL` if set.

`--events` writes one JSON object per rung to stderr in place of the `[router] ⚠ …` line, with keys
`rung`, `position`, `outcome`, `class` (`null` when served) and `elapsed_ms`. The final
`cascadr: …` message of a failed run is still plain text.

## What the compat rung can talk to

`OpenAiCompat` speaks to a **key-injecting gateway** — LiteLLM, or anything else that holds the
provider credential and adds the `Authorization` header on its way out. It sends **no auth header
of its own**, and that is a posture rather than a gap: the process never holds provider keys, which
is the same reason the SSRF guard allows `https` to any host (`validate_compat_url`). A component
that carried keys would have to be trusted with them by every consumer that links it.

So pointing `LLM_OPENAI_COMPAT_URL` straight at `api.openai.com` or OpenRouter **does not work** —
they answer 401, the rung classifies it `http_4xx`, and the cascade fails past it. Loud, and
correct, but it is not a configuration to attempt: run a gateway (cascadr#10). The README's
"LiteLLM/OpenRouter/Portkey drop in as the paid rung" was true of the first and not of the others,
which are provider APIs in this position rather than proxies.

Configuration is `LLM_OPENAI_COMPAT_URL` plus `LLM_OPENAI_COMPAT_MODEL`. The model is optional — a
gateway with a configured default is a real deployment — but until cascadr#10 it was unreachable
through `from_env` at all, so the payload omitted `model` and most gateways answered 400.

## Swap-in

LiteLLM / OpenRouter / Portkey fill the paid rungs behind `Provider` (`OpenAiCompat` already speaks
OpenAI-compat, to a gateway — see above). They are *partial* swaps — the `anthropic-cli` hop stays cascadr's by the invariant
above. Semver on the crate; the trait, the `ProviderError` unavailability contract, the env config
(`LLM_OPENAI_COMPAT_URL`, `LLM_OPENAI_COMPAT_MODEL` — read by `OpenAiCompat::from_env`), and the CLI are the stable surface.

> Note: multi-rung orchestration (`LLM_CLOUD`) and a local-fleet rung belong to a wider cascade
> that layers cascadr in as its never-proxied subscription + paid rungs — not to this crate.
