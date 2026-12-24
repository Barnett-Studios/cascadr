# cascadr

[![CI](https://github.com/Barnett-Studios/cascadr/actions/workflows/ci.yml/badge.svg)](https://github.com/Barnett-Studios/cascadr/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/cascadr)](https://crates.io/crates/cascadr)
[![Downloads](https://img.shields.io/crates/d/cascadr)](https://crates.io/crates/cascadr)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

**Executor: routing · Stable** — feature-complete; maintenance only. The scope is finished,
not abandoned. See the [component map](https://github.com/Barnett-Studios) for how this fits the rest.

cascadr dispatches a prompt down an ordered list of providers ("rungs"), stopping at the first
that returns a completion and *failing open* past any rung that is unavailable (down,
rate-limited, errored). This crate implements two: your Claude subscription, called directly as
`claude -p` (`anthropic-cli`), then a paid `OpenAI-compatible` endpoint. A local-fleet rung can be
layered in by a wider cascade, not here.

> Part of the Barnett Studios agentic-harness toolkit → cxpak · commitward · abproof · **cascadr** · …

## What it looks like

Here `claude` is not on `PATH`, and a local stub with a canned reply stands in for the paid gateway.
The second run also points the subscription at a proxy and the paid rung at a dead port:

```console
$ export LLM_OPENAI_COMPAT_URL=http://127.0.0.1:8765
$ cascadr --prompt "Say hello."
[router] ⚠ anthropic-cli unavailable → openai-compat
Hello from the second rung.
$ ANTHROPIC_BASE_URL=http://127.0.0.1:4000 LLM_OPENAI_COMPAT_URL=http://127.0.0.1:9 \
    cascadr --prompt "Say hello."; echo "exit $?"
[router] ⚠ anthropic-cli unavailable → openai-compat
[router] ⚠ openai-compat unavailable → none
cascadr: every rung was unavailable: anthropic-cli: subscription_hop_proxied_anthropic_base_url; openai-compat: conn_refused_or_timeout
exit 1
```

## Why this exists

**A subscription cockpit's hop cannot be routed through a proxy without breaking prompt-cache
integrity.** The cache is keyed on the request as the vendor's own client sends it; put a proxy in
front and you are no longer sending that request. The cache misses, you pay full input cost on every
turn, and nothing in the stack tells you — the failure is a silent bill, not an error.

So that rung has to be a direct child-process call to `claude -p`. Not a design preference: a
constraint on what any router covering that hop is allowed to do.

This is the whole reason cascadr is not simply LiteLLM. LiteLLM, OpenRouter and Portkey are proxies,
and a proxy is exactly the thing the constraint forbids in that slot. They drop in perfectly *behind*
the same `Provider` trait as the paid rung — cascadr does not replace them and does not try to. It
covers the one hop they structurally cannot.

**Precisely, for the paid rung:** point `LLM_OPENAI_COMPAT_URL` at a gateway that **injects the
provider key** — cascadr sends no `Authorization` header, because this process never holds provider
credentials. A provider API in that slot (`api.openai.com`, OpenRouter's own endpoint) answers 401,
which the cascade reports as `http_4xx` and fails past. Set `LLM_OPENAI_COMPAT_MODEL` too unless the
gateway has a default; without a model most gateways answer 400 (cascadr#10).

If you are not routing through a subscription cockpit, you do not need cascadr. Use LiteLLM.

**Enforced where it is breakable:** the `anthropic-cli` hop refuses to run when the environment
reaching the child redirects the Anthropic endpoint — any `ANTHROPIC_*_BASE_URL` (or the older
`ANTHROPIC_API_URL`). That is the realistic way this invariant gets broken in practice: cascadr
forwards every `ANTHROPIC_*` var to the child by design, so one `ANTHROPIC_BASE_URL` sends
`claude -p` through LiteLLM with identical argv and identical stdin, and nothing reports it. The hop
now returns `Unavailable("subscription_hop_proxied_…")` **before spawning anything**, and the
cascade falls through to a paid rung. A test asserts no child process is created, not merely that
the answer is discarded — by the time a request has left, the cache is already gone.

The same refusal covers `CLAUDE_CODE_USE_BEDROCK` (cascadr#23): it doesn't proxy the subscription,
it replaces it with Bedrock outright, using the `AWS_*` credentials cascadr forwards by name —
same argv, same stdin, no subscription hop, and (absent this guard) nothing reporting it either.
Any value other than a known-falsy one (`"0"`/`"false"`/`"no"`/`"off"`, any case) refuses, fail-safe:
an unrecognized value is treated as the switch being on, not trusted as off.

**Honest limit:** `Router` still accepts any `Vec<Box<dyn Provider>>` and cannot tell a direct hop
from a proxying one, so a *third-party* provider that proxies the subscription while occupying the
first slot is not detected — the check above lives in `ClaudeCliDispatch`, the hop this crate owns
and spawns. [#9](https://github.com/Barnett-Studios/cascadr/issues/9) proposed a declared
capability flag on the trait for that case; it is not implemented here, because a flag defaulting to
"I do not proxy" is a promise from exactly the provider whose promise is in question.

**Scope, stated because it is easy to assume otherwise:** cascadr is **availability failover, not
a quality router**. It never inspects a completion's content — a reachable rung's answer ends the
cascade, however poor it is. OpenRouter and LiteLLM route on capability and price; cascadr decides
whether the *free* hop answered. A caller that wants to reject an answer and force escalation
implements `Provider` as a scoring wrapper and returns `ProviderError::Failed`; the Router honours
that from any implementation ([#3](https://github.com/Barnett-Studios/cascadr/issues/3)).

## Install

```sh
brew install Barnett-Studios/tap/cascadr   # macOS/Linux
cargo install cascadr                      # any platform
# container: openai-compat rung only — the image has no `claude`, by design (see
# "Why this exists" above). Point LLM_OPENAI_COMPAT_URL at an https gateway (http
# works only to the container's OWN loopback, which the host is not), or build a
# derived image that adds `claude` for the subscription rung too (cascadr#26).
docker run --rm -i -e LLM_OPENAI_COMPAT_URL=https://your-gateway \
  -e LLM_OPENAI_COMPAT_MODEL=your-model-name \
  ghcr.io/barnett-studios/cascadr --model sonnet
```

Linux release binaries (`x86_64`/`aarch64-unknown-linux-gnu`) target **glibc 2.28+** — Debian 10+,
Ubuntu 18.04+, RHEL 8+, Amazon Linux 2023, built with [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild)
so the floor is pinned rather than inherited from whatever the CI runner's own glibc happens to be
(.github#20).

## Use

```sh
echo "Explain the borrow checker in one sentence." | cascadr --model sonnet
cascadr --prompt "2 + 2 = ?"    # or pass inline
```

The cascade is built from the environment: the `claude -p` rung first (needs `claude` on PATH),
then an OpenAI-compatible rung if `LLM_OPENAI_COMPAT_URL` is set. Exit `0` on a completion,
`1` if a rung failed or every rung was unavailable, `64` on a usage error. `cascadr --version`
(or `-V`) prints `cascadr <version>` and exits `0`.

`--events` replaces the `[router] ⚠ …` line with one JSON object per rung on stderr, without the
prompt, the completion, a URL or a key. A run that ends without a completion still prints its
`cascadr: …` message after them.

```console
$ cascadr --events --prompt "Say hello." 2>events.jsonl
Hello from the second rung.
$ cat events.jsonl
{"rung":"anthropic-cli","position":0,"outcome":"unavailable","class":"process","elapsed_ms":4}
{"rung":"openai-compat","position":1,"outcome":"served","class":null,"elapsed_ms":212}
```

## As a library

```toml
[dependencies]
cascadr = "0.3"
```

```rust
use cascadr::{ClaudeCliDispatch, OpenAiCompat, Provider, Router};

// `new` keeps the child's permission checks ON. Opt out only under your own sandbox:
//   ClaudeCliDispatch { skip_permissions: true, ..ClaudeCliDispatch::new(..) }
let anthropic = ClaudeCliDispatch::new(model, timeout, work_dir);
let mut providers: Vec<Box<dyn Provider>> = vec![Box::new(anthropic)];
if let Some(rung) = OpenAiCompat::from_env(timeout) { providers.push(Box::new(rung)); }
let completion = Router::new(providers).dispatch(prompt).await?;
```

**Tell failures apart** without reading the reason:

```rust
if let Err(e) = router.dispatch(prompt).await {
    match e.class() {
        ErrorClass::Rejected => eprintln!("check the gateway's key and model"),
        _ if e.is_transient() => eprintln!("try again later"),
        _ => eprintln!("{e}"),
    }
}
```

**Cool down a rate-limited rung.** Off by default. While it cools, calls on the same `Router` skip
it, unless every rung is cooling down:

```rust
let router = Router::new(providers).with_cooldown(Duration::from_secs(60));
```

**Watch the routing.** The observer replaces the stderr line. It runs inline: a panic in it is
caught, and a slow one delays the call.

```rust
let router = Router::new(providers).with_observer(|event| {
    eprintln!("{} {} {:?}", event.rung, event.outcome.as_str(), event.elapsed);
});
```

Implement `Provider` to add a rung; order them cheapest-first. `classify_http_status` /
`classify_anthropic_cli` map an upstream failure to "unavailable" so the Router walks to the
next rung instead of surfacing a fake completion.

See [`CONTRACT.md`](CONTRACT.md).

## Verify a download

Releases after v0.3.2 carry, for each archive, a keyless [cosign](https://github.com/sigstore/cosign)
signature bundle (`<archive>.sigstore.json`), and one `SHA256SUMS` over all archives. v0.3.2 and
earlier have neither.

With cosign 3, download an archive and its bundle from the release page, then:

```sh
cosign verify-blob cascadr-x86_64-unknown-linux-gnu.tar.gz \
  --bundle cascadr-x86_64-unknown-linux-gnu.tar.gz.sigstore.json \
  --certificate-identity-regexp '^https://github\.com/Barnett-Studios/cascadr/\.github/workflows/release\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

`Verified OK` means this repository's release workflow signed exactly that file on a `v*` tag. The
bundle carries the transparency-log proof, but cosign still fetches Sigstore's trust root. To verify
without a network, run `cosign initialize` once while online, then add
`--trusted-root ~/.sigstore/root/tuf-repo-cdn.sigstore.dev/targets/trusted_root.json`.

`SHA256SUMS` on its own detects a corrupted download, not a replaced one.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
Unless you explicitly state otherwise, any contribution you intentionally submit for
inclusion in the work shall be dual-licensed as above, without any additional terms.

---

Built by [Barnett Studios](https://barnett-studios.com/) — part of the agentic-harness
toolkit: [cxpak](https://github.com/Barnett-Studios/cxpak) ·
[commitward](https://github.com/Barnett-Studios/commitward) · **cascadr** ·
[abproof](https://github.com/Barnett-Studios/abproof) ·
[cordon](https://github.com/Barnett-Studios/cordon) ·
[slicr](https://github.com/Barnett-Studios/slicr).
