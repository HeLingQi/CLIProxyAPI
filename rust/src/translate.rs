//! Chat Completions ⇄ Responses translation, checked against the Go translators (tests/translate).

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(t) => t.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .concat(),
        _ => String::new(),
    }
}

// ---------- custom tools (Go internal/client/codex/apply-patch) ----------

const PATCH_PARAMETERS: &str = r#"{"type":"object","properties":{"input":{"type":"string","description":"The complete apply_patch patch text."}},"required":["input"],"additionalProperties":false}"#;
const PATCH_INSTRUCTIONS: &str = "Call this function with a JSON object whose input field contains the complete patch text.
Use the Codex apply_patch format, not a conventional git unified diff.
Start with *** Begin Patch and end with *** End Patch.
Use *** Add File: path, *** Delete File: path, or *** Update File: path.
Every added-file content line starts with +.
For updates, use @@; context lines start with one space, removed lines with -, and added lines with +.
Use *** Move to: path for a rename and *** End of File when required by the patch grammar.
Example input:
*** Begin Patch
*** Update File: src/main.go
@@
-old
+new
*** End Patch";

fn custom_tool_to_chat(t: &Value) -> Value {
    let name = s(&t["name"]).trim();
    if name == "apply_patch" {
        let original = s(&t["description"]).replace(
            "This is a FREEFORM tool, so do not wrap the patch in JSON.",
            "",
        );
        let mut description = String::new();
        if !original.trim().is_empty() {
            description += &original;
            description += "\n\n";
        }
        description += PATCH_INSTRUCTIONS;
        let grammar = s(&t["format"]["definition"]);
        if !grammar.is_empty() {
            if grammar.contains("*** Environment ID:") {
                description += "\n\nUse *** Environment ID: as specified by the patch grammar.";
            }
            description += "\n\nOriginal patch grammar:\n";
            description += grammar;
        }
        let parameters: Value = serde_json::from_str(PATCH_PARAMETERS).unwrap();
        return json!({"type": "function", "function": {"name": name, "description": description, "parameters": parameters}});
    }
    json!({"type": "function", "function": {"name": name, "description": s(&t["description"]),
        "parameters": {"type": "object", "properties": {"input": {"type": "string"}}, "required": ["input"]}}})
}

/// Names of freeform tools in a Responses request; their calls come back as custom_tool_call items.
fn custom_tool_names(request: &Value) -> HashSet<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "custom")
        .map(|t| s(&t["name"]).trim().to_owned())
        .collect()
}

/// Function arguments `{"input": "..."}` back to the freeform input; anything else is passed through.
fn unwrap_input(args: &str) -> String {
    match serde_json::from_str::<Value>(args) {
        Ok(Value::Object(m)) if m.len() == 1 && m.get("input").is_some_and(Value::is_string) => {
            s(&m["input"]).to_owned()
        }
        _ => args.to_owned(),
    }
}

// ---------- requests ----------

fn responses_part_to_chat(p: &Value) -> Option<Value> {
    Some(match s(&p["type"]) {
        "input_text" | "output_text" | "text" => json!({"type": "text", "text": p["text"]}),
        "input_image" => {
            let mut image = json!({"url": p["image_url"]});
            if p["detail"].is_string() {
                image["detail"] = p["detail"].clone();
            }
            json!({"type": "image_url", "image_url": image})
        }
        "input_file" => {
            let mut file = Map::new();
            for k in ["file_data", "file_id", "filename"] {
                if p[k].is_string() {
                    file.insert(k.into(), p[k].clone());
                }
            }
            json!({"type": "file", "file": file})
        }
        "input_audio" => json!({"type": "input_audio", "input_audio": p["input_audio"]}),
        _ => return None,
    })
}

