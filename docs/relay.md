# The canvas relay (the serving route)

Every client dialect is served by one route: `crates/framer-server/src/relay/`.

| Client | Mount | Endpoints |
|---|---|---|
| Claude Code and other Anthropic clients | `/anthropic` | `POST /v1/messages` (streaming and JSON), `POST /v1/messages/count_tokens` |
| Codex and other OpenAI Responses clients | `/openai` | `POST /v1/responses` |
| OpenAI chat clients | `/openai` | `POST /v1/chat/completions` |
| Google Antigravity | `/antigravity` | the same `/v1/chat/completions`, `/v1/responses`, plus `GET /v1/models` |

The previous engines are still mounted under `/legacy/anthropic`, `/legacy/openai` and `/paid`.
`FRAMERIZE_RELAY=0` restores the previous mounting (`/anthropic` and `/openai` on the old engines,
no `/antigravity`).

## How a request is served

1. `relay/plan.rs` flattens the client's system prompt and conversation into one transcript,
   unchanged, and picks the model that must answer from the client's `model` field.
2. One request goes to Framer's `/ai/v3/responses/` under the canvas envelope
   (`featureCategory: canvas`, `featureName: rename-layers`). Its top-level model is
   `google/gemini-3-flash-preview`, which Framer allowlists for canvas features.
3. That model is only a dispatcher: its system prompt and a forced tool call make it consult an
   `openrouter:advisor` tool exactly once. The advisor's model is the model the client asked for,
   and it receives the whole conversation (`forward_transcript`).
4. `relay/extract.rs` takes the answer from the advisor item's `advice` field. It is served only if
   the item completed and names the requested model. Anything else is an error with the real
   upstream text, never a substitute model and never the dispatcher's own words.
5. The answer is rendered in the client's dialect with `framer_core::convert::render_json` /
   `render_sse`.

Streaming: the response opens immediately and sends a keep-alive every 8 seconds while the advisor
works, then the full rendered stream. The worker's text is not delivered token by token yet.

## Billing

The canvas lane is not metered by Framer. Measured 2026-11-30 on a paid Pro workspace: relay
requests with Opus 5.5, Opus 4.7, Fable 5.2, Gemini 4 Neon, Kimi K3 and GPT-6.2 Astra all returned
debit 0 (12 of 12 smoke runs), while the identical advisor request on a normal lane was billed
1.28 and 1.30 credits. If a canvas reply ever carries Framer's usage header, the relay emits
`relay.lane_billed` and logs a warning, because that would mean the lane started metering.

## Model names

The client's `model` is lowercased. `-ultrafast` and the `:nitro`, `:floor`, `:exacto` suffixes are
dropped (they change speed or price, not the model, and the tool cannot carry them). Bare names
are prefixed by family (`claude-opus-4-7` becomes `anthropic/claude-opus-4.7`).

Known limits on this workspace (OpenRouter-side, not the relay's): `openai/gpt-6-astra` is
intermittent ("0 endpoints ... blocked by guardrail"; `openai/gpt-6.2-astra` is the steadier Astra
id), the Astra `-pro` ids and `openai/gpt-6-sol` are blocked, and any capital letters in an OpenAI
id trip the guardrail.

## What it does not do

- Client function tools are not executed. Tool definitions and tool results in the history are
  passed to the advisor as context and the advisor answers in text. A real tool loop for coding
  agents is not built.
- Output budget: the advisor gets the client's `max_tokens` / `max_output_tokens`, clamped to
  256..16000 (default 4096). A budget that is too small for a reasoning model comes back as the
  error "advisor returned no text".

## Tests and smoke

- `cargo test -p framer-server` covers request planning for all three dialects, model
  normalisation, extraction from captured reply shapes (completed, failed, substituted model,
  acknowledgement word, upstream error, garbage) and the error renderer.
- `relay_smoke.py` (in the operator workspace, not the repo) sends real client-shaped requests to
  the running gateway and measures the workspace balance around each one.

## Code map

- `relay/plan.rs`: pure. Client body in, upstream payload out.
- `relay/extract.rs`: pure. Upstream reply in, the advisor's answer or a precise error out.
- `relay/mod.rs`: router, the one canvas-lane call, streaming response, error rendering.
