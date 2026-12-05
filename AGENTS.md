# AGENTS.md: working in Framerize

Read before changing code.

## What Framerize is

Framerize is a local AI server. It gives coding tools (Claude Code, Codex, and
anything else that speaks the Anthropic or OpenAI API) access to supported
models through authorized account sessions. Each request is relayed
through a pool of accounts on an upstream platform and answered by the
model the tool asked for.

- It runs on your own machine and listens on `127.0.0.1:8787`.
- Tools point at it instead of the real API. They see the normal API shapes.
- It is a Rust workspace with one Python sidecar script that drives a browser.
- A request comes in as one *turn*: the tool's whole message history, plus its
  tool definitions. The model runs as a native tool caller. When it calls a
  tool, the turn pauses and resumes when the tool returns its result.

## Glossary

- **account**: one signed-in upstream identity with its own session and device
  state. Accounts are kept isolated: session, proxy, browser storage, device.
- **workspace / team**: the unit credits live on. An account can belong to
  several. Requests are scoped to one workspace's project.
- **pool**: all accounts the server may serve from. The pool rotates, cools
  down and fails over on its own.
- **paid team**: the one workspace every account is joined to, where every
  model is allowed. Set with `FRAMERIZE_PAID_TEAM`.
- **turn**: one request from a tool, from arrival to the final answer.
- **worker**: the model doing the real work inside a turn.
- **route / lane**: a named way of sending a request upstream. Each has its
  own envelope, category and billing behaviour.
- **the fragile layer**: `crates/framer-api`. Everything upstream-specific
  lives there and stays there.

## Layout

| Crate | What it owns |
|---|---|
| `framer-core` | types, conversion between API shapes, rotation, state |
| `framer-api` | every upstream call and its quirks |
| `framer-host` | browser bridges (sidecar and CDP), the Castle token |
| `framer-server` | HTTP routes, the relay, account and pool management |
| `framer-store` | persistence |
| `scripts/camoufox_host.py` | the browser sidecar: in-page requests, device pool |

The relay (the path Claude Code and Codex use) is `framer-server/src/relay/`:
`mod.rs` runs a turn, `plan.rs` normalises a request and builds the upstream
payload, `stream.rs` translates the upstream stream as it arrives.

## Rule number one: log everything

This project runs on its logs. They matter more than anything else here.

- **Log every request**, start to finish: what was sent, which account, the
  status, the usage, the timing, the result, and every decision made on the way.
- **Extensive, not minimal.** When in doubt, log it. A missing log line costs
  hours. An extra one costs nothing.
- **Protect private data.** Never log credentials, session tokens, or full
  private request bodies. Keep the status, timing, and routing evidence needed
  to diagnose a turn.
- **Loud when something is wrong.** One line that is easy to search for, plus the
  evidence around it.
- **Read the log before guessing.** Most questions are already answered there.

## The ways to hurt yourself

1. **Leaking upstream quirks upward.** Token refresh, status meanings, envelope
   fields: all stay inside `framer-api`.
2. **Killing healthy accounts.** Only a 401 from the token endpoint means
   signed out. 403, 429 and 5xx are transient: cool down and fail over, never
   quarantine.
3. **Changing the default on fixture results alone.** Fixtures prove fixtures.
   A behaviour change is done when a real session shows it in the log.
4. **Testing live by accident.** Live requests go where you meant them to go,
   to the account you meant, never to whatever the pool hands out.

## Keep it simple (YAGNI)

- Build what is needed now. Not what might be needed later.
- The simplest thing that works is the design. A cleaner design with no
  behaviour to show for it is not a change.
- Cutting out anything a change makes unnecessary is always fine. Dead code and
  old workarounds go in the same commit that replaces them.
- Prefer a constant over a setting, a function over a trait, a module over a
  crate, and no dependency over a new one.
- No feature flags, hooks or "just in case" parameters for cases nobody has.
- Fix the cause. A sleep, a retry loop or a bigger timeout hides a bug and
  makes it slower. Every timeout says what it is waiting for.
- Think it all the way through before writing: the happy path, the failure,
  the restart, and what the log will show.

## Code quality

- Small functions that do one thing. Return early. Flat over nested.
- Names say what something is. Comments say why, and what was measured. Long
  history belongs in `docs/`, not in the code.
- Errors carry the real message from upstream, so a log line can be acted on.
- Fail loud in the log and clear to the client. Never fail silently.
- Guard the expensive or dangerous path first, before any work starts.
- No `unwrap` or `expect` on a request path.
- No copied blocks when a function would do. No commented-out code, debugging
  prints or leftover experiments.
- No rewrites of working subsystems for taste alone.
- Match the style of the file you are in.

## Testing behaviour

- Pure logic gets a unit test next to the code. Test the behaviour, not the
  implementation: input in, result out, including the failure cases.
- Run the tests for the crate you touched before saying a change is done:
  `cargo test --release -p <crate> --lib`.
- A live claim needs a log line. Label anything inferred as inferred.
- When done, say exactly what was built, which tests ran, and what was not
  verified. "Should work" is not a result.

## Git

- Use explicit paths when staging. Leave other people's dirty work alone.
- Keep binaries, browser profiles and runtime captures out of Git.
- Never force push. If a push fails, keep the local commit and resolve it
  without discarding remote work.
- A commit message says what changed and why, in plain words.

## Reference

`reference/analysis/` is the ground truth record of how the upstream behaves:
auth flow, endpoints, credits, measured limits and dates. Update it when the
upstream drifts. `docs/` holds the architecture and status notes.

## Do not write

- No em dashes, anywhere. Not in code, comments, docs, commits or messages.
  Use a period, a comma or a colon.

## Writing

Plain, short sentences. Clean English, no jargon. Lead with the result, then
the evidence, then what is open. The reader has not followed the work.