/// Responses request → Chat Completions request (Go ConvertOpenAIResponsesRequestToOpenAIChatCompletions).
pub fn responses_to_chat_request(body: &Value, model: &str, stream: bool) -> Value {
    let mut messages: Vec<Value> = vec![];
    if let Some(i) = body["instructions"].as_str().filter(|i| !i.is_empty()) {
        messages.push(json!({"role": "system", "content": i}));
    }
    let mut reasoning: Option<String> = None;
    match &body["input"] {
        Value::String(t) => messages.push(json!({"role": "user", "content": t})),
        Value::Array(items) => {
            // Messages between a call and its output move after the output, but only when the output exists.
            let answered: HashSet<&str> = items
                .iter()
                .filter(|i| {
                    matches!(
                        s(&i["type"]),
                        "function_call_output" | "custom_tool_call_output"
                    )
                })
                .map(|i| s(&i["call_id"]))
                .collect();
            let mut pending: HashSet<String> = HashSet::new();
            let mut deferred: Vec<Value> = vec![];
            for item in items {
                match s(&item["type"]) {
                    kind @ ("function_call" | "custom_tool_call") => {
                        let arguments = if kind == "custom_tool_call" {
                            json!({"input": s(&item["input"])}).to_string()
                        } else {
                            Some(s(&item["arguments"]))
                                .filter(|a| !a.is_empty())
                                .unwrap_or("{}")
                                .to_owned()
                        };
                        if answered.contains(s(&item["call_id"])) {
                            pending.insert(s(&item["call_id"]).to_owned());
                        }
                        let call = json!({"id": item["call_id"], "type": "function", "function": {"name": item["name"], "arguments": arguments}});
                        // Consecutive calls share one assistant turn.
                        match messages.last_mut() {
                            Some(last)
                                if last["role"] == "assistant" && last["tool_calls"].is_array() =>
                            {
                                last["tool_calls"].as_array_mut().unwrap().push(call);
                            }
                            _ => {
                                let mut m = json!({"role": "assistant", "tool_calls": [call]});
                                if let Some(r) = reasoning.take() {
                                    m["reasoning_content"] = json!(r);
                                }
                                messages.push(m);
                            }
                        }
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        // Go keeps structured outputs as their JSON text.
                        let output = match &item["output"] {
                            Value::String(t) => t.clone(),
                            other => other.to_string(),
                        };
                        messages.push(json!({"role": "tool", "tool_call_id": item["call_id"], "content": output}));
                        pending.remove(s(&item["call_id"]));
                        if pending.is_empty() {
                            messages.append(&mut deferred);
                        }
                    }
                    "reasoning" => {
                        let summary: Vec<_> = item["summary"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|p| p["text"].as_str())
                            .collect();
                        if !summary.is_empty() {
                            reasoning = Some(summary.join("\n\n"));
                        }
                    }
                    "message" | "" => {
                        let role = s(&item["role"]);
                        if role == "user" {
                            reasoning = None;
                        }
                        let content = match &item["content"] {
                            Value::Array(parts) => Value::Array(
                                parts.iter().filter_map(responses_part_to_chat).collect(),
                            ),
                            other => other.clone(),
                        };
                        let mut m = json!({"role": role, "content": content});
                        if role == "assistant"
                            && let Some(r) = reasoning.take()
                        {
                            m["reasoning_content"] = json!(r);
                        }
                        if pending.is_empty() {
                            messages.push(m)
                        } else {
                            deferred.push(m)
                        }
                    }
                    _ => {}
                }
            }
            messages.append(&mut deferred);
        }
        _ => {}
    }
    let mut out = json!({"model": model, "messages": messages, "stream": stream});
    if let Some(n) = body["max_output_tokens"].as_i64() {
        out["max_tokens"] = json!(n);
    }
    if let Some(e) = body["reasoning"]["effort"].as_str() {
        out["reasoning_effort"] = json!(e);
    }
    match s(&body["text"]["format"]["type"]) {
        "json_schema" => {
            let f = &body["text"]["format"];
            let mut schema = json!({"name": f["name"], "schema": f["schema"]});
            if f["strict"].is_boolean() {
                schema["strict"] = f["strict"].clone();
            }
            out["response_format"] = json!({"type": "json_schema", "json_schema": schema});
        }
        "json_object" => out["response_format"] = json!({"type": "json_object"}),
        _ => {}
    }
    let tools: Vec<Value> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| match s(&t["type"]) {
            "custom" => Some(custom_tool_to_chat(t)),
            "function" => {
                let mut f = json!({"name": t["name"]});
                for k in ["description", "parameters", "strict"] {
                    if !t[k].is_null() {
                        f[k] = t[k].clone();
                    }
                }
                Some(json!({"type": "function", "function": f}))
            }
            _ => None,
        })
        .collect();
    // Tool settings only travel with tools.
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
        if body["parallel_tool_calls"].is_boolean() {
            out["parallel_tool_calls"] = body["parallel_tool_calls"].clone();
        }
        match &body["tool_choice"] {
            Value::Object(c) if c.get("type").and_then(Value::as_str) == Some("function") => {
                out["tool_choice"] = json!({"type": "function", "function": {"name": c.get("name").cloned().unwrap_or(Value::Null)}});
            }
            Value::Null => {}
            other => out["tool_choice"] = other.clone(),
        }
    }
    out
}

fn chat_part_to_responses(p: &Value, role: &str) -> Option<Value> {
    Some(match s(&p["type"]) {
        "text" => {
            json!({"type": if role == "assistant" { "output_text" } else { "input_text" }, "text": p["text"]})
        }
        "image_url" => {
            let mut part = json!({"type": "input_image", "image_url": p["image_url"]["url"]});
            if p["image_url"]["detail"].is_string() {
                part["detail"] = p["image_url"]["detail"].clone();
            }
            part
        }
        "file" => {
            let mut part = json!({"type": "input_file"});
            for k in ["file_data", "file_id", "filename"] {
                if p["file"][k].is_string() {
                    part[k] = p["file"][k].clone();
                }
            }
            part
        }
        "input_audio" => json!({"type": "input_audio", "input_audio": p["input_audio"]}),
        _ => return None,
    })
}

