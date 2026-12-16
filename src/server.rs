use crate::config::{AppConfig, MAX_MODELS};
use crate::upstream::{copy_response_headers, Upstream};
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::any;
use axum::Router;
use futures_util::StreamExt;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

const CORS_ORIGIN: HeaderName = HeaderName::from_static("access-control-allow-origin");
const CORS_METHODS: HeaderName = HeaderName::from_static("access-control-allow-methods");
const CORS_HEADERS: HeaderName = HeaderName::from_static("access-control-allow-headers");

#[derive(Clone)]
struct AppState {
    config: Arc<AppConfig>,
    upstream: Upstream,
    inflight: Arc<Semaphore>,
}

pub async fn run(config: AppConfig) -> anyhow::Result<()> {
    config.validate()?;
    let config = Arc::new(config);
    let upstream = Upstream::new(config.clone())?;
    let state = AppState {
        inflight: Arc::new(Semaphore::new(config.max_inflight)),
        config: config.clone(),
        upstream,
    };
    let address = format!("{}:{}", format_host(&config.host), config.port);
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let pid_path = config.pid_file_path();
    if let Some(path) = &pid_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pid_contents = format!(
            "{}\n{}\n",
            std::process::id(),
            config.config_path().unwrap_or_default().display()
        );
        std::fs::write(path, pid_contents)?;
    }
    info!("Index-Translate Proxy is running at http://{address}/v1");
    info!("Upstream API: {}", config.api_base);
    info!("Default model: {}", config.model);
    info!("Request concurrency limit: {}", config.max_inflight);
    info!("Connection limit: {}", config.max_connections);

    let app = Router::new().fallback(any(dispatch)).with_state(state);
    let graceful = GracefulShutdown::new();
    let connection_slots = Arc::new(Semaphore::new(config.max_connections));
    let mut shutdown = pin!(shutdown_signal());
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(connection) => connection,
                    Err(error) => {
                        warn!(%error, "listener accept failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let permit = match connection_slots.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        warn!(%peer, "connection limit reached, closing new connection");
                        drop(stream);
                        continue;
                    }
                };
                let service = TowerToHyperService::new(app.clone().into_service::<hyper::body::Incoming>());
                let mut builder = auto::Builder::new(TokioExecutor::new());
                builder.http1().timer(TokioTimer::new()).header_read_timeout(Some(Duration::from_secs(10)));
                builder.http1().max_headers(100).max_buf_size(64 * 1024);
                builder.http2().max_header_list_size(64 * 1024).max_concurrent_streams(Some(128));
                let io = TokioIo::new(stream);
                let connection = builder.serve_connection_with_upgrades(io, service).into_owned();
                let connection = graceful.watch(connection);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = connection.await {
                        debug!(%peer, %error, "client connection ended with protocol error");
                    }
                });
            }
            _ = shutdown.as_mut() => {
                info!("Shutdown signal received, draining connections");
                break;
            }
        }
    }
    drop(listener);
    if tokio::time::timeout(Duration::from_secs(30), graceful.shutdown())
        .await
        .is_err()
    {
        warn!("graceful shutdown deadline reached");
    }
    if let Some(path) = pid_path {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM listener");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    info!("Shutdown signal received");
}

async fn dispatch(State(state): State<AppState>, request: Request<Body>) -> Response<Body> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if method == Method::OPTIONS {
        let mut response = response(StatusCode::NO_CONTENT, Body::empty());
        response
            .headers_mut()
            .insert("access-control-max-age", HeaderValue::from_static("86400"));
        return add_cors(response);
    }

    if method == Method::GET {
        return match path.as_str() {
            "/" | "/healthz" | "/v1/healthz" => {
                add_cors(text_response("Index-Translate Proxy Ready\n"))
            }
            "/models" | "/v1/models" => add_cors(json_response(StatusCode::OK, models_response())),
            _ => add_cors(error_response(StatusCode::NOT_FOUND, "not found")),
        };
    }

    if method != Method::POST {
        return add_cors(error_response(StatusCode::NOT_FOUND, "not found"));
    }

    let route = if path.ends_with("/chat/completions") {
        "/chat/completions"
    } else if path.ends_with("/responses") {
        "/responses"
    } else if path.ends_with("/completions") {
        "/completions"
    } else {
        return add_cors(error_response(StatusCode::NOT_FOUND, "not found"));
    };

    let permit = match state.inflight.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            let mut response = error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "proxy is at its concurrency limit",
            );
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from_static("1"));
            return add_cors(response);
        }
    };
    handle_post(state, request, route, permit).await
}

