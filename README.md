<div align="center">

# FRAMERIZE

### One local gateway. Your coding tools. The models you already use.

Framerize connects Claude Code, Codex, and other API-compatible clients to a managed pool of signed-in Framer sessions. It provides familiar Anthropic and OpenAI request shapes through one fast local endpoint.

[![Rust](https://img.shields.io/badge/built_with-Rust-000000?style=for-the-badge&logo=rust)](https://www.rust-lang.org/)
[![Linux](https://img.shields.io/badge/platform-Linux-FCC624?style=for-the-badge&logo=linux&logoColor=000000)](#requirements)
[![Anthropic API](https://img.shields.io/badge/API-Anthropic-D4A27F?style=for-the-badge)](#connect-a-client)
[![OpenAI API](https://img.shields.io/badge/API-OpenAI-10A37F?style=for-the-badge&logo=openai&logoColor=white)](#connect-a-client)

**Local-first · Multi-account · Tool-aware · Observable by design**

</div>

---

## What Framerize does

Coding agents expect a dependable model API. Framerize supplies that API from your own machine or a private server. It accepts a normal client request, selects a healthy account, relays the turn through an isolated browser session, and returns the model response in the shape the client expects.

Framerize is designed for long coding turns, native tool calls, account rotation, and operational visibility. It keeps upstream-specific behavior behind a stable gateway so clients do not need to understand browser sessions, workspace selection, credit state, or provider quirks.

## Highlights

- **Anthropic and OpenAI compatibility.** Point existing tools at one gateway instead of rewriting them.
- **Native tool-call turns.** Tool definitions, tool results, and continued turns remain part of the same model workflow.
- **Multi-account pooling.** Healthy accounts rotate automatically, while cooldowns and transient failures stay isolated.
- **Per-account browser isolation.** Each account keeps separate session, storage, device, and proxy state.
- **Long-running relay support.** The gateway is built for coding sessions where one turn can contain substantial history.
- **Detailed operational logs.** Requests, routing decisions, timing, usage, failures, and results are recorded for diagnosis.
- **Private network deployment.** Run Framerize on a dedicated Linux host and reach it over Tailscale.
- **Single optimized binary.** The Rust release build provides the HTTP gateway, account pool, and relay orchestration.

## How it fits together

```text
Claude Code / Codex / API client
                │
                │ Anthropic or OpenAI request
                ▼
       ┌───────────────────┐
       │     Framerize     │
       │  127.0.0.1:8787   │
       └─────────┬─────────┘
                 │
       account selection, routing,
       tool turns, cooldowns, logging
                 │
                 ▼
       ┌───────────────────┐
       │ Browser sidecar   │
       │ isolated sessions │
       └─────────┬─────────┘
                 │
                 ▼
          Upstream models
```

The gateway can run beside the client or on a private server. A Tailscale deployment keeps the browser pool and account state on one always-on machine while laptops use it as a normal API endpoint.

## Requirements

- Linux or WSL2
- A recent Rust toolchain
- Python 3 for the browser sidecar
- Camoufox and its runtime dependencies
- One or more Framer accounts that you own and are authorized to use
- Tailscale, if the gateway will run on another machine

## Quick start

Clone the repository and install the Camoufox runtime:

```bash
git clone https://github.com/I-am-drunk/framerize.git
cd framerize
./scripts/linux/install-camoufox.sh
```

Build the optimized release binary:

```bash
cargo build --release -p framerize
```

Start the gateway:

```bash
./target/release/framerize daemon \
  --listen 127.0.0.1:8787 \
  --engine camoufox \
  --profiles "$HOME/.framerize/profiles" \
  --db "$HOME/.framerize/framerize.db"
```

Then add an account:

```bash
./target/release/framerize login
```

Runtime data is stored under `~/.framerize` by default. Keep that directory private. It contains account and browser state.

## Connect a client

Framerize listens on port `8787` by default. Configure your client to use the gateway instead of the public provider endpoint.

### Claude Code

```bash
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
export ANTHROPIC_API_KEY=framerize
claude
```

### OpenAI-compatible clients

```bash
export OPENAI_BASE_URL=http://127.0.0.1:8787/v1
export OPENAI_API_KEY=framerize
```

Client-specific model names and optional routing behavior can be configured without changing the calling tool. Keep secrets and machine-specific settings outside the repository.

## Run on a private server

An always-on Linux host is the recommended setup for regular use. It prevents laptop sleep, reboot, and browser lifecycle events from interrupting active sessions.

1. Install Framerize and its browser runtime on the server.
2. Copy or recreate the authorized account profiles on that server.
3. Bind the gateway to the server's Tailscale address or a protected private interface.
4. Run it as a `systemd` service with restart and memory policies.
5. Set each client base URL to the server's stable Tailscale name or address.

Do not expose port `8787` directly to the public internet. Tailscale, firewall rules, and host-level access controls should define who can reach the gateway.

## Service management

For a persistent installation, use the Linux setup scripts in [`scripts/linux`](scripts/linux) or create a `systemd` unit that runs the release binary. A production unit should include:

- `Restart=always`
- `RestartSec=5`
- `After=network-online.target tailscaled.service`
- `Wants=network-online.target`
- an explicit working directory and runtime user
- a memory ceiling sized for the number of browser sessions
- log retention appropriate for full request diagnostics

Enable the unit so it starts after every reboot:

```bash
sudo systemctl enable --now framerize.service
systemctl is-enabled framerize.service
systemctl is-active framerize.service
```

## Configuration

The most important command-line settings are:

| Setting | Purpose | Typical value |
| --- | --- | --- |
| `--listen` | Address and port for the gateway | `127.0.0.1:8787` |
| `--engine` | Browser engine used by the sidecar | `camoufox` |
| `--profiles` | Isolated account profile directory | `~/.framerize/profiles` |
| `--db` | Persistent Framerize database | `~/.framerize/framerize.db` |

Environment variables control advanced routing, account selection, model registry behavior, and relay policies. Keep deployment-specific values in a protected service environment file rather than committing them.

## Operations

Framerize is intentionally verbose. Its logs are the primary source of truth for request behavior.

When diagnosing a turn, follow it from request arrival through account selection, upstream status, tool calls, usage, timing, and the final client response. Treat 401 responses from the token endpoint as signed-out accounts. Treat 403, 429, and 5xx responses as transient conditions that should cool down and fail over.

Useful checks:

```bash
systemctl status framerize.service
journalctl -u framerize.service -f
ss -ltnp | grep 8787
```

## Development

The workspace is organized by responsibility:

| Crate | Responsibility |
| --- | --- |
| `framer-core` | Shared types, conversion, rotation, and state |
| `framer-api` | Upstream requests and provider-specific behavior |
| `framer-host` | Browser bridges, sidecar lifecycle, and Castle tokens |
| `framer-server` | HTTP routes, relay execution, accounts, and pool management |
| `framer-store` | Persistent storage |
| `framerize` | Command-line entry point and daemon |

Build the full workspace:

```bash
cargo build --release
```

Run the library tests for a changed crate:

```bash
cargo test --release -p <crate> --lib
```

Contributor expectations, testing rules, and logging conventions are documented in [`AGENTS.md`](AGENTS.md). Relay architecture and behavior are documented in [`docs/relay.md`](docs/relay.md).

## Security and responsible use

Framerize handles live browser sessions and account credentials. Use accounts you own, restrict access to trusted devices, protect the runtime directory, and review logs before sharing them. Logs may contain complete request bodies, model output, identifiers, and account metadata.

Framer endpoints are private and undocumented. Automating them may violate Framer's Terms of Service. Upstream behavior can change without notice. Use Framerize at your own risk and only where you have authorization.

## Project status

Framerize is an experimental private gateway under active development. It is not an official Framer product and is not affiliated with Framer. Interfaces, upstream compatibility, and operational requirements may change as the provider evolves.

---

<div align="center">

Built for private, observable, always-on model access.

</div>