fn sanitize_tool_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn shorten_name(name: &str) -> String {
    let sanitized = sanitize_tool_name(name);
    if sanitized.len() <= 64 {
        return sanitized;
    }
    if sanitized.starts_with("mcp__")
        && let Some(idx) = sanitized.rfind("__").filter(|i| *i > 0)
    {
        let candidate = format!("mcp__{}", &sanitized[idx + 2..]);
        return candidate[..candidate.len().min(64)].to_owned();
    }
    sanitized[..64].to_owned()
}

/// Codex tool names: sanitized, at most 64 bytes, unique (Go buildShortNameMap). Original → short.
pub fn codex_tool_names(body: &Value) -> HashMap<String, String> {
    let mut names: Vec<String> = vec![];
    let mut add = |n: &str| {
        if !n.is_empty() && !names.iter().any(|x| x == n) {
            names.push(n.to_owned());
        }
    };
    for t in body["tools"].as_array().into_iter().flatten() {
        match s(&t["type"]) {
            "function" => add(s(&t["function"]["name"])),
            "custom" => add(s(if t["custom"].is_object() {
                &t["custom"]["name"]
            } else {
                &t["name"]
            })),
            _ => {}
        }
    }
    let tc = &body["tool_choice"];
    match s(&tc["type"]) {
        "function" => add(Some(s(&tc["function"]["name"]))
            .filter(|n| !n.is_empty())
            .unwrap_or(s(&tc["name"]))),
        "custom" => add(s(if tc["custom"].is_object() {
            &tc["custom"]["name"]
        } else {
            &tc["name"]
        })),
        _ => {}
    }
    for m in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "assistant")
    {
        for c in m["tool_calls"].as_array().into_iter().flatten() {
            add(Some(s(&c["function"]["name"]))
                .filter(|n| !n.is_empty())
                .unwrap_or(s(&c["custom"]["name"])));
        }
    }
    let mut used: HashSet<String> = HashSet::new();
    let mut map = HashMap::new();
    for n in names {
        let base = shorten_name(&n);
        let mut unique = base.clone();
        let mut i = 1;
        while used.contains(&unique) {
            let suffix = format!("_{i}");
            unique = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
            i += 1;
        }
        used.insert(unique.clone());
        map.insert(n, unique);
    }
    map
}

/// Codex rejects call_id values longer than 64 characters (Go shortenCodexCallIDIfNeeded).
fn codex_call_id(id: &str) -> String {
    if id.len() <= 64 {
        return id.to_owned();
    }
    let suffix = format!("_{}", &format!("{:x}", Sha256::digest(id))[..16]);
    format!("{}{suffix}", &id[..64 - suffix.len()])
}

/// Chat Completions request → Codex Responses request (Go ConvertOpenAIRequestToCodex).
pub fn chat_to_codex_request(body: &Value, model: &str, stream: bool) -> Value {
    let names = codex_tool_names(body);
    let short = |n: &str| names.get(n).cloned().unwrap_or_else(|| n.to_owned());
    let mut input = vec![];
    for m in body["messages"].as_array().into_iter().flatten() {
        let role = match s(&m["role"]) {
            "system" | "developer" => "developer",
            r => r,
        };
        match role {
            "tool" => {
                let output = match &m["content"] {
                    Value::Array(parts) => Value::Array(
                        parts
                            .iter()
                            .filter_map(|p| chat_part_to_responses(p, "user"))
                            .collect(),
                    ),
                    Value::String(t) => json!(t),
                    _ => json!(""),
                };
                input.push(json!({"type": "function_call_output", "call_id": codex_call_id(s(&m["tool_call_id"])), "output": output}));
            }
            _ => {
                let content: Vec<Value> = match &m["content"] {
                    Value::String(t) if !t.is_empty() => {
                        vec![
                            json!({"type": if role == "assistant" { "output_text" } else { "input_text" }, "text": t}),
                        ]
                    }
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| chat_part_to_responses(p, role))
                        .collect(),
                    _ => vec![],
                };
                if !content.is_empty() {
                    input.push(json!({"type": "message", "role": role, "content": content}));
                }
                for call in m["tool_calls"].as_array().into_iter().flatten() {
                    input.push(json!({"type": "function_call", "call_id": codex_call_id(s(&call["id"])), "name": short(s(&call["function"]["name"])), "arguments": call["function"]["arguments"]}));
                }
            }
        }
    }
    let mut out = json!({
        "instructions": "",
        "stream": stream,
        "reasoning": {"effort": body["reasoning_effort"].as_str().filter(|e| !e.is_empty()).unwrap_or("medium")},
        "parallel_tool_calls": body["parallel_tool_calls"].as_bool().unwrap_or(true),
        "include": ["reasoning.encrypted_content"],
        "model": model,
        "input": input,
        "store": false,
    });
    if let Some(n) = body["max_tokens"]
        .as_i64()
        .or_else(|| body["max_completion_tokens"].as_i64())
    {
        out["max_output_tokens"] = json!(n);
    }
    match s(&body["response_format"]["type"]) {
        "json_schema" => {
            let f = &body["response_format"]["json_schema"];
            let mut format =
                json!({"type": "json_schema", "name": f["name"], "schema": f["schema"]});
            if f["strict"].is_boolean() {
                format["strict"] = f["strict"].clone();
            }
            out["text"] = json!({"format": format});
        }
        "json_object" => out["text"] = json!({"format": {"type": "json_object"}}),
        _ => {}
    }
    let tools: Vec<Value> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t["type"] == "function")
        .map(|t| {
            let f = &t["function"];
            let mut tool = json!({"type": "function", "name": short(s(&f["name"])), "strict": f["strict"].as_bool().unwrap_or(false)});
            for k in ["description", "parameters"] {
                if !f[k].is_null() {
                    tool[k] = f[k].clone();
                }
            }
            tool
        })
        .collect();
    if !tools.is_empty() {
        out["tools"] = Value::Array(tools);
    }
    match &body["tool_choice"] {
        Value::Object(c) if c.get("type").and_then(Value::as_str) == Some("function") => {
            out["tool_choice"] =
                json!({"type": "function", "name": short(s(&c["function"]["name"]))});
        }
        Value::Null => {}
        other => out["tool_choice"] = other.clone(),
    }
    out
}

