use std::{collections::VecDeque, mem, sync::Arc};

use mk_ports::{
    CancelToken, ChatApiFormat, ChatClient, ChatEvent, ChatEventStream, ChatRequest, ChatRole,
    Endpoint, PortError, Result,
};
use reqwest::{header::HeaderValue, redirect::Policy, Response, StatusCode, Url};
use serde_json::{json, Value};
use tokio::runtime::Runtime;

use crate::{check_cancel, client_builder, transfer, OutboundPolicy, Phase, TLS_READINESS};

/// Async HTTP chat transport exposed as a blocking port.
pub struct HttpChatClient {
    runtime: Arc<Runtime>,
}

impl HttpChatClient {
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }
}

impl ChatClient for HttpChatClient {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> Result<Box<dyn ChatEventStream>> {
        check_cancel(cancel)?;
        let format = endpoint.format;
        let path = match format {
            ChatApiFormat::OpenAi => "chat/completions",
            ChatApiFormat::Anthropic => "v1/messages",
        };
        let mut url = Url::parse(&endpoint.base_url).map_err(|_| PortError::InvalidArgument)?;
        if !OutboundPolicy::Chat.decide(&url) {
            return Err(PortError::InvalidArgument);
        }
        TLS_READINESS.check(&url)?;
        url.set_path(&format!("{}/{path}", url.path().trim_end_matches('/')));
        let payload = payload(format, &request)?;
        let client = client_builder(endpoint.timeout)
            .redirect(Policy::none())
            .pool_max_idle_per_host(0)
            .build()
            .map_err(|_| PortError::Internal)?;
        let post = client.post(url).json(&payload);
        let post = match format {
            ChatApiFormat::OpenAi => post.bearer_auth(&endpoint.api_key),
            ChatApiFormat::Anthropic => {
                let mut key = HeaderValue::from_str(&endpoint.api_key)
                    .map_err(|_| PortError::InvalidArgument)?;
                key.set_sensitive(true);
                post.header("x-api-key", key)
                    .header("anthropic-version", "2023-06-01")
            }
        };

        let response = self.runtime.block_on(async {
            let response = transfer(cancel, Phase::Request, post.send()).await?;
            if response.status().is_success() {
                Ok(response)
            } else {
                Err(status_error(response, format, &request.model, cancel).await)
            }
        })?;
        Ok(Box::new(HttpChatStream {
            runtime: self.runtime.clone(),
            response: Some(response),
            sse: Sse::default(),
            cancel: cancel.clone(),
            format,
            model: request.model,
        }))
    }
}

fn payload(format: ChatApiFormat, request: &ChatRequest) -> Result<Value> {
    let mut system = None;
    let mut messages = Vec::with_capacity(request.messages.len());
    for (index, message) in request.messages.iter().enumerate() {
        let role = match message.role {
            ChatRole::System if format == ChatApiFormat::Anthropic => {
                if index != 0 {
                    return Err(PortError::InvalidArgument);
                }
                system = Some(&message.text);
                continue;
            }
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
        };
        messages.push(json!({ "role": role, "content": message.text }));
    }
    let mut payload = json!({
        "model": request.model,
        "max_tokens": request.max_output_tokens,
        "stream": true,
        "messages": messages,
    });
    if let Some(system) = system {
        payload["system"] = json!(system);
    }
    Ok(payload)
}

async fn status_error(
    mut response: Response,
    format: ChatApiFormat,
    model: &str,
    cancel: &CancelToken,
) -> PortError {
    // Statuses with a dedicated classification take precedence over the provider body.
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return PortError::ApiKeyInvalid,
        StatusCode::TOO_MANY_REQUESTS => return PortError::RateLimited,
        status if status.is_server_error() => return PortError::ProviderUnavailable,
        status if status.is_client_error() => {}
        _ => return PortError::ProviderError,
    }
    // Only a small structured error is needed for the provider-specific codes.
    const ERROR_BODY_LIMIT: usize = 64 * 1024;
    let mut body = Vec::new();
    loop {
        match transfer(cancel, Phase::Body, response.chunk()).await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= ERROR_BODY_LIMIT => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(PortError::Cancelled) => return PortError::Cancelled,
            // A complete body can refine the status. A failed read leaves its classification intact.
            Ok(Some(_)) | Err(_) => return PortError::ProviderError,
        }
    }
    match serde_json::from_slice::<Value>(&body) {
        Ok(value) => provider_error(format, &value["error"], model),
        Err(_) => PortError::ProviderError,
    }
}

fn provider_error(format: ChatApiFormat, error: &Value, model: &str) -> PortError {
    let kind = error["type"].as_str();
    match format {
        ChatApiFormat::OpenAi => match error["code"].as_str().or(kind) {
            Some("model_not_found") => PortError::ProviderModelNotFound,
            Some("content_policy_violation") => PortError::ContentRejected,
            Some("invalid_api_key" | "authentication_error" | "permission_error") => {
                PortError::ApiKeyInvalid
            }
            Some("rate_limit_exceeded" | "rate_limit_error") => PortError::RateLimited,
            _ => PortError::ProviderError,
        },
        ChatApiFormat::Anthropic => match kind {
            Some("not_found_error")
                if error["param"].as_str() == Some("model")
                    || error["message"]
                        .as_str()
                        .and_then(|message| message.strip_prefix("model: "))
                        == Some(model) =>
            {
                PortError::ProviderModelNotFound
            }
            Some("overloaded_error") => PortError::ProviderUnavailable,
            Some("authentication_error" | "permission_error") => PortError::ApiKeyInvalid,
            Some("rate_limit_error") => PortError::RateLimited,
            _ => PortError::ProviderError,
        },
    }
}