async fn handle_post(
    state: AppState,
    request: Request<Body>,
    route: &'static str,
    permit: OwnedSemaphorePermit,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let query = parts
        .uri
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let body_bytes = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        to_bytes(body, state.config.max_request_bytes),
    )
    .await
    {
        Err(_) => {
            return add_cors(error_response(
                StatusCode::REQUEST_TIMEOUT,
                "request body read timed out",
            ));
        }
        Ok(Ok(body)) => body,
        Ok(Err(error)) => {
            let too_large = error
                .to_string()
                .to_ascii_lowercase()
                .contains("length limit");
            let status = if too_large {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return add_cors(error_response(
                status,
                &format!("could not read request body: {error}"),
            ));
        }
    };
    let mut payload = if body_bytes.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                return add_cors(error_response(
                    StatusCode::BAD_REQUEST,
                    "request JSON must be an object",
                ))
            }
            Err(error) => {
                return add_cors(error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("invalid JSON: {error}"),
                ))
            }
        }
    };

    if route == "/responses" || route == "/completions" {
        normalize_legacy_input(&mut payload);
    }
    let object = payload.as_object_mut().expect("object was validated above");
    if object
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        object.insert(
            "model".to_owned(),
            Value::String(state.config.model.clone()),
        );
    }
    if object.get("temperature").is_none_or(Value::is_null) {
        object.insert("temperature".to_owned(), json!(0.0));
    }
    let template = object
        .entry("chat_template_kwargs")
        .or_insert_with(|| json!({}));
    if !template.is_object() {
        *template = json!({});
    }
    template
        .as_object_mut()
        .expect("replaced with object")
        .insert("enable_thinking".to_owned(), json!(false));

    let wants_stream = route == "/chat/completions"
        && payload
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if route == "/chat/completions" {
        if payload.get("messages").is_none() {
            normalize_legacy_input(&mut payload);
        }
        if payload.get("messages").is_none_or(Value::is_null) {
            return add_cors(error_response(
                StatusCode::BAD_REQUEST,
                "no messages/input provided",
            ));
        }
        payload
            .as_object_mut()
            .expect("object")
            .insert("stream".to_owned(), json!(true));
    }

    let upstream_route = route;
    let model = payload
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    info!(route, model = %model, "translation request");
    let upstream_response = match state
        .upstream
        .post_json(upstream_route, &query, payload)
        .await
    {
        Ok(response) => response,
        Err(error) => {
            warn!(route, error = %error, "upstream request failed");
            return add_cors(error_response(StatusCode::BAD_GATEWAY, &error.to_string()));
        }
    };

    if !upstream_response.status().is_success() {
        return forward_error(upstream_response, state.upstream.response_limit()).await;
    }
    if route == "/chat/completions" && wants_stream {
        return forward_stream(
            upstream_response,
            state.upstream.stream_idle_timeout(),
            state.upstream.response_limit(),
            permit,
        );
    }
    if route == "/chat/completions" {
        return aggregate_chat_stream(upstream_response, &state).await;
    }
    forward_body(
        upstream_response,
        state.upstream.stream_idle_timeout(),
        state.upstream.response_limit(),
        permit,
    )
}