// ---------- usage ----------

fn chat_usage_to_responses(u: &Value) -> Value {
    json!({
        "input_tokens": u["prompt_tokens"].as_i64().unwrap_or(0),
        "input_tokens_details": {"cached_tokens": u["prompt_tokens_details"]["cached_tokens"].as_i64().unwrap_or(0)},
        "output_tokens": u["completion_tokens"].as_i64().unwrap_or(0),
        "output_tokens_details": {"reasoning_tokens": u["completion_tokens_details"]["reasoning_tokens"].as_i64().unwrap_or(0)},
        "total_tokens": u["total_tokens"].as_i64().unwrap_or(0),
    })
}

fn responses_usage_to_chat(u: &Value) -> Value {
    json!({
        "completion_tokens": u["output_tokens"].as_i64().unwrap_or(0),
        "total_tokens": u["total_tokens"].as_i64().unwrap_or(0),
        "prompt_tokens": u["input_tokens"].as_i64().unwrap_or(0),
        "prompt_tokens_details": {"cached_tokens": u["input_tokens_details"]["cached_tokens"].as_i64().unwrap_or(0)},
        "completion_tokens_details": {"reasoning_tokens": u["output_tokens_details"]["reasoning_tokens"].as_i64().unwrap_or(0)},
    })
}

// ---------- Chat → Responses responses ----------

const ECHO: [&str; 19] = [
    "instructions",
    "max_output_tokens",
    "max_tool_calls",
    "model",
    "parallel_tool_calls",
    "previous_response_id",
    "prompt_cache_key",
    "reasoning",
    "safety_identifier",
    "service_tier",
    "store",
    "temperature",
    "text",
    "tool_choice",
    "tools",
    "top_logprobs",
    "top_p",
    "truncation",
    "user",
];

/// Request fields Go echoes into the final response object.
fn echo(request: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for k in ECHO.into_iter().chain(["metadata"]) {
        if let Some(v) = request.get(k).filter(|v| !v.is_null()) {
            out.insert(k.into(), v.clone());
        }
    }
    out
}

fn incomplete_reason(finish: &str) -> Option<&'static str> {
    match finish {
        "length" => Some("max_output_tokens"),
        "content_filter" => Some("content_filter"),
        _ => None,
    }
}

fn message_item(id: &str, status: &str, text: &str) -> Value {
    json!({"id": id, "type": "message", "status": status, "content": [{"type": "output_text", "annotations": [], "logprobs": [], "text": text}], "role": "assistant"})
}

fn call_item(call_id: &str, status: &str, args: &str, name: &str) -> Value {
    json!({"id": format!("fc_{call_id}"), "type": "function_call", "status": status, "arguments": args, "call_id": call_id, "name": name})
}

fn custom_item(call_id: &str, status: &str, input: &str, name: &str) -> Value {
    json!({"id": format!("ctc_{call_id}"), "type": "custom_tool_call", "status": status, "input": input, "call_id": call_id, "name": name})
}

