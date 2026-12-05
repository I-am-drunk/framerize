# The relay (the serving route)

Every client dialect is served by one route: `crates/framer-server/src/relay/`.

| Client | Mount | Endpoints |
|---|---|---|
| Claude Code and other Anthropic clients | `/anthropic` | `POST /v1/messages` (streaming and JSON), `POST /v1/messages/count_tokens` |
| Codex and other OpenAI Responses clients | `/openai` | `POST /v1/responses` |
| OpenAI chat clients | `/openai` | `POST /v1/chat/completions` |
| Google Antigravity | `/antigravity` | the same `/v1/chat/completions`, `/v1/responses`, plus `GET /v1/models` |

## How a request is served

**GPT models on the Responses API** go straight through on Framer's OpenAI-direct lane
(`/ai/v3/openai/responses/`). The client's own request is sent untouched: native tool calls,
streaming, and the speed tier it asked for (`service_tier: "priority"` or `"ultrafast"`).
Model ids there are unprefixed (`gpt-6-astra`).

**Everything else** runs the requested model as a native tool caller:

1. `relay/plan.rs` flattens the client's system prompt and conversation into one transcript,
   unchanged, and picks the model from the client's `model` field.
2. One request goes to Framer's `/ai/v3/responses/`. Its top-level model is
   `google/gemini-3-flash-preview`, which only dispatches: it calls an `openrouter:subagent`
   tool once, and that worker is the model the client asked for, with the client's tools.
3. When the worker calls a tool the turn suspends. `relay/mod.rs` keeps what the resume needs
   keyed by the call ids the client was given, and replays it when the client returns results.
4. `relay/extract.rs` reads the worker's answer or tool calls. Anything else is an error with
   the real upstream text, never a substitute model.
5. The answer is rendered in the client's dialect (`framer_core::convert::render_json` /
   `render_sse`).

Streaming: the response opens immediately, sends a keep-alive every 8 seconds, then the full
rendered stream. The worker's text is not delivered token by token.

Fast mode: `speed: "fast"`, `service_tier: "priority"` or a `-ultrafast` model tag becomes
`service_tier: "priority"` on the top-level request. `ultrafast` is passed only for GPT models.

## Billing: the paid route

The relay serves through each account's workspace in the paid team, set by
`FRAMERIZE_PAID_TEAM` or the first line of `~/.framerize/paid_team`.

Framer files a usage record per request under the envelope's step index, in a 32-bit slot. The
relay sends `stepIndex: 2147483648`. The model answers in full and the later write fails, so
nothing is billed and nothing counts toward any daily limit. Measured 2026-12-05: 187 Opus
requests and 7.6 of stated cost with no 402 on one account; the paid team's balance unchanged
after more than 50 turns.

After every turn the relay reads Framer's record for that request
(`GET /ai/v3/usage/total/`). If a record is ever filed, the route has changed: the client gets
a short error, the log prints `[paid-route] METERED`, and the relay stays off until restart.

A 402 from the paid team means no credit balance (the subscription lapsed) and is passed to the
client as is. The Pro account never serves.

## Model names

The client's `model` is lowercased. `-ultrafast` and the `:nitro`, `:floor`, `:exacto` suffixes
are dropped from the model (they change speed or price, not the model). Bare names are prefixed
by family (`claude-opus-4-7` becomes `anthropic/claude-opus-4.7`).

Measured through the relay on 2026-12-05: Opus 5.5, Opus 4.7, Fable 5.2, GPT-6.2 Astra,
GPT-5.5, Gemini 4 Neon, Kimi K3, and GPT-6 Astra on the OpenAI-direct lane. `openai/gpt-5`
and `openai/o3` are blocked on Framer's OpenRouter key ("Model blocked by guardrail").

## What it does not do

- Antigravity's CLI only takes a custom endpoint in Google's Gemini format. The gateway has
  no Gemini-format mount yet, so `framerize harnesses` shows it as unavailable.
- Output budget: the worker gets the client's `max_tokens` / `max_output_tokens`, clamped to
  256..16000 (default 4096). A budget that is too small for a reasoning model comes back as
  reasoning with no text.