fn normalize_legacy_input(payload: &mut Value) {
    let Some(object) = payload.as_object_mut() else {
        return;
    };
    if object.get("messages").is_some_and(|value| !value.is_null()) {
        return;
    }
    if let Some(input) = object.get("input") {
        if let Some(text) = input.as_str() {
            object.insert(
                "messages".to_owned(),
                json!([{"role":"user","content":text}]),
            );
            return;
        }
        if let Some(items) = input.as_array() {
            let texts = items
                .iter()
                .filter_map(|item| {
                    if let Some(text) = item.as_str() {
                        Some(text.to_owned())
                    } else if let Some(object) = item.as_object() {
                        object
                            .get("content")
                            .or_else(|| object.get("text"))
                            .and_then(value_to_text)
                    } else {
                        None
                    }
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>();
            if !texts.is_empty() {
                object.insert(
                    "messages".to_owned(),
                    json!([{"role":"user","content":texts.join("\n")}]),
                );
                return;
            }
        }
    }
    if let Some(prompt) = object.get("prompt") {
        if let Some(text) = prompt.as_str() {
            object.insert(
                "messages".to_owned(),
                json!([{"role":"user","content":text}]),
            );
        } else if let Some(prompts) = prompt.as_array() {
            let text = prompts
                .iter()
                .filter_map(value_to_text)
                .collect::<Vec<_>>()
                .join("\n");
            object.insert(
                "messages".to_owned(),
                json!([{"role":"user","content":text}]),
            );
        }
    }
}

fn value_to_text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned).or_else(|| {
        value.as_object().and_then(|object| {
            object
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    })
}

async fn forward_error(upstream_response: reqwest::Response, limit: usize) -> Response<Body> {
    let status = upstream_response.status();
    let headers = upstream_response.headers().clone();
    let bytes = match bounded_bytes(upstream_response, limit).await {
        Ok(bytes) => bytes,
        Err(error) => return add_cors(error_response(StatusCode::BAD_GATEWAY, &error)),
    };
    let mut output = response(status, Body::from(bytes));
    copy_response_headers(&headers, output.headers_mut());
    add_cors(output)
}

fn forward_body(
    upstream_response: reqwest::Response,
    idle_timeout: Duration,
    max_bytes: usize,
    permit: OwnedSemaphorePermit,
) -> Response<Body> {
    let status = upstream_response.status();
    let headers = upstream_response.headers().clone();
    let source = upstream_response.bytes_stream();
    let timed = futures_util::stream::unfold(
        Some((source, idle_timeout, max_bytes, 0usize, permit)),
        |state| async move {
            let (mut source, idle_timeout, max_bytes, mut received, permit) = state?;
            match tokio::time::timeout(idle_timeout, source.next()).await {
                Ok(Some(item)) => {
                    let item = item
                        .map_err(|error| {
                            std::io::Error::new(
                                std::io::ErrorKind::ConnectionAborted,
                                error.to_string(),
                            )
                        })
                        .and_then(|bytes| {
                            received = received.saturating_add(bytes.len());
                            if received > max_bytes {
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "upstream response exceeded configured limit",
                                ))
                            } else {
                                Ok(bytes)
                            }
                        });
                    if item.is_err() {
                        Some((item, None))
                    } else {
                        Some((
                            item,
                            Some((source, idle_timeout, max_bytes, received, permit)),
                        ))
                    }
                }
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "upstream response idle timeout",
                    )),
                    None,
                )),
            }
        },
    );
    let mut output = response(status, Body::from_stream(timed));
    copy_response_headers(&headers, output.headers_mut());
    add_cors(output)
}

async fn bounded_bytes(response: reqwest::Response, limit: usize) -> Result<Bytes, String> {
    let mut stream = response.bytes_stream();
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| error.to_string())?;
        if output.len().saturating_add(chunk.len()) > limit {
            return Err(format!("upstream response exceeded {limit} bytes"));
        }
        output.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(output))
}

