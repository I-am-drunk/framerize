//! Turning Framer's stream into the client's, as it arrives.
//!
//! Framer sends Responses-style events (`data: {...}`). Each one is rendered
//! here in the client's dialect the moment it is complete, so the client sees
//! text and tool arguments while the model produces them.

use framer_core::convert::ClientDialect;
use serde_json::{json, Value};
use std::collections::HashMap;

use super::plan::{self, Tool};

pub struct Translator {
    dialect: ClientDialect,
    client_model: String,
    tools: Vec<Tool>,
    /// Text that does not end at an event boundary yet.
    buffer: String,
    started: bool,
    /// The content block that is open, by index.
    open: Option<usize>,
    next_index: usize,
    /// Chat clients number tool calls separately from blocks.
    next_call: usize,
    seen_done: bool,
    id: String,
    call_indexes: HashMap<String, usize>,
}

fn frame(event: Option<&str>, data: Value) -> String {
    match event {
        Some(event) => format!("event: {event}\ndata: {data}"),
        None => format!("data: {data}"),
    }
}

impl Translator {
    pub fn new(dialect: ClientDialect, client_model: &str, tools: Vec<Tool>) -> Self {
        Self {
            dialect,
            client_model: client_model.to_string(),
            tools,
            buffer: String::new(),
            started: false,
            open: None,
            next_index: 0,
            next_call: 0,
            seen_done: false,
            id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            call_indexes: HashMap::new(),
        }
    }

    /// Feed what arrived; the client frames for the events that completed in it.
    pub fn feed(&mut self, text: &str) -> Vec<String> {
        self.buffer.push_str(text);
        let boundary = match self.buffer.rfind("\n\n") {
            Some(at) => at + 2,
            None => return Vec::new(),
        };
        let done = self.buffer[..boundary].to_string();
        self.buffer = self.buffer[boundary..].to_string();
        let mut out = Vec::new();
        for block in done.split("\n\n").filter(|block| !block.trim().is_empty()) {
            if self.dialect == ClientDialect::OpenAiResponses {
                if !block.lines().any(|line| line.starts_with("data:") || line.starts_with(':')) {
                    continue;
                }
                if block.trim() == "data: [DONE]" {
                    self.seen_done = true;
                }
                out.push(block.trim_end_matches('\n').to_string());
                continue;
            }
            let data: String = block
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(&data) else { continue };
            self.event(&event, &mut out);
        }
        out
    }

    fn client_name(&self, wire: &str) -> (String, Option<String>) {
        match self.tools.iter().find(|tool| tool.wire == wire) {
            Some(tool) => (tool.name.clone(), tool.namespace.clone()),
            None => (wire.to_string(), None),
        }
    }

    /// The frames that open the reply, once.
    fn start(&mut self, out: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        match self.dialect {
            ClientDialect::AnthropicMessages => out.push(frame(
                Some("message_start"),
                json!({"type": "message_start", "message": {
                    "id": self.id, "type": "message", "role": "assistant", "model": self.client_model,
                    "content": [], "stop_reason": null, "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0},
                }}),
            )),
            _ => {}
        }
    }

    fn open_block(&mut self, block: Value, chat: Value, out: &mut Vec<String>) -> usize {
        self.close_block(out);
        let index = self.next_index;
        self.next_index += 1;
        self.open = Some(index);
        match self.dialect {
            ClientDialect::AnthropicMessages => out.push(frame(
                Some("content_block_start"),
                json!({"type": "content_block_start", "index": index, "content_block": block}),
            )),
            _ => out.push(self.chunk(chat, Value::Null)),
        }
        index
    }

    fn close_block(&mut self, out: &mut Vec<String>) {
        if let Some(index) = self.open.take() {
            if self.dialect == ClientDialect::AnthropicMessages {
                out.push(frame(Some("content_block_stop"), json!({"type": "content_block_stop", "index": index})));
            }
        }
    }

    fn chunk(&self, delta: Value, finish: Value) -> String {
        frame(
            None,
            json!({"id": self.id, "object": "chat.completion.chunk", "created": 0, "model": self.client_model,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}),
        )
    }

