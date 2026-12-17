//! Convert runes messages to stateless Responses API input and completed output back to tool calls.

use runes_protocol::{
    provider::{Completion, Request, Usage},
    Function, Role, ToolCall,
};
use serde_json::{json, Value};

use crate::Result;

const INVALID: &str = "Invalid ChatGPT response";

pub fn body(request: Request) -> Result<Value> {
    let mut input = Vec::new();
    let mut instructions = Vec::new();
    if !request.tools.is_empty() {
        // ChatGPT plan requests don't accept ungrouped functions in the top-level tools list.
        let mut tools = Vec::new();
        for tool in request.tools {
            let mut function = tool["function"].clone();
            if !function["name"].is_string() {
                return Err("Invalid function definition");
            }
            function["type"] = json!("function");
            function["strict"] = json!(false);
            tools.push(function);
        }
        input.push(json!({"role":"developer", "type":"additional_tools", "tools":tools}));
    }
    for msg in request.messages {
        let text = msg.content.unwrap_or_default();
        match msg.role {
            Role::System => instructions.push(text),
            Role::User => input.push(json!({"role":"user", "content":text})),
            Role::Tool => input.push(json!({"type":"function_call_output",
                "call_id":msg.tool_call_id.ok_or("Missing tool call ID")?, "output":text})),
            Role::Assistant => {
                // The engine strips foreign extra before dispatch. Only replay encrypted reasoning.
                let extra = msg.extra.unwrap_or_default();
                if let Some(items) = extra["reasoning"].as_array() {
                    input.extend(
                        items
                            .iter()
                            .filter(|v| {
                                v["type"] == "reasoning" && v["encrypted_content"].is_string()
                            })
                            .cloned(),
                    );
                }
                if !text.is_empty() {
                    let mut item = json!({"type":"message", "role":"assistant", "status":"completed",
                        "content":[{"type":"output_text", "text":text, "annotations":[]}]});
                    if extra["phase"].is_string() {
                        item["phase"] = extra["phase"].clone();
                    }
                    input.push(item);
                }
                for call in msg.tool_calls.unwrap_or_default() {
                    let mut item = json!({"type":"function_call", "call_id":call.id,
                        "name":call.function.name, "arguments":call.function.arguments, "status":"completed"});
                    if let Some(id) = call.extra.as_ref().and_then(|v| v["item_id"].as_str()) {
                        item["id"] = json!(id);
                    }
                    input.push(item);
                }
            }
        }
    }
    Ok(
        json!({"model":request.model, "input":input, "instructions":instructions.join("\n\n"),
        "store":false, "stream":true, "include":["reasoning.encrypted_content"]}),
    )
}

fn tool(item: &Value) -> Result<ToolCall> {
    let args = item["arguments"].as_str().ok_or(INVALID)?;
    if item["status"].as_str().is_some_and(|s| s != "completed")
        || !serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object())
    {
        return Err("Incomplete ChatGPT function call");
    }
    Ok(ToolCall {
        kind: "function".into(),
        id: item["call_id"].as_str().ok_or(INVALID)?.into(),
        function: Function {
            name: item["name"].as_str().ok_or(INVALID)?.into(),
            arguments: args.into(),
        },
        extra: item["id"].as_str().map(|id| json!({"item_id":id})),
    })
}

pub fn finish(response: &Value, incomplete: bool) -> Result<(String, Completion)> {
    let mut completion = Completion::default();
    if incomplete {
        completion.cut_off = Some("ChatGPT stopped before completing the reply".into());
    }
    if let (Some(prompt_tokens), Some(completion_tokens)) = (
        response["usage"]["input_tokens"].as_u64(),
        response["usage"]["output_tokens"].as_u64(),
    ) {
        completion.usage = Some(Usage {
            prompt_tokens,
            completion_tokens,
        });
    }
    let mut extra = json!({});
    let mut reasoning = Vec::new();
    let mut text = String::new();
    for item in response["output"].as_array().ok_or(INVALID)? {
        match item["type"].as_str() {
            Some("function_call") if !incomplete => completion.calls.push(tool(item)?),
            Some("reasoning") if item["encrypted_content"].is_string() => {
                reasoning.push(json!({"type":"reasoning", "id":item["id"],
                    "encrypted_content":item["encrypted_content"], "summary":[]}));
            }
            Some("message") => {
                if item["phase"].is_string() {
                    extra["phase"] = item["phase"].clone();
                }
                for part in item["content"].as_array().ok_or(INVALID)? {
                    if let Some(t) = part["text"].as_str().or_else(|| part["refusal"].as_str()) {
                        text.push_str(t);
                    }
                }
            }
            _ => {}
        }
    }
    if !reasoning.is_empty() {
        extra["reasoning"] = json!(reasoning);
    }
    if extra != json!({}) {
        completion.extra = Some(extra);
    }
    Ok((text, completion))
}