fn forward_stream(
    upstream_response: reqwest::Response,
    idle_timeout: std::time::Duration,
    max_bytes: usize,
    permit: OwnedSemaphorePermit,
) -> Response<Body> {
    let status = upstream_response.status();
    let headers = upstream_response.headers().clone();
    let source = upstream_response.bytes_stream();
    let timed = futures_util::stream::unfold(
        Some((source, idle_timeout, max_bytes, 0usize, permit)),
        |state| async move {
            let (mut source, idle_timeout, max_bytes, mut received, permit) = state?;
            match tokio::time::timeout(idle_timeout, source.next()).await {
                Ok(Some(item)) => {
                    let item = item
                        .map_err(|error| {
                            std::io::Error::new(
                                std::io::ErrorKind::ConnectionAborted,
                                error.to_string(),
                            )
                        })
                        .and_then(|bytes| {
                            received = received.saturating_add(bytes.len());
                            if received > max_bytes {
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    "upstream response exceeded configured limit",
                                ))
                            } else {
                                Ok(bytes)
                            }
                        });
                    if item.is_err() {
                        Some((item, None))
                    } else {
                        Some((
                            item,
                            Some((source, idle_timeout, max_bytes, received, permit)),
                        ))
                    }
                }
                Ok(None) => None,
                Err(_) => Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "upstream stream idle timeout",
                    )),
                    None,
                )),
            }
        },
    );
    let body = Body::from_stream(timed);
    let mut output = response(status, body);
    copy_response_headers(&headers, output.headers_mut());
    if !output.headers().contains_key(header::CACHE_CONTROL) {
        output
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    add_cors(output)
}

async fn aggregate_chat_stream(
    upstream_response: reqwest::Response,
    state: &AppState,
) -> Response<Body> {
    let status = upstream_response.status();
    let mut stream = upstream_response.bytes_stream();
    let mut parser = SseParser::default();
    let mut accumulator = ChatAccumulator::default();
    let mut received_bytes = 0usize;
    'read: loop {
        let item =
            match tokio::time::timeout(state.upstream.stream_idle_timeout(), stream.next()).await {
                Ok(item) => item,
                Err(_) => {
                    return add_cors(error_response(
                        StatusCode::GATEWAY_TIMEOUT,
                        "upstream SSE idle timeout",
                    ))
                }
            };
        let Some(item) = item else { break };
        let bytes = match item {
            Ok(bytes) => bytes,
            Err(error) => {
                return add_cors(error_response(StatusCode::BAD_GATEWAY, &error.to_string()))
            }
        };
        received_bytes = received_bytes.saturating_add(bytes.len());
        if received_bytes > state.upstream.response_limit() {
            return add_cors(error_response(
                StatusCode::BAD_GATEWAY,
                "upstream response exceeded configured limit",
            ));
        }
        for event in parser.push(&bytes) {
            match accumulator.add_event(&event) {
                Ok(true) => break 'read,
                Ok(false) => {}
                Err(error) => return add_cors(error_response(StatusCode::BAD_GATEWAY, &error)),
            }
        }
    }
    for event in parser.finish() {
        match accumulator.add_event(&event) {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => return add_cors(error_response(StatusCode::BAD_GATEWAY, &error)),
        }
    }
    if let Some(error) = accumulator.error {
        return add_cors(error_response(StatusCode::BAD_GATEWAY, &error));
    }
    let output = accumulator.into_value();
    let bytes = match serde_json::to_vec(&output) {
        Ok(bytes) if bytes.len() <= state.config.max_response_bytes => bytes,
        Ok(_) => {
            return add_cors(error_response(
                StatusCode::BAD_GATEWAY,
                "aggregated response exceeded configured limit",
            ))
        }
        Err(error) => return add_cors(error_response(StatusCode::BAD_GATEWAY, &error.to_string())),
    };
    let mut output = response(status, Body::from(bytes));
    output.headers_mut().insert(
        CONTENT_TYPE_HEADER,
        HeaderValue::from_static("application/json"),
    );
    add_cors(output)
}

const CONTENT_TYPE_HEADER: HeaderName = HeaderName::from_static("content-type");

#[derive(Default)]
struct SseParser {
    buffer: Vec<u8>,
    data: Vec<String>,
    events: Vec<String>,
}