    fn text_delta(&mut self, text: &str, out: &mut Vec<String>) {
        if text.is_empty() {
            return;
        }
        self.start(out);
        if self.open.is_none() {
            let block = json!({"type": "text", "text": ""});
            self.open_block(block, json!({"role": "assistant"}), out);
        }
        let index = self.open.expect("a block was just opened");
        match self.dialect {
            ClientDialect::AnthropicMessages => out.push(frame(
                Some("content_block_delta"),
                json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
            )),
            _ => out.push(self.chunk(json!({"content": text}), Value::Null)),
        }
    }

    fn event(&mut self, event: &Value, out: &mut Vec<String>) {
        let item = &event["item"];
        let message_item = item["type"] == "message";
        let call_item = item["type"] == "function_call";
        match event["type"].as_str().unwrap_or("") {
            "response.output_item.added" if message_item => {
                self.start(out);
                self.open_block(json!({"type": "text", "text": ""}), json!({"role": "assistant"}), out);
            }
            "response.output_item.added" if call_item => {
                self.start(out);
                let wire = item["name"].as_str().unwrap_or("");
                let (name, namespace) = self.client_name(wire);
                let mut block = json!({"type": "tool_use", "id": item["call_id"], "name": name, "input": {}});
                if let Some(namespace) = namespace {
                    block["namespace"] = json!(namespace);
                }
                let call = self.next_call;
                self.next_call += 1;
                self.open_block(
                    block,
                    json!({"tool_calls": [{"index": call, "id": item["call_id"], "type": "function",
                        "function": {"name": name, "arguments": ""}}]}),
                    out,
                );
                // Argument deltas name the item, not the call.
                self.call_indexes.insert(item["id"].as_str().unwrap_or("").to_string(), call);
            }
            "response.output_text.delta" => {
                self.text_delta(event["delta"].as_str().unwrap_or(""), out);
            }
            "response.function_call_arguments.delta" => {
                let partial = event["delta"].as_str().unwrap_or("");
                let call = self.call_indexes.get(event["item_id"].as_str().unwrap_or("")).copied();
                if let Some(index) = self.open {
                    match self.dialect {
                        ClientDialect::AnthropicMessages => out.push(frame(
                            Some("content_block_delta"),
                            json!({"type": "content_block_delta", "index": index,
                                "delta": {"type": "input_json_delta", "partial_json": partial}}),
                        )),
                        _ => out.push(self.chunk(
                            json!({"tool_calls": [{"index": call.unwrap_or(0), "function": {"arguments": partial}}]}),
                            Value::Null,
                        )),
                    }
                }
            }
            "response.output_item.done" if message_item || call_item => self.close_block(out),
            _ => {}
        }
    }

    /// The frames that end the reply, from Framer's completed response.
    pub fn finish(&mut self, response: &Value) -> Vec<String> {
        let mut out = Vec::new();
        self.buffer.clear();
        let answer = plan::assembled(response, &self.tools);
        let finish = match answer.stop_reason.as_str() {
            "tool_use" => "tool_calls",
            "max_tokens" => "length",
            _ => "stop",
        };
        match self.dialect {
            ClientDialect::AnthropicMessages => {
                self.start(&mut out);
                if self.next_index == 0 {
                    // A reply always has at least one block.
                    self.open_block(json!({"type": "text", "text": ""}), Value::Null, &mut out);
                }
                self.close_block(&mut out);
                let usage = json!({"input_tokens": answer.input_tokens, "output_tokens": answer.output_tokens});
                out.push(frame(
                    Some("message_delta"),
                    json!({"type": "message_delta", "delta": {"stop_reason": answer.stop_reason, "stop_sequence": null}, "usage": usage}),
                ));
                out.push(frame(Some("message_stop"), json!({"type": "message_stop"})));
            }
            ClientDialect::OpenAiChat => {
                out.push(self.chunk(json!({}), json!(finish)));
                out.push("data: [DONE]".to_string());
            }
            ClientDialect::OpenAiResponses => {
                if !self.seen_done {
                    out.push("data: [DONE]".to_string());
                }
            }
        }
        out
    }
}