/// Chat completion → Responses object (Go ...ToOpenAIResponsesNonStream).
/// `request` is the translated chat request, `original` the client's Responses request.
pub fn chat_to_responses_nonstream(body: &Value, request: &Value, original: &Value) -> Value {
    let custom = custom_tool_names(original);
    let id = s(&body["id"]);
    let choice = &body["choices"][0];
    let msg = &choice["message"];
    let finish = s(&choice["finish_reason"]);
    let mut output = vec![];
    if let Some(r) = msg["reasoning_content"].as_str().filter(|r| !r.is_empty()) {
        output.push(json!({"id": format!("rs_{id}"), "type": "reasoning", "encrypted_content": "", "summary": [{"type": "summary_text", "text": r}]}));
    }
    let incomplete = incomplete_reason(finish);
    let content = text_of(&msg["content"]);
    if !content.is_empty() {
        let index = choice["index"].as_i64().unwrap_or(0);
        output.push(message_item(
            &format!("msg_{id}_{index}"),
            if incomplete.is_some() {
                "incomplete"
            } else {
                "completed"
            },
            &content,
        ));
    }
    for call in msg["tool_calls"].as_array().into_iter().flatten() {
        let (id, name, args) = (
            s(&call["id"]),
            s(&call["function"]["name"]),
            s(&call["function"]["arguments"]),
        );
        output.push(if custom.contains(name) {
            custom_item(id, "completed", &unwrap_input(args), name)
        } else {
            call_item(id, "completed", args, name)
        });
    }
    let mut out = json!({
        "id": id, "object": "response", "created_at": body["created"], "status": if incomplete.is_some() { "incomplete" } else { "completed" },
        "background": false, "error": null, "incomplete_details": incomplete.map(|r| json!({"reason": r})), "model": body["model"],
    });
    let mut e = echo(request);
    if !e.contains_key("max_output_tokens")
        && let Some(n) = request.get("max_tokens").filter(|v| !v.is_null())
    {
        e.insert("max_output_tokens".into(), n.clone());
    }
    out.as_object_mut().unwrap().extend(e);
    out["output"] = Value::Array(output);
    if body["usage"].is_object() {
        out["usage"] = chat_usage_to_responses(&body["usage"]);
    }
    out
}

struct Open {
    index: u64,
    id: String,
    text: String,
}

struct ToolState {
    out_index: u64,
    call_id: String,
    name: String,
    args: String,
    open: bool,
}

/// Chat Completions SSE → Responses SSE events (Go ConvertOpenAIChatCompletionsResponseToOpenAIResponses).
pub struct ChatToResponses {
    model: String,
    custom: HashSet<String>,
    echo: Map<String, Value>,
    seq: u64,
    started: bool,
    completed: bool,
    id: String,
    created: Value,
    next_index: u64,
    reasoning: Option<Open>,
    message: Option<Open>,
    tools: HashMap<u64, ToolState>,
    items: Vec<(u64, Value)>,
    finish: Option<String>,
    usage: Option<Value>,
}

impl ChatToResponses {
    /// `request` is the client's original Responses request.
    pub fn new(model: &str, request: &Value) -> Self {
        ChatToResponses {
            model: model.into(),
            custom: custom_tool_names(request),
            echo: echo(request),
            seq: 0,
            started: false,
            completed: false,
            id: String::new(),
            created: json!(0),
            next_index: 0,
            reasoning: None,
            message: None,
            tools: HashMap::new(),
            items: vec![],
            finish: None,
            usage: None,
        }
    }

    fn ev(&mut self, out: &mut Vec<String>, kind: &str, mut v: Value) {
        self.seq += 1;
        v["type"] = json!(kind);
        v["sequence_number"] = json!(self.seq);
        out.push(format!("event: {kind}\ndata: {v}\n\n"));
    }

    fn close_reasoning(&mut self, out: &mut Vec<String>) {
        if let Some(r) = self.reasoning.take() {
            let base = json!({"item_id": r.id, "output_index": r.index, "summary_index": 0});
            let mut done = base.clone();
            done["text"] = json!(r.text);
            self.ev(out, "response.reasoning_summary_text.done", done);
            let mut part = base;
            part["part"] = json!({"type": "summary_text", "text": r.text});
            self.ev(out, "response.reasoning_summary_part.done", part);
            let summary = json!([{"type": "summary_text", "text": r.text}]);
            self.ev(out, "response.output_item.done", json!({"output_index": r.index, "item": {"id": r.id, "type": "reasoning", "encrypted_content": "", "summary": summary}}));
            self.items.push((
                r.index,
                json!({"id": r.id, "type": "reasoning", "summary": summary}),
            ));
        }
    }

    fn close_message(&mut self, out: &mut Vec<String>, status: &str) {
        if let Some(m) = self.message.take() {
            let base = json!({"item_id": m.id, "output_index": m.index, "content_index": 0});
            let mut done = base.clone();
            done["text"] = json!(m.text);
            done["logprobs"] = json!([]);
            self.ev(out, "response.output_text.done", done);
            let mut part = base;
            part["part"] =
                json!({"type": "output_text", "annotations": [], "logprobs": [], "text": m.text});
            self.ev(out, "response.content_part.done", part);
            let item = message_item(&m.id, status, &m.text);
            self.ev(
                out,
                "response.output_item.done",
                json!({"output_index": m.index, "item": item}),
            );
            self.items.push((m.index, item));
        }
    }

