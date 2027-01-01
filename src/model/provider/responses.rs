use super::*;

pub(super) fn body(options: &ProviderOptions, model: &str, request: ModelRequest) -> Value {
    let mut input = Vec::new();
    for message in request.messages {
        let mut parts = Vec::new();
        let start = input.len();
        for block in message.blocks {
            match block {
                Block::Text(text) if message.role == Role::Assistant => {
                    input.push(json!({"type":"message","role":"assistant","content":text}));
                }
                Block::Text(text) => parts.push(json!({"type":"input_text","text":text})),
                Block::Image { media_type, data_base64 } => parts.push(json!({
                    "type":"input_image","image_url":format!("data:{media_type};base64,{data_base64}")
                })),
                Block::ToolUse { id, name, input: args, .. } => input.push(json!({
                    "type":"function_call","call_id":id,"name":name,"arguments":args.to_string()
                })),
                Block::ToolResult { id, content, .. } => input.push(json!({
                    "type":"function_call_output","call_id":id,"output":content
                })),
                Block::Thinking(mut item) if item["type"] == "reasoning" => {
                    if let Some(obj) = item.as_object_mut() {
                        obj.remove("id");
                    }
                    input.push(item);
                }
                Block::Thinking(_) | Block::Reasoning(_) => {}
            }
        }
        if !parts.is_empty() {
            // finish_batch groups images after all results; only a single call has an unambiguous owner.
            if let [result] = &mut input[start..]
                && result["type"] == "function_call_output"
                && parts.iter().all(|part| part["type"] == "input_image")
            {
                parts.insert(0, json!({"type":"input_text","text":result["output"]}));
                result["output"] = Value::Array(parts);
            } else {
                input.push(json!({"type":"message","role":"user","content":parts}));
            }
        }
    }
    let tools: Vec<_> = request
        .tools
        .into_iter()
        .map(|tool| {
            json!({
                "type":"function","name":tool.name,"description":tool.description,
                "parameters":tool.schema,"strict":false
            })
        })
        .collect();
    let mut body = json!({
        "model":model,"instructions":request.system,"input":input,"tools":tools,
        "max_output_tokens":request.max_output_tokens,"parallel_tool_calls":true,
        "store":false,"stream":true
    });
    if crate::model::models::openai_reasoning(model) {
        body["include"] = json!(["reasoning.encrypted_content"]);
        if let Some(effort) = &options.effort {
            body["reasoning"] = json!({"effort":effort});
        }
    }
    body
}

impl Collector {
    pub(super) fn responses_usage(&mut self, response: &Value) -> Result<()> {
        let usage = &response["usage"];
        if usage.is_null() {
            return Ok(());
        }
        self.usage.input = usage["input_tokens"]
            .as_u64()
            .ok_or_else(|| Error::Provider(crate::tr!("engine.missing_input").into()))?;
        self.usage.output = usage["output_tokens"]
            .as_u64()
            .ok_or_else(|| Error::Provider(crate::tr!("engine.missing_output").into()))?;
        self.usage.cache_read = usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0)
            .min(self.usage.input);
        self.usage_reported = true;
        Ok(())
    }

    pub(super) fn responses_complete(&self) -> Result<bool> {
        match self.stop.as_deref() {
            Some("completed") if self.output.is_empty() => {
                Err(Error::Provider("empty model response".into()))
            }
            Some("completed") => Ok(true),
            Some("length") => Ok(false),
            _ => Err(Error::Provider("missing or unsupported stop reason".into())),
        }
    }

    pub(super) fn check_responses_error(&mut self, frame: &Value) -> Result<()> {
        if frame["type"] == "response.failed" {
            self.responses_usage(&frame["response"])?;
            return Err(stream_error(&frame["response"]["error"]));
        }
        Ok(())
    }

    pub(super) fn responses_event(&mut self, mut frame: Value) -> Result<Vec<Event>> {
        let complete = match frame["type"].as_str() {
            Some("response.output_text.delta" | "response.reasoning_summary_text.delta") => {
                let delta = frame["delta"]
                    .as_str()
                    .ok_or_else(|| Error::Provider(crate::tr!("engine.missing_delta").into()))?;
                return Ok(vec![if frame["type"] == "response.output_text.delta" {
                    Event::Text(delta.into())
                } else {
                    Event::Reasoning(delta.into())
                }]);
            }
            Some("response.completed") => true,
            Some("response.incomplete") => false,
            _ => return Ok(Vec::new()),
        };
        let response = frame
            .get_mut("response")
            .filter(|v| v.is_object())
            .ok_or_else(|| Error::Provider(crate::tr!("engine.missing_response").into()))?;
        self.responses_usage(response)?;
        let status = if complete { "completed" } else { "incomplete" };
        if response["status"] != status {
            return Err(Error::Provider(crate::tr!("engine.status_mismatch").into()));
        }
        if !complete && response["incomplete_details"]["reason"] != "max_output_tokens" {
            return Err(Error::Provider(crate::tr!("engine.incomplete").into()));
        }
        // Only the terminal snapshot commits output. Deltas can interleave across items.
        let Value::Array(items) = response["output"].take() else {
            return Err(Error::Provider(crate::tr!("engine.missing_list").into()));
        };
        for item in items {
            match item["type"].as_str() {
                Some("message") => {
                    let parts = item["content"].as_array().ok_or_else(|| {
                        Error::Provider(crate::tr!("engine.missing_content").into())
                    })?;
                    for part in parts {
                        if part["type"] == "refusal" {
                            return Err(Error::Provider(
                                crate::tr!("engine.refusal_reason").into(),
                            ));
                        }
                        let text = part["text"]
                            .as_str()
                            .filter(|_| part["type"] == "output_text")
                            .ok_or_else(|| {
                                Error::Provider(crate::tr!("engine.invalid_content").into())
                            })?;
                        self.output.push(Block::Text(text.into()));
                    }
                }
                Some("reasoning") => self.output.push(Block::Thinking(item)),
                Some("function_call") if !complete => continue,
                Some("function_call") => {
                    if !item["status"].is_null() && item["status"] != "completed" {
                        return Err(Error::Provider(crate::tr!("engine.incomplete_tool").into()));
                    }
                    let field = |key: &str| {
                        item[key]
                            .as_str()
                            .filter(|s| key == "arguments" || !s.is_empty())
                            .ok_or_else(|| Error::Provider(crate::trf!("engine.missing_key")))
                    };
                    let input = tool_input(field("arguments")?);
                    self.output.push(Block::ToolUse {
                        id: field("call_id")?.into(),
                        name: field("name")?.into(),
                        input,
                        extra: None,
                    });
                }
                _ => {
                    return Err(Error::Provider(
                        crate::tr!("engine.unsupported_item").into(),
                    ));
                }
            }
        }
        self.stop = Some(if complete { "completed" } else { "length" }.into());
        self.done = true;
        Ok(Vec::new())
    }
}
