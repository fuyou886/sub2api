//! Text Chat Completions over native Anthropic Messages or Gemini generateContent.
use crate::{
    config::Platform,
    db::{Ticket, now},
    error::*,
    protocol::Payload,
    usage::Usage,
};
use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

pub struct Chat {
    pub path: String,
    pub body: Value,
    pub stream: bool,
    pub google: bool,
    include_usage: bool,
    model: String,
    id: String,
    created: i64,
}

fn text(v: &Value) -> Result<String> {
    if let Some(s) = v.as_str() {
        return Ok(s.to_owned());
    }
    let invalid = bad("Chat translation supports text content only");
    let parts = v.as_array().ok_or(invalid)?;
    let mut result = String::new();
    for part in parts {
        if part["type"] != "text" {
            return Err(invalid);
        }
        result.push_str(part["text"].as_str().ok_or(invalid)?);
    }
    Ok(result)
}
impl Chat {
    pub fn new(payload: &Payload, platform: Platform, alias: &str, target: &str) -> Result<Self> {
        let Payload::Json(m) = payload else {
            return Err(bad("Expected a JSON chat request"));
        };
        let google = platform == Platform::Gemini;
        let invalid = bad("Unsupported Chat Completions parameter for this provider");
        for field in m.keys() {
            if !matches!(
                field.as_str(),
                "model"
                    | "messages"
                    | "temperature"
                    | "top_p"
                    | "max_tokens"
                    | "max_completion_tokens"
                    | "stream"
                    | "stream_options"
                    | "stop"
                    | "n"
                    | "user"
            ) {
                return Err(invalid);
            }
        }
        if m.get("n").is_some_and(|n| n != 1) || m.get("stream").is_some_and(|v| !v.is_boolean()) {
            return Err(invalid);
        }
        let stream = m.get("stream").and_then(Value::as_bool).unwrap_or(false);
        let include_usage = m
            .get("stream_options")
            .is_some_and(|v| v["include_usage"] == true);
        let messages = m
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(bad("Missing messages"))?;
        let mut system = Vec::new();
        let mut turns = Vec::new();
        for msg in messages {
            if !msg["tool_calls"].is_null() || !msg["function_call"].is_null() {
                return Err(invalid);
            }
            let value = text(&msg["content"])?;
            let role = match msg["role"].as_str() {
                Some("system" | "developer") if turns.is_empty() => {
                    system.push(value);
                    continue;
                }
                Some("assistant") if google => "model",
                Some("assistant") => "assistant",
                Some("user") => "user",
                _ => return Err(bad("Unsupported role or misplaced system message")),
            };
            turns.push(if google {
                json!({"role":role,"parts":[{"text":value}]})
            } else {
                json!({"role":role,"content":value})
            });
        }
        if turns.is_empty() {
            return Err(bad("Expected at least one user message"));
        }
        let mut options = json!({});
        let limit = m.get("max_completion_tokens").or(m.get("max_tokens"));
        if let Some(v) = limit {
            if !v.as_u64().is_some_and(|n| n > 0) {
                return Err(invalid);
            }
            options[if google {
                "maxOutputTokens"
            } else {
                "max_tokens"
            }] = v.clone();
        } else if !google {
            options["max_tokens"] = json!(4096);
        }
        for (key, other) in [("temperature", "temperature"), ("top_p", "topP")] {
            if let Some(v) = m.get(key) {
                options[if google { other } else { key }] = v.clone();
            }
        }
        if let Some(stop) = m.get("stop").filter(|v| !v.is_null()) {
            let values = match stop {
                Value::String(_) => json!([stop]),
                Value::Array(a) if a.iter().all(Value::is_string) => stop.clone(),
                _ => return Err(invalid),
            };
            options[if google {
                "stopSequences"
            } else {
                "stop_sequences"
            }] = values;
        }
        let (path, body) = if google {
            let verb = if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            };
            let mut body = json!({"contents":turns,"generationConfig":options});
            if !system.is_empty() {
                body["systemInstruction"] = json!({"parts":[{"text":system.join("\n\n")}]});
            }
            (format!("models/{target}:{verb}"), body)
        } else {
            options["model"] = json!(target);
            options["stream"] = json!(stream);
            options["messages"] = json!(turns);
            if !system.is_empty() {
                options["system"] = json!(system.join("\n\n"));
            }
            ("messages".to_owned(), options)
        };
        Ok(Self {
            path,
            body,
            stream,
            google,
            include_usage,
            model: alias.to_string(),
            id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
            created: now(),
        })
    }

    fn extract(&self, event: &Value) -> Result<(String, Option<&'static str>)> {
        if event.get("error").is_some() || event["type"] == "error" {
            return Err(UPSTREAM);
        }
        let mut output = String::new();
        let reason = if self.google {
            let first = &event["candidates"][0];
            if let Some(parts) = first["content"]["parts"].as_array() {
                for part in parts {
                    if part["thought"] != true
                        && let Some(t) = part["text"].as_str()
                    {
                        output.push_str(t)
                    }
                }
            }
            first["finishReason"].as_str().or_else(|| {
                event["promptFeedback"]["blockReason"]
                    .as_str()
                    .map(|_| "SAFETY")
            })
        } else {
            if let Some(parts) = event["content"].as_array() {
                for part in parts {
                    if part["type"] == "text"
                        && let Some(t) = part["text"].as_str()
                    {
                        output.push_str(t)
                    }
                }
            }
            if event["delta"]["type"] == "text_delta"
                && let Some(t) = event["delta"]["text"].as_str()
            {
                output.push_str(t)
            }
            if event["content_block"]["type"] == "text"
                && let Some(t) = event["content_block"]["text"].as_str()
            {
                output.push_str(t)
            }
            event["stop_reason"]
                .as_str()
                .or(event["delta"]["stop_reason"].as_str())
        };
        let reason = match reason {
            Some("max_tokens" | "MAX_TOKENS") => Some("length"),
            Some("end_turn" | "stop_sequence" | "STOP") => Some("stop"),
            Some("tool_use") => return Err(UPSTREAM),
            Some(_) => Some("content_filter"),
            None => None,
        };
        Ok((output, reason))
    }
    fn usage(u: Usage) -> Value {
        let input = u.input + u.read + u.write;
        json!({"prompt_tokens":input,"completion_tokens":u.output,"total_tokens":input+u.output,
            "prompt_tokens_details":{"cached_tokens":u.read}})
    }
    pub fn complete(&self, value: &Value, usage: Usage) -> Result<Bytes> {
        let (out, reason) = self.extract(value)?;
        let result = json!({
            "id":self.id,"created":self.created,"model":self.model,"object":"chat.completion",
            "choices":[{"index":0,"message":{"role":"assistant","content":out},"finish_reason":reason.ok_or(UPSTREAM)?}],
            "usage":Self::usage(usage)
        });
        Ok(Bytes::from(result.to_string()))
    }
    fn chunk(&self, delta: Value, reason: Option<&str>, usage: Option<Usage>) -> Bytes {
        let mut event = json!({"id":self.id,"created":self.created,"model":self.model,"object":"chat.completion.chunk"});
        if let Some(u) = usage {
            event["choices"] = json!([]);
            event["usage"] = Self::usage(u);
        } else {
            event["choices"] = json!([{"index":0,"delta":delta,"finish_reason":reason}]);
        }
        Bytes::from(format!("data: {event}\n\n"))
    }
    pub fn stream_body(
        self,
        response: reqwest::Response,
        permit: OwnedSemaphorePermit,
        mut ticket: Ticket,
    ) -> Body {
        let chunks = async_stream::stream! {
            let _permit=permit;
            let mut usage=Usage::default();
            let mut finish=None;
            let mut line=Vec::new();
            let mut stream=response.bytes_stream();
            yield Ok::<_,std::io::Error>(self.chunk(json!({"role":"assistant","content":""}),None,None));
            let mut failed=false;
            'events: while let Some(item)=stream.next().await{
                let Ok(bytes)=item else{failed=true;break};
                for part in bytes.split_inclusive(|b|*b==b'\n'){
                    if line.len()+part.len()>1024*1024{failed=true;break 'events}
                    line.extend_from_slice(part);
                    if !line.ends_with(b"\n"){continue}
                    if let Some(data)=line.strip_prefix(b"data:"){
                        let Ok(event)=serde_json::from_slice::<Value>(data) else{failed=true;break 'events};
                        let Ok((content,reason))=self.extract(&event) else{failed=true;break 'events};
                        usage.observe(&event);
                        ticket.observed(usage);
                        if !content.is_empty(){yield Ok(self.chunk(json!({"content":content}),None,None));}
                        finish=reason.or(finish);
                    }
                    line.clear();
                }
            }
            if failed || finish.is_none(){
                let _=ticket.finish(502).await;
                yield Err(std::io::Error::other("incomplete upstream event stream"));
                return
            }
            if ticket.finish(200).await.is_err(){
                yield Err(std::io::Error::other("settlement failed"));
                return
            }
            yield Ok(self.chunk(json!({}),finish,None));
            if self.include_usage{yield Ok(self.chunk(json!({}),None,Some(usage)));}
            yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
        };
        Body::from_stream(chunks)
    }
}