    fn close_tools(&mut self, out: &mut Vec<String>) {
        let mut open: Vec<u64> = self
            .tools
            .iter()
            .filter(|(_, t)| t.open)
            .map(|(k, _)| *k)
            .collect();
        open.sort_by_key(|k| self.tools[k].out_index);
        for k in open {
            let t = self.tools.get_mut(&k).unwrap();
            t.open = false;
            let (index, args, call_id, name) = (
                t.out_index,
                t.args.clone(),
                t.call_id.clone(),
                t.name.clone(),
            );
            let item = if self.custom.contains(&name) {
                // shortcut: the freeform input is sent as one delta at the end; Go streams decoded fragments.
                let (id, input) = (format!("ctc_{call_id}"), unwrap_input(&args));
                if !input.is_empty() {
                    self.ev(out, "response.custom_tool_call_input.delta", json!({"item_id": id, "call_id": call_id, "output_index": index, "delta": input}));
                }
                self.ev(out, "response.custom_tool_call_input.done", json!({"item_id": id, "call_id": call_id, "output_index": index, "input": input}));
                custom_item(&call_id, "completed", &input, &name)
            } else {
                self.ev(out, "response.function_call_arguments.done", json!({"item_id": format!("fc_{call_id}"), "output_index": index, "arguments": args}));
                call_item(&call_id, "completed", &args, &name)
            };
            self.ev(
                out,
                "response.output_item.done",
                json!({"output_index": index, "item": item}),
            );
            self.items.push((index, item));
        }
    }

    fn close_all(&mut self, out: &mut Vec<String>) {
        let status = if self.finish.as_deref().and_then(incomplete_reason).is_some() {
            "incomplete"
        } else {
            "completed"
        };
        self.close_reasoning(out);
        self.close_message(out, status);
        self.close_tools(out);
    }

    /// Emits the terminal event once; also called at upstream EOF without `[DONE]`.
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = vec![];
        if self.completed || !self.started {
            return out;
        }
        self.close_all(&mut out);
        self.completed = true;
        let incomplete = self.finish.as_deref().and_then(incomplete_reason);
        let mut response = json!({"id": self.id, "object": "response", "created_at": self.created, "status": if incomplete.is_some() { "incomplete" } else { "completed" }, "background": false, "error": null});
        if let Some(reason) = incomplete {
            response["incomplete_details"] = json!({"reason": reason});
        }
        response["model"] = json!(self.model);
        response.as_object_mut().unwrap().extend(self.echo.clone());
        self.items.sort_by_key(|(i, _)| *i);
        response["output"] = Value::Array(self.items.iter().map(|(_, v)| v.clone()).collect());
        if let Some(u) = &self.usage {
            response["usage"] = chat_usage_to_responses(u);
        }
        let kind = if incomplete.is_some() {
            "response.incomplete"
        } else {
            "response.completed"
        };
        self.ev(&mut out, kind, json!({"response": response}));
        out
    }

    pub fn on_data(&mut self, data: &[u8]) -> Vec<String> {
        if data == b"[DONE]" {
            return self.finish();
        }
        let mut out = vec![];
        let Ok(v) = serde_json::from_slice::<Value>(data) else {
            return out;
        };
        if self.completed {
            return out;
        }
        if !self.started {
            self.started = true;
            self.id = s(&v["id"]).to_owned();
            self.created = v["created"].clone();
            let base = json!({"id": self.id, "object": "response", "created_at": self.created, "status": "in_progress"});
            let mut created = base.clone();
            created["background"] = json!(false);
            created["error"] = Value::Null;
            created["output"] = json!([]);
            created["model"] = json!(self.model);
            self.ev(&mut out, "response.created", json!({"response": created}));
            let mut progress = base;
            progress["output"] = json!([]);
            progress["model"] = json!(self.model);
            self.ev(
                &mut out,
                "response.in_progress",
                json!({"response": progress}),
            );
        }
        if v["usage"].is_object() {
            self.usage = Some(v["usage"].clone());
        }
        let Some(choice) = v["choices"].get(0) else {
            return out;
        };
        let ci = choice["index"].as_u64().unwrap_or(0);
        let delta = &choice["delta"];
        if let Some(r) = delta["reasoning_content"]
            .as_str()
            .filter(|r| !r.is_empty())
        {
            if self.reasoning.is_none() {
                let index = self.next_index;
                self.next_index += 1;
                let id = format!("rs_{}_{ci}", self.id);
                self.ev(&mut out, "response.output_item.added", json!({"output_index": index, "item": {"id": id, "type": "reasoning", "status": "in_progress", "summary": []}}));
                self.ev(&mut out, "response.reasoning_summary_part.added", json!({"item_id": id, "output_index": index, "summary_index": 0, "part": {"type": "summary_text", "text": ""}}));
                self.reasoning = Some(Open {
                    index,
                    id,
                    text: String::new(),
                });
            }
            let rs = self.reasoning.as_mut().unwrap();
            rs.text.push_str(r);
            let (id, index) = (rs.id.clone(), rs.index);
            self.ev(
                &mut out,
                "response.reasoning_summary_text.delta",
                json!({"item_id": id, "output_index": index, "summary_index": 0, "delta": r}),
            );
        }
        let content = text_of(&delta["content"]);
        if !content.is_empty() {
            self.close_reasoning(&mut out);
            if self.message.is_none() {
                let index = self.next_index;
                self.next_index += 1;
                let id = format!("msg_{}_{ci}", self.id);
                self.ev(&mut out, "response.output_item.added", json!({"output_index": index, "item": {"id": id, "type": "message", "status": "in_progress", "content": [], "role": "assistant"}}));
                self.ev(&mut out, "response.content_part.added", json!({"item_id": id, "output_index": index, "content_index": 0, "part": {"type": "output_text", "annotations": [], "logprobs": [], "text": ""}}));
                self.message = Some(Open {
                    index,
                    id,
                    text: String::new(),
                });
            }
            let m = self.message.as_mut().unwrap();
            m.text.push_str(&content);
            let (id, index) = (m.id.clone(), m.index);
            self.ev(&mut out, "response.output_text.delta", json!({"item_id": id, "output_index": index, "content_index": 0, "delta": content, "logprobs": []}));
        }
        for (n, call) in delta["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let key = call["index"].as_u64().unwrap_or(n as u64);
            if !self.tools.contains_key(&key) {
                self.close_reasoning(&mut out);
                let index = self.next_index;
                self.next_index += 1;
                let call_id = call["id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("call_{}_{key}", self.id));
                let name = s(&call["function"]["name"]).to_owned();
                let item = if self.custom.contains(&name) {
                    custom_item(&call_id, "in_progress", "", &name)
                } else {
                    call_item(&call_id, "in_progress", "", &name)
                };
                self.ev(
                    &mut out,
                    "response.output_item.added",
                    json!({"output_index": index, "item": item}),
                );
                self.tools.insert(
                    key,
                    ToolState {
                        out_index: index,
                        call_id,
                        name,
                        args: String::new(),
                        open: true,
                    },
                );
            }
            let fragment = s(&call["function"]["arguments"]);
            if !fragment.is_empty() {
                let t = self.tools.get_mut(&key).unwrap();
                t.args.push_str(fragment);
                let (id, index, custom) = (
                    format!("fc_{}", t.call_id),
                    t.out_index,
                    self.custom.contains(&t.name),
                );
                if !custom {
                    self.ev(
                        &mut out,
                        "response.function_call_arguments.delta",
                        json!({"item_id": id, "output_index": index, "delta": fragment}),
                    );
                }
            }
        }
        if let Some(f) = choice["finish_reason"].as_str().filter(|f| !f.is_empty()) {
            self.finish = Some(f.to_owned());
            self.close_all(&mut out);
        }
        out
    }
}