struct HttpChatStream {
    response: Option<Response>,
    runtime: Arc<Runtime>,
    sse: Sse,
    cancel: CancelToken,
    format: ChatApiFormat,
    model: String,
}

impl ChatEventStream for HttpChatStream {
    fn next(&mut self) -> Option<Result<ChatEvent>> {
        let response = self.response.as_mut()?;
        let result = self.runtime.block_on(async {
            loop {
                check_cancel(&self.cancel)?;
                if let Some(data) = self.sse.events.pop_front() {
                    if let Some(event) = event(self.format, &data?, &self.model)? {
                        return Ok(event);
                    }
                } else {
                    let Some(chunk) = transfer(&self.cancel, Phase::Body, response.chunk()).await?
                    else {
                        return Err(PortError::NetworkInterrupted);
                    };
                    if let Err(error) = self.sse.feed(&chunk) {
                        self.sse.events.push_back(Err(error));
                    }
                }
            }
        });
        if !matches!(result, Ok(ChatEvent::Delta { .. })) {
            self.response = None;
            self.sse = Sse::default();
        }
        Some(result)
    }
}

#[derive(Default)]
struct Sse {
    line: Vec<u8>,
    data: Vec<u8>,
    events: VecDeque<Result<Vec<u8>>>,
    saw_line: bool,
    skip_lf: bool,
}

impl Sse {
    // Leave room for sizable JSON deltas while bounding incomplete lines and multiline events.
    const LINE_LIMIT: usize = 256 * 1024;
    const DATA_LIMIT: usize = 1024 * 1024;

    fn feed(&mut self, chunk: &[u8]) -> Result<()> {
        for &byte in chunk {
            if mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            if matches!(byte, b'\n' | b'\r') {
                self.finish_line()?;
                self.skip_lf = byte == b'\r';
            } else {
                if self.line.len() == Self::LINE_LIMIT {
                    return Err(PortError::ProviderError);
                }
                self.line.push(byte);
            }
        }
        Ok(())
    }

    fn finish_line(&mut self) -> Result<()> {
        let line = if mem::replace(&mut self.saw_line, true) {
            &self.line
        } else {
            self.line
                .strip_prefix(b"\xef\xbb\xbf")
                .unwrap_or(&self.line)
        };
        if line.is_empty() {
            if self.data.pop().is_some() {
                self.events.push_back(Ok(mem::take(&mut self.data)));
            }
        } else if let Some(data) = line
            .strip_prefix(b"data:")
            .or_else(|| (line == b"data").then_some(b"".as_slice()))
        {
            let data = data.strip_prefix(b" ").unwrap_or(data);
            if self.data.len() + data.len() + 1 > Self::DATA_LIMIT {
                return Err(PortError::ProviderError);
            }
            self.data.extend_from_slice(data);
            self.data.push(b'\n');
        }
        self.line.clear();
        Ok(())
    }
}

fn event(format: ChatApiFormat, data: &[u8], model: &str) -> Result<Option<ChatEvent>> {
    if format == ChatApiFormat::OpenAi && data == b"[DONE]" {
        return Ok(Some(ChatEvent::Finished));
    }
    let value: Value = serde_json::from_slice(data).map_err(|_| PortError::ProviderError)?;
    match format {
        ChatApiFormat::OpenAi => {
            if !value["error"].is_null() {
                return Err(provider_error(format, &value["error"], model));
            }
            let choices = value["choices"]
                .as_array()
                .ok_or(PortError::ProviderError)?;
            let Some(choice) = choices.first() else {
                return Ok(None);
            };
            if choice["finish_reason"].as_str() == Some("content_filter") {
                return Err(PortError::ContentRejected);
            }
            let delta = choice["delta"]
                .as_object()
                .ok_or(PortError::ProviderError)?;
            match delta.get("content") {
                Some(Value::String(text)) => Ok(text_delta(text)),
                None | Some(Value::Null) => Ok(None),
                _ => Err(PortError::ProviderError),
            }
        }
        ChatApiFormat::Anthropic => {
            match value["type"].as_str().ok_or(PortError::ProviderError)? {
                "message_stop" => Ok(Some(ChatEvent::Finished)),
                "error" => Err(provider_error(format, &value["error"], model)),
                "message_delta" if value["delta"]["stop_reason"].as_str() == Some("refusal") => {
                    Err(PortError::ContentRejected)
                }
                "content_block_delta" => {
                    let delta = &value["delta"];
                    if delta["type"].as_str().ok_or(PortError::ProviderError)? == "text_delta" {
                        Ok(text_delta(
                            delta["text"].as_str().ok_or(PortError::ProviderError)?,
                        ))
                    } else {
                        Ok(None)
                    }
                }
                _ => Ok(None),
            }
        }
    }
}

fn text_delta(text: &str) -> Option<ChatEvent> {
    (!text.is_empty()).then(|| ChatEvent::Delta { text: text.into() })
}