impl SseParser {
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        self.consume_lines(false);
        std::mem::take(&mut self.events)
    }

    fn finish(&mut self) -> Vec<String> {
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.consume_line(&line);
        }
        self.emit_event();
        std::mem::take(&mut self.events)
    }

    fn consume_lines(&mut self, final_chunk: bool) {
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line = self.buffer.drain(..=position).collect::<Vec<_>>();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.consume_line(&line);
        }
        if final_chunk && !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.consume_line(&line);
        }
    }

    fn consume_line(&mut self, line: &[u8]) {
        if line.is_empty() {
            self.emit_event();
            return;
        }
        if line.starts_with(b":") {
            return;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            self.data.push(String::new());
            return;
        };
        if let Some(value) = line.strip_prefix("data:") {
            self.data
                .push(value.strip_prefix(' ').unwrap_or(value).to_owned());
        }
    }

    fn emit_event(&mut self) {
        if !self.data.is_empty() {
            self.events.push(self.data.join("\n"));
            self.data.clear();
        }
    }
}

#[derive(Default)]
struct ChoiceAccumulator {
    fields: Map<String, Value>,
    finish_reason: Option<Value>,
}

#[derive(Default)]
struct ChatAccumulator {
    id: Option<Value>,
    model: Option<Value>,
    created: Option<Value>,
    system_fingerprint: Option<Value>,
    usage: Option<Value>,
    choices: BTreeMap<u64, ChoiceAccumulator>,
    error: Option<String>,
    done: bool,
}

impl ChatAccumulator {
    fn add_event(&mut self, data: &str) -> Result<bool, String> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(true);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|error| format!("invalid upstream SSE event: {error}"))?;
        if let Some(error) = value.get("error") {
            self.error = Some(error.to_string());
            return Ok(false);
        }
        if self.id.is_none() {
            if let Some(id) = value.get("id") {
                self.id = Some(id.clone());
            }
        }
        if self.model.is_none() {
            if let Some(model) = value.get("model") {
                self.model = Some(model.clone());
            }
        }
        if self.created.is_none() {
            if let Some(created) = value.get("created") {
                self.created = Some(created.clone());
            }
        }
        if self.system_fingerprint.is_none() {
            if let Some(fingerprint) = value.get("system_fingerprint") {
                self.system_fingerprint = Some(fingerprint.clone());
            }
        }
        if let Some(usage) = value.get("usage") {
            self.usage = Some(usage.clone());
        }
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let index = choice.get("index").and_then(Value::as_u64).unwrap_or(0);
                let target = self.choices.entry(index).or_default();
                if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
                    for (key, value) in delta {
                        merge_delta_field(&mut target.fields, key, value);
                    }
                }
                if let Some(reason) = choice.get("finish_reason").filter(|value| !value.is_null()) {
                    target.finish_reason = Some(reason.clone());
                }
            }
        }
        Ok(false)
    }

    fn into_value(self) -> Value {
        let choices = self
            .choices
            .into_iter()
            .map(|(index, mut choice)| {
                if !choice.fields.contains_key("role") {
                    choice.fields.insert("role".to_owned(), json!("assistant"));
                }
                let mut object = Map::new();
                object.insert("index".to_owned(), json!(index));
                object.insert("message".to_owned(), Value::Object(choice.fields));
                object.insert(
                    "finish_reason".to_owned(),
                    choice.finish_reason.unwrap_or(json!("stop")),
                );
                Value::Object(object)
            })
            .collect::<Vec<_>>();
        let mut value = json!({
            "id": self.id.filter(|value| !value.is_null()).unwrap_or(json!("chatcmpl-proxy")),
            "object": "chat.completion",
            "created": self.created.filter(|value| !value.is_null()).unwrap_or(json!(unix_time())),
            "model": self.model.filter(|value| !value.is_null()).unwrap_or(json!("")),
            "choices": choices,
            "usage": self.usage.unwrap_or(Value::Null)
        });
        if let Some(fingerprint) = self.system_fingerprint.filter(|value| !value.is_null()) {
            value
                .as_object_mut()
                .expect("completion object")
                .insert("system_fingerprint".to_owned(), fingerprint);
        }
        value
    }
}