// ---------- Codex (Responses) → Chat responses ----------

fn chat_chunk(id: &str, created: &Value, model: &str, delta: Value, finish: Option<&str>) -> Value {
    json!({"id": id, "object": "chat.completion.chunk", "created": created, "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish, "native_finish_reason": finish}]})
}

/// Codex Responses SSE → Chat Completions chunks (Go ConvertCodexResponseToOpenAI).
#[derive(Default)]
pub struct CodexToChat {
    /// Short Codex tool name → client name.
    names: HashMap<String, String>,
    id: String,
    created: Value,
    model: String,
    tools: HashMap<String, u64>,
    next_tool: u64,
}

impl CodexToChat {
    /// `request` is the client's Chat request, used to restore shortened tool names.
    pub fn new(model: &str, request: &Value) -> Self {
        let names = codex_tool_names(request)
            .into_iter()
            .map(|(orig, short)| (short, orig))
            .collect();
        CodexToChat {
            names,
            model: model.into(),
            created: json!(0),
            ..Default::default()
        }
    }

    pub fn on_data(&mut self, data: &[u8]) -> Vec<Value> {
        let Ok(v) = serde_json::from_slice::<Value>(data) else {
            return vec![];
        };
        let chunk =
            |me: &Self, delta: Value| chat_chunk(&me.id, &me.created, &me.model, delta, None);
        match s(&v["type"]) {
            "response.created" => {
                self.id = s(&v["response"]["id"]).to_owned();
                self.created = v["response"]["created_at"].clone();
                if let Some(m) = v["response"]["model"].as_str().filter(|m| !m.is_empty()) {
                    self.model = m.to_owned();
                }
                vec![]
            }
            "response.output_text.delta" => vec![chunk(
                self,
                json!({"role": "assistant", "content": v["delta"]}),
            )],
            "response.reasoning_summary_text.delta" => vec![chunk(
                self,
                json!({"role": "assistant", "reasoning_content": v["delta"]}),
            )],
            "response.reasoning_summary_text.done" => vec![chunk(
                self,
                json!({"role": "assistant", "reasoning_content": "\n\n"}),
            )],
            "response.output_item.added" if v["item"]["type"] == "function_call" => {
                let index = self.next_tool;
                self.next_tool += 1;
                self.tools.insert(s(&v["item"]["id"]).to_owned(), index);
                let name = s(&v["item"]["name"]);
                let name = self.names.get(name).map_or(name, String::as_str);
                let call = json!({"index": index, "id": v["item"]["call_id"], "type": "function", "function": {"name": name, "arguments": ""}});
                vec![chunk(
                    self,
                    json!({"role": "assistant", "tool_calls": [call]}),
                )]
            }
            "response.function_call_arguments.delta" => {
                let index = self
                    .tools
                    .get(s(&v["item_id"]))
                    .copied()
                    .unwrap_or(self.next_tool.saturating_sub(1));
                vec![chunk(
                    self,
                    json!({"tool_calls": [{"index": index, "function": {"arguments": v["delta"]}}]}),
                )]
            }
            kind @ ("response.completed" | "response.incomplete") => {
                let finish = if kind == "response.incomplete" {
                    "length"
                } else if self.next_tool > 0 {
                    "tool_calls"
                } else {
                    "stop"
                };
                let mut last = chat_chunk(
                    &self.id,
                    &self.created,
                    &self.model,
                    json!({}),
                    Some(finish),
                );
                if v["response"]["usage"].is_object() {
                    last["usage"] = responses_usage_to_chat(&v["response"]["usage"]);
                }
                vec![last]
            }
            _ => vec![],
        }
    }
}

/// Codex terminal event → Chat completion (Go ConvertCodexResponseToOpenAINonStream).
pub fn codex_to_chat_nonstream(event: &Value, request: &Value) -> Value {
    let names: HashMap<String, String> = codex_tool_names(request)
        .into_iter()
        .map(|(orig, short)| (short, orig))
        .collect();
    let r = &event["response"];
    let (mut content, mut reasoning, mut calls) = (String::new(), vec![], vec![]);
    for item in r["output"].as_array().into_iter().flatten() {
        match s(&item["type"]) {
            "message" => content.push_str(
                &item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["type"] == "output_text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<String>(),
            ),
            "reasoning" => reasoning.extend(
                item["summary"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p["text"].as_str()),
            ),
            "function_call" => {
                let name = s(&item["name"]);
                let name = names.get(name).map_or(name, String::as_str);
                calls.push(json!({"id": item["call_id"], "type": "function", "function": {"name": name, "arguments": item["arguments"]}}));
            }
            _ => {}
        }
    }
    let finish = if event["type"] == "response.incomplete" {
        "length"
    } else if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let message = json!({
        "role": "assistant",
        "content": if content.is_empty() { Value::Null } else { json!(content) },
        "reasoning_content": if reasoning.is_empty() { Value::Null } else { json!(reasoning.join("\n\n")) },
        "tool_calls": if calls.is_empty() { Value::Null } else { Value::Array(calls) },
    });
    let mut out = json!({"id": r["id"], "object": "chat.completion", "created": r["created_at"], "model": r["model"],
        "choices": [{"index": 0, "message": message, "finish_reason": finish, "native_finish_reason": finish}]});
    if r["usage"].is_object() {
        out["usage"] = responses_usage_to_chat(&r["usage"]);
    }
    out
}

/// Runs the corpus in tests/translate/cases.json and prints outputs in the Go oracle format.
pub fn oracle(path: &std::path::Path) -> anyhow::Result<()> {
    let mut cases: Vec<Value> = serde_json::from_slice(&std::fs::read(path)?)?;
    for c in &mut cases {
        let (model, stream, req) = (
            s(&c["model"]).to_owned(),
            c["stream"] == true,
            c["request"].clone(),
        );
        let chunks: Vec<String> = c["chunks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|x| s(x).to_owned())
            .collect();
        let data = |line: &str| {
            line.strip_prefix("data:")
                .map(|d| d.trim().as_bytes().to_vec())
        };
        c["output"] = match s(&c["kind"]) {
            "responses_to_chat_request" => responses_to_chat_request(&req, &model, stream),
            "chat_to_codex_request" => chat_to_codex_request(&req, &model, stream),
            "chat_to_responses_stream" => {
                let mut t = ChatToResponses::new(&model, &req);
                Value::Array(
                    chunks
                        .iter()
                        .filter_map(|l| data(l))
                        .flat_map(|d| t.on_data(&d))
                        .map(Value::String)
                        .collect(),
                )
            }
            "chat_to_responses_nonstream" => chat_to_responses_nonstream(
                &c["body"],
                &responses_to_chat_request(&req, &model, false),
                &req,
            ),
            "codex_to_chat_stream" => {
                let mut t = CodexToChat::new(&model, &req);
                Value::Array(
                    chunks
                        .iter()
                        .filter_map(|l| data(l))
                        .flat_map(|d| t.on_data(&d))
                        .map(|v| Value::String(v.to_string()))
                        .collect(),
                )
            }
            "codex_to_chat_nonstream" => codex_to_chat_nonstream(&c["body"], &req),
            other => anyhow::bail!("unknown kind {other}"),
        };
    }
    println!("{}", serde_json::to_string_pretty(&cases)?);
    Ok(())
}