fn merge_delta_field(fields: &mut Map<String, Value>, key: &str, incoming: &Value) {
    match (fields.get_mut(key), incoming) {
        (Some(Value::String(existing)), Value::String(fragment))
            if key == "content" || key == "refusal" =>
        {
            existing.push_str(fragment)
        }
        (Some(Value::Array(existing)), Value::Array(fragments)) if key == "tool_calls" => {
            merge_tool_calls(existing, fragments)
        }
        (None, value) => {
            fields.insert(key.to_owned(), value.clone());
        }
        (Some(existing), Value::Object(new_fields)) if existing.is_object() => {
            merge_object(existing.as_object_mut().expect("object"), new_fields);
        }
        (Some(_), value) => {
            fields.insert(key.to_owned(), value.clone());
        }
    }
}

fn merge_tool_calls(target: &mut Vec<Value>, fragments: &[Value]) {
    for fragment in fragments {
        let index = fragment
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(target.len() as u64) as usize;
        while target.len() <= index {
            target.push(json!({}));
        }
        let destination = target[index].as_object_mut().expect("tool-call object");
        if let Some(object) = fragment.as_object() {
            merge_object(destination, object);
        }
    }
}

fn merge_object(target: &mut Map<String, Value>, incoming: &Map<String, Value>) {
    for (key, value) in incoming {
        match (target.get_mut(key), value) {
            (Some(Value::String(existing)), Value::String(fragment)) if key == "arguments" => {
                existing.push_str(fragment)
            }
            (Some(Value::Object(existing)), Value::Object(fragment)) => {
                merge_object(existing, fragment)
            }
            (None, value) => {
                target.insert(key.clone(), value.clone());
            }
            (Some(_), value) => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn models_response() -> Value {
    json!({"object":"list","data":MAX_MODELS.iter().map(|model| json!({
        "id":model,"object":"model","created":0,"owned_by":"bilibili"
    })).collect::<Vec<_>>()})
}

fn text_response(text: &str) -> Response<Body> {
    let mut response = response(StatusCode::OK, Body::from(text.to_owned()));
    response.headers_mut().insert(
        CONTENT_TYPE_HEADER,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    let bytes = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = response(status, Body::from(bytes));
    response.headers_mut().insert(
        CONTENT_TYPE_HEADER,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn error_response(status: StatusCode, message: &str) -> Response<Body> {
    json_response(status, json!({"error":message}))
}

fn response(status: StatusCode, body: Body) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(body)
        .expect("valid HTTP response")
}

fn add_cors(mut response: Response<Body>) -> Response<Body> {
    response
        .headers_mut()
        .insert(CORS_ORIGIN, HeaderValue::from_static("*"));
    response
        .headers_mut()
        .insert(CORS_METHODS, HeaderValue::from_static("GET, POST, OPTIONS"));
    response
        .headers_mut()
        .insert(CORS_HEADERS, HeaderValue::from_static("*"));
    response
}

fn format_host(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::{ChatAccumulator, SseParser};
    use serde_json::json;

    #[test]
    fn sse_parser_accepts_every_byte_boundary() {
        let wire = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好🌍\"}}]}\r\n\r\ndata: [DONE]\n\n".as_bytes();
        for split in 0..=wire.len() {
            let mut parser = SseParser::default();
            let mut events = parser.push(&wire[..split]);
            events.extend(parser.push(&wire[split..]));
            events.extend(parser.finish());
            assert_eq!(
                events,
                vec![
                    "{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好🌍\"}}]}".to_owned(),
                    "[DONE]".to_owned()
                ]
            );
        }
    }

    #[test]
    fn chat_accumulator_joins_content_fragments_and_retains_metadata() {
        let mut accumulator = ChatAccumulator::default();
        accumulator.add_event(r#"{"id":"x","model":"m","created":42,"choices":[{"index":0,"delta":{"role":"assistant","content":"你"}}]}"#).unwrap();
        accumulator.add_event(r#"{"choices":[{"index":0,"delta":{"content":"好"},"finish_reason":"stop"}],"usage":{"total_tokens":2}}"#).unwrap();
        let result = accumulator.into_value();
        assert_eq!(result["choices"][0]["message"]["content"], json!("你好"));
        assert_eq!(result["created"], json!(42));
        assert_eq!(result["usage"]["total_tokens"], json!(2));
    }
}
