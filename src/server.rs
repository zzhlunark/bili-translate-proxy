use crate::config::{AppConfig, MAX_MODELS};
use crate::upstream::{copy_response_headers, Upstream};
use axum::body::{Body, Bytes};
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
use std::convert::Infallible;
use std::io::{self, Write};
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

struct BufferBudget {
    limit: usize,
    used: AtomicUsize,
}

impl BufferBudget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    fn reservation(self: &Arc<Self>) -> BufferReservation {
        BufferReservation {
            budget: self.clone(),
            bytes: 0,
        }
    }

    fn reserve(&self, bytes: usize) -> bool {
        let mut used = self.used.load(Ordering::Acquire);
        loop {
            let Some(next) = used.checked_add(bytes).filter(|total| *total <= self.limit) else {
                return false;
            };
            match self
                .used
                .compare_exchange_weak(used, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => used = actual,
            }
        }
    }
}

struct BufferReservation {
    budget: Arc<BufferBudget>,
    bytes: usize,
}

impl BufferReservation {
    fn bytes(&self) -> usize {
        self.bytes
    }

    fn try_grow_to(&mut self, bytes: usize) -> bool {
        let additional = bytes.saturating_sub(self.bytes);
        if additional == 0 {
            return true;
        }
        if !self.budget.reserve(additional) {
            return false;
        }
        self.bytes = bytes;
        true
    }

    fn shrink_to(&mut self, bytes: usize) {
        let next_bytes = self.bytes.min(bytes);
        self.budget
            .used
            .fetch_sub(self.bytes - next_bytes, Ordering::AcqRel);
        self.bytes = next_bytes;
    }
}

impl Drop for BufferReservation {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

const CORS_ORIGIN: HeaderName = HeaderName::from_static("access-control-allow-origin");
const CORS_METHODS: HeaderName = HeaderName::from_static("access-control-allow-methods");
const CORS_HEADERS: HeaderName = HeaderName::from_static("access-control-allow-headers");
const JSON_NODE_ESTIMATE_BYTES: usize = 384;

#[derive(Clone)]
struct AppState {
    config: Arc<AppConfig>,
    upstream: Upstream,
    inflight: Arc<Semaphore>,
    aggregate_slots: Arc<Semaphore>,
    aggregate_budget: Arc<BufferBudget>,
}

pub async fn run(config: AppConfig) -> anyhow::Result<()> {
    config.validate()?;
    let config = Arc::new(config);
    let upstream = Upstream::new(config.clone())?;
    let state = AppState {
        inflight: Arc::new(Semaphore::new(config.max_inflight)),
        aggregate_slots: Arc::new(Semaphore::new(config.max_aggregate_requests)),
        aggregate_budget: Arc::new(BufferBudget::new(config.max_buffer_memory_bytes)),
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
    let (body_bytes, mut request_reservation) = match tokio::time::timeout(
        Duration::from_secs(30),
        read_request_body(
            body,
            state.config.max_request_bytes,
            state.aggregate_budget.clone(),
        ),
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
        Ok(Err(RequestBodyError::TooLarge)) => {
            return add_cors(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds configured limit",
            ));
        }
        Ok(Err(RequestBodyError::Budget)) => {
            return add_cors(retry_later("proxy buffer memory budget is full"));
        }
        Ok(Err(RequestBodyError::Body(error))) => {
            return add_cors(error_response(
                StatusCode::BAD_REQUEST,
                &format!("could not read request body: {error}"),
            ));
        }
    };
    let mut payload = if body_bytes.is_empty() {
        json!({})
    } else {
        let node_estimate =
            json_node_estimate(&body_bytes).saturating_mul(JSON_NODE_ESTIMATE_BYTES);
        if !request_reservation.try_grow_to(
            body_bytes
                .len()
                .saturating_mul(6)
                .saturating_add(node_estimate),
        ) {
            return add_cors(retry_later("proxy buffer memory budget is full"));
        }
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
    drop(body_bytes);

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
    let aggregate_permit = if route == "/chat/completions" && !wants_stream {
        match state.aggregate_slots.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return add_cors(retry_later("proxy is at its aggregation concurrency limit"))
            }
        }
    } else {
        None
    };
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
    drop(request_reservation);

    if !upstream_response.status().is_success() {
        drop(aggregate_permit);
        return forward_error(
            upstream_response,
            state.upstream.response_limit(),
            state.aggregate_budget.clone(),
        )
        .await;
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
        return aggregate_chat_stream(
            upstream_response,
            &state,
            aggregate_permit.expect("non-stream response holds aggregation permit"),
        )
        .await;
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

fn json_node_estimate(bytes: &[u8]) -> usize {
    let mut in_string = false;
    let mut escaped = false;
    let mut nodes = 1usize;
    for byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
        } else if *byte == b'"' {
            in_string = true;
        } else if matches!(*byte, b'[' | b'{' | b',') {
            nodes = nodes.saturating_add(1);
        }
    }
    nodes
}

enum RequestBodyError {
    TooLarge,
    Budget,
    Body(String),
}

async fn read_request_body(
    body: Body,
    limit: usize,
    budget: Arc<BufferBudget>,
) -> Result<(Bytes, BufferReservation), RequestBodyError> {
    let mut stream = body.into_data_stream();
    let mut output = Vec::new();
    let mut reservation = budget.reservation();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| RequestBodyError::Body(error.to_string()))?;
        let next_len = output.len().saturating_add(chunk.len());
        if next_len > limit {
            return Err(RequestBodyError::TooLarge);
        }
        if !reservation.try_grow_to(next_len.saturating_mul(4)) {
            return Err(RequestBodyError::Budget);
        }
        output.extend_from_slice(&chunk);
    }
    Ok((Bytes::from(output), reservation))
}

async fn forward_error(
    upstream_response: reqwest::Response,
    limit: usize,
    budget: Arc<BufferBudget>,
) -> Response<Body> {
    let status = upstream_response.status();
    let headers = upstream_response.headers().clone();
    let (bytes, reservation) = match bounded_bytes(upstream_response, limit, budget).await {
        Ok(result) => result,
        Err(BufferedBodyError::Budget) => {
            return add_cors(retry_later("proxy response buffer budget is full"))
        }
        Err(BufferedBodyError::Upstream(error)) => {
            return add_cors(error_response(StatusCode::BAD_GATEWAY, &error))
        }
    };
    let mut output = response(status, buffered_body(bytes, reservation));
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

async fn bounded_bytes(
    response: reqwest::Response,
    limit: usize,
    budget: Arc<BufferBudget>,
) -> Result<(Bytes, BufferReservation), BufferedBodyError> {
    let mut stream = response.bytes_stream();
    let mut output = Vec::new();
    let mut reservation = budget.reservation();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| BufferedBodyError::Upstream(error.to_string()))?;
        if output.len().saturating_add(chunk.len()) > limit {
            return Err(BufferedBodyError::Upstream(format!(
                "upstream response exceeded {limit} bytes"
            )));
        }
        let next_len = output.len().saturating_add(chunk.len());
        let reserved_bytes = next_len.saturating_mul(4);
        if !reservation.try_grow_to(reserved_bytes) {
            return Err(BufferedBodyError::Budget);
        }
        output.extend_from_slice(&chunk);
    }
    Ok((Bytes::from(output), reservation))
}

enum BufferedBodyError {
    Budget,
    Upstream(String),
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
    aggregate_permit: OwnedSemaphorePermit,
) -> Response<Body> {
    let status = upstream_response.status();
    let mut stream = upstream_response.bytes_stream();
    let mut parser = SseParser::default();
    let mut accumulator = ChatAccumulator::default();
    let mut received_bytes = 0usize;
    let mut reservation = state.aggregate_budget.reservation();
    let mut estimated_json_nodes = 0usize;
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
            Err(error) if error.is_timeout() => {
                return add_cors(error_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    "upstream SSE request timeout",
                ))
            }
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
        if !reservation.try_grow_to(received_bytes.saturating_mul(4)) {
            return add_cors(retry_later("proxy aggregate memory budget is full"));
        }
        for event in parser.push(&bytes) {
            if event != "[DONE]" {
                estimated_json_nodes =
                    estimated_json_nodes.saturating_add(json_node_estimate(event.as_bytes()));
                let estimated_buffers = received_bytes
                    .saturating_mul(6)
                    .saturating_add(estimated_json_nodes.saturating_mul(JSON_NODE_ESTIMATE_BYTES));
                if !reservation.try_grow_to(estimated_buffers) {
                    return add_cors(retry_later("proxy aggregate memory budget is full"));
                }
            }
            match accumulator.add_event(&event) {
                Ok(true) => break 'read,
                Ok(false) => {}
                Err(error) => return add_cors(error_response(StatusCode::BAD_GATEWAY, &error)),
            }
        }
    }
    for event in parser.finish() {
        if event != "[DONE]" {
            estimated_json_nodes =
                estimated_json_nodes.saturating_add(json_node_estimate(event.as_bytes()));
            let estimated_buffers = received_bytes
                .saturating_mul(6)
                .saturating_add(estimated_json_nodes.saturating_mul(JSON_NODE_ESTIMATE_BYTES));
            if !reservation.try_grow_to(estimated_buffers) {
                return add_cors(retry_later("proxy aggregate memory budget is full"));
            }
        }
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
    let mut writer = BudgetedJsonWriter::new(reservation, state.config.max_response_bytes);
    if let Err(error) = serde_json::to_writer(&mut writer, &output) {
        if writer.budget_exhausted {
            return add_cors(retry_later("proxy aggregate memory budget is full"));
        }
        let message = if error.is_io() {
            "aggregated response exceeded configured limit".to_owned()
        } else {
            error.to_string()
        };
        return add_cors(error_response(StatusCode::BAD_GATEWAY, &message));
    }
    let (bytes, reservation) = writer.into_parts();
    let mut output = response(
        status,
        buffered_body_with_permit(bytes, reservation, aggregate_permit),
    );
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
        let mut consumed = 0usize;
        while let Some(offset) = self.buffer[consumed..]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            let line_end = consumed + offset;
            let content_end = if line_end > consumed && self.buffer[line_end - 1] == b'\r' {
                line_end - 1
            } else {
                line_end
            };
            let line = self.buffer[consumed..content_end].to_vec();
            self.consume_line(&line);
            consumed = line_end + 1;
        }
        if final_chunk && consumed < self.buffer.len() {
            let line = self.buffer[consumed..].to_vec();
            self.consume_line(&line);
            consumed = self.buffer.len();
        }
        if consumed > 0 {
            self.buffer.drain(..consumed);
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
        if let Some(fingerprint) = value
            .get("system_fingerprint")
            .filter(|value| !value.is_null())
        {
            self.system_fingerprint = Some(fingerprint.clone());
        }
        if let Some(usage) = value.get("usage").filter(|value| !value.is_null()) {
            self.usage = Some(usage.clone());
        }
        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                let index = choice.get("index").and_then(Value::as_u64).unwrap_or(0);
                let target = self.choices.entry(index).or_default();
                if let Some(delta) = choice.get("delta").and_then(Value::as_object) {
                    for (key, value) in delta {
                        merge_delta_field(&mut target.fields, key, value)?;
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
                if let Some(Value::Array(tool_calls)) = choice.fields.get_mut("tool_calls") {
                    tool_calls.sort_by_key(|tool_call| {
                        tool_call.get("index").and_then(Value::as_u64).unwrap_or(0)
                    });
                    for tool_call in tool_calls {
                        if let Some(tool_call) = tool_call.as_object_mut() {
                            tool_call.shift_remove("index");
                        }
                    }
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

fn retry_later(message: &str) -> Response<Body> {
    let mut response = error_response(StatusCode::SERVICE_UNAVAILABLE, message);
    response
        .headers_mut()
        .insert("retry-after", HeaderValue::from_static("1"));
    response
}

fn buffered_body(bytes: Bytes, reservation: BufferReservation) -> Body {
    let stream = futures_util::stream::unfold(
        (Some(bytes), Some(reservation)),
        |(bytes, reservation)| async move {
            bytes.map(|bytes| (Ok::<Bytes, Infallible>(bytes), (None, reservation)))
        },
    );
    Body::from_stream(stream)
}

fn buffered_body_with_permit(
    bytes: Vec<u8>,
    reservation: BufferReservation,
    aggregate_permit: OwnedSemaphorePermit,
) -> Body {
    let stream = futures_util::stream::unfold(
        (
            Some(Bytes::from(bytes)),
            Some((reservation, aggregate_permit)),
        ),
        |(bytes, resources)| async move {
            bytes.map(|bytes| (Ok::<Bytes, Infallible>(bytes), (None, resources)))
        },
    );
    Body::from_stream(stream)
}

struct BudgetedJsonWriter {
    bytes: Vec<u8>,
    reservation: BufferReservation,
    base_reserved_bytes: usize,
    max_bytes: usize,
    budget_exhausted: bool,
}

impl BudgetedJsonWriter {
    fn new(reservation: BufferReservation, max_bytes: usize) -> Self {
        let base_reserved_bytes = reservation.bytes();
        Self {
            bytes: Vec::new(),
            reservation,
            base_reserved_bytes,
            max_bytes,
            budget_exhausted: false,
        }
    }

    fn into_parts(self) -> (Vec<u8>, BufferReservation) {
        let mut reservation = self.reservation;
        reservation.shrink_to(
            self.base_reserved_bytes
                .saturating_add(self.bytes.capacity()),
        );
        (self.bytes, reservation)
    }
}

impl Write for BudgetedJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let next_length = self.bytes.len().saturating_add(bytes.len());
        if next_length > self.max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "aggregated response exceeded configured limit",
            ));
        }
        if next_length > self.bytes.capacity() {
            let next_capacity = next_length
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.max_bytes);
            let accounted_capacity = next_capacity.saturating_mul(2);
            if !self
                .reservation
                .try_grow_to(self.base_reserved_bytes.saturating_add(accounted_capacity))
            {
                self.budget_exhausted = true;
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "proxy aggregate memory budget is full",
                ));
            }
            if let Err(error) = self
                .bytes
                .try_reserve_exact(next_capacity.saturating_sub(self.bytes.len()))
            {
                self.budget_exhausted = true;
                return Err(io::Error::new(io::ErrorKind::OutOfMemory, error));
            }
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn merge_delta_field(
    fields: &mut Map<String, Value>,
    key: &str,
    incoming: &Value,
) -> Result<(), String> {
    if key == "tool_calls" {
        if incoming.is_null() {
            return Ok(());
        }
        let fragments = incoming
            .as_array()
            .ok_or_else(|| "upstream tool_calls must be an array".to_owned())?;
        let target = fields.entry(key).or_insert_with(|| json!([]));
        let target = target
            .as_array_mut()
            .ok_or_else(|| "upstream tool_calls must be an array".to_owned())?;
        merge_tool_calls(target, fragments)?;
        return Ok(());
    }
    match (fields.get_mut(key), incoming) {
        (Some(Value::String(existing)), Value::String(fragment))
            if key == "content" || key == "refusal" =>
        {
            existing.push_str(fragment)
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
    Ok(())
}

fn merge_tool_calls(target: &mut Vec<Value>, fragments: &[Value]) -> Result<(), String> {
    for fragment in fragments {
        let object = fragment
            .as_object()
            .ok_or_else(|| "upstream tool-call fragment must be an object".to_owned())?;
        let index = fragment
            .get("index")
            .ok_or_else(|| "upstream tool-call fragment is missing index".to_owned())?
            .as_u64()
            .ok_or_else(|| "upstream tool-call index must be a nonnegative integer".to_owned())?;
        let position = match target
            .iter()
            .position(|call| call.get("index").and_then(Value::as_u64) == Some(index))
        {
            Some(position) => position,
            None => {
                target.push(json!({"index": index}));
                target.len() - 1
            }
        };
        let destination = target[position]
            .as_object_mut()
            .ok_or_else(|| "upstream tool-call fragment must be an object".to_owned())?;
        merge_object(destination, object);
        if let Some(function) = destination.get("function") {
            if !function.is_object() {
                return Err("upstream tool-call function must be an object".to_owned());
            }
        }
    }
    Ok(())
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
    use super::{
        dispatch, json_node_estimate, AppConfig, AppState, BudgetedJsonWriter, BufferBudget,
        ChatAccumulator, SseParser, Upstream,
    };
    use crate::config::ProxyMode;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use std::io::Write;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;

    enum MockReply {
        Fixed {
            content_type: &'static str,
            body: &'static [u8],
        },
        Idle(Duration),
        RepeatingDelta {
            interval: Duration,
            chunks: usize,
            send_done: bool,
        },
    }

    async fn start_mock_upstream(reply: MockReply) -> (String, oneshot::Receiver<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (request_sender, request_receiver) = oneshot::channel();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request_body = read_request_body(&mut stream).await;
            let _ = request_sender.send(request_body);

            match reply {
                MockReply::Fixed { content_type, body } => {
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len(),
                    );
                    stream.write_all(headers.as_bytes()).await.unwrap();
                    stream.write_all(body).await.unwrap();
                }
                MockReply::Idle(duration) => {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    tokio::time::sleep(duration).await;
                }
                MockReply::RepeatingDelta {
                    interval,
                    chunks,
                    send_done,
                } => {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                    let event = br#"{"choices":[{"index":0,"delta":{"content":"repeat."}}]}"#;
                    for _ in 0..chunks {
                        let mut chunk = b"data: ".to_vec();
                        chunk.extend_from_slice(event);
                        chunk.extend_from_slice(b"\n\n");
                        let header = format!("{:X}\r\n", chunk.len());
                        if stream.write_all(header.as_bytes()).await.is_err()
                            || stream.write_all(&chunk).await.is_err()
                            || stream.write_all(b"\r\n").await.is_err()
                        {
                            break;
                        }
                        tokio::time::sleep(interval).await;
                    }
                    if send_done {
                        let chunk = b"data: [DONE]\n\n";
                        let header = format!("{:X}\r\n", chunk.len());
                        if stream.write_all(header.as_bytes()).await.is_ok()
                            && stream.write_all(chunk).await.is_ok()
                        {
                            let _ = stream.write_all(b"\r\n").await;
                        }
                    }
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                }
            }
        });

        (format!("http://{address}/v1"), request_receiver)
    }

    async fn read_request_body(stream: &mut TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            let length = stream.read(&mut chunk).await.unwrap();
            assert_ne!(
                length, 0,
                "mock upstream received an incomplete HTTP request"
            );
            request.extend_from_slice(&chunk[..length]);

            let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..headers_end]);
            let body_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .expect("reqwest JSON request has a content length");
            let body_start = headers_end + 4;
            if request.len() >= body_start + body_length {
                return request[body_start..body_start + body_length].to_vec();
            }
        }
    }

    fn test_state(
        api_base: String,
        upstream_timeout_secs: u64,
        stream_idle_timeout_secs: u64,
    ) -> AppState {
        let config = Arc::new(AppConfig {
            api_base,
            proxy_mode: ProxyMode::DirectOnly,
            max_inflight: 1,
            max_aggregate_requests: 1,
            max_buffer_memory_bytes: 1024 * 1024,
            upstream_timeout_secs,
            stream_idle_timeout_secs,
            ..AppConfig::default()
        });
        AppState {
            inflight: Arc::new(tokio::sync::Semaphore::new(config.max_inflight)),
            aggregate_slots: Arc::new(tokio::sync::Semaphore::new(config.max_aggregate_requests)),
            aggregate_budget: Arc::new(BufferBudget::new(config.max_buffer_memory_bytes)),
            upstream: Upstream::new(config.clone()).unwrap(),
            config,
        }
    }

    async fn dispatch_post(
        state: AppState,
        route: &str,
        body: &'static str,
    ) -> axum::response::Response<Body> {
        let request = Request::builder()
            .method("POST")
            .uri(format!("http://localhost/v1{route}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        dispatch(axum::extract::State(state), request).await
    }

    #[tokio::test]
    async fn dispatch_preserves_chat_request_key_order_through_upstream_http() {
        let (api_base, captured_body) = start_mock_upstream(MockReply::Fixed {
            content_type: "text/event-stream",
            body: b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        })
        .await;
        let state = test_state(api_base, 10, 2);
        let request = r#"{"model":"m","messages":[{"content":"translate","role":"user","metadata":{"z":1,"a":2}}],"response_format":{"json_schema":{"schema":{"properties":{"line":{"type":"string"},"position":{"type":"integer"}},"type":"object"},"name":"translations","strict":true},"type":"json_schema"},"stream":false,"temperature":0,"chat_template_kwargs":{"custom_option":1,"enable_thinking":true}}"#;
        let response = dispatch_post(state, "/chat/completions", request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = to_bytes(response.into_body(), 1024).await.unwrap();
        let value: Value = serde_json::from_slice(&response_body).unwrap();
        assert_eq!(value["choices"][0]["message"]["content"], "ok");

        let captured = String::from_utf8(captured_body.await.unwrap()).unwrap();
        assert_eq!(
            captured,
            r#"{"model":"m","messages":[{"content":"translate","role":"user","metadata":{"z":1,"a":2}}],"response_format":{"json_schema":{"schema":{"properties":{"line":{"type":"string"},"position":{"type":"integer"}},"type":"object"},"name":"translations","strict":true},"type":"json_schema"},"stream":true,"temperature":0,"chat_template_kwargs":{"custom_option":1,"enable_thinking":false}}"#
        );
    }

    #[tokio::test]
    async fn dispatch_preserves_existing_responses_and_completions_fields() {
        for (route, request) in [
            (
                "/responses",
                r#"{"model":"m","input":"translate","response_format":{"json_schema":{"schema":{"properties":{"line":{"type":"string"},"position":{"type":"integer"}},"type":"object"},"name":"translations","strict":true},"type":"json_schema"},"temperature":0,"chat_template_kwargs":{"custom_option":1,"enable_thinking":true}}"#,
            ),
            (
                "/completions",
                r#"{"model":"m","prompt":"translate","response_format":{"json_schema":{"schema":{"properties":{"line":{"type":"string"},"position":{"type":"integer"}},"type":"object"},"name":"translations","strict":true},"type":"json_schema"},"temperature":0,"chat_template_kwargs":{"custom_option":1,"enable_thinking":true}}"#,
            ),
        ] {
            let (api_base, captured_body) = start_mock_upstream(MockReply::Fixed {
                content_type: "application/json",
                body: br#"{"ok":true}"#,
            })
            .await;
            let response = dispatch_post(test_state(api_base, 10, 2), route, request).await;
            assert_eq!(response.status(), StatusCode::OK, "{route}");
            assert_eq!(
                &to_bytes(response.into_body(), 1024).await.unwrap()[..],
                br#"{"ok":true}"#
            );

            let captured = String::from_utf8(captured_body.await.unwrap()).unwrap();
            let expected = match route {
                "/responses" => {
                    r#"{"model":"m","input":"translate","response_format":{"json_schema":{"schema":{"properties":{"line":{"type":"string"},"position":{"type":"integer"}},"type":"object"},"name":"translations","strict":true},"type":"json_schema"},"temperature":0,"chat_template_kwargs":{"custom_option":1,"enable_thinking":false},"messages":[{"role":"user","content":"translate"}]}"#
                }
                "/completions" => {
                    r#"{"model":"m","prompt":"translate","response_format":{"json_schema":{"schema":{"properties":{"line":{"type":"string"},"position":{"type":"integer"}},"type":"object"},"name":"translations","strict":true},"type":"json_schema"},"temperature":0,"chat_template_kwargs":{"custom_option":1,"enable_thinking":false},"messages":[{"role":"user","content":"translate"}]}"#
                }
                _ => unreachable!(),
            };
            assert_eq!(captured, expected, "{route}");
        }
    }

    #[tokio::test]
    async fn dispatch_appends_default_request_fields_after_existing_fields() {
        let (api_base, captured_body) = start_mock_upstream(MockReply::Fixed {
            content_type: "text/event-stream",
            body: b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
        })
        .await;
        let request = r#"{"messages":[{"role":"user","content":"translate"}],"stream":false}"#;
        let response =
            dispatch_post(test_state(api_base, 10, 2), "/chat/completions", request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = to_bytes(response.into_body(), 1024).await.unwrap();

        assert_eq!(
            String::from_utf8(captured_body.await.unwrap()).unwrap(),
            r#"{"messages":[{"role":"user","content":"translate"}],"stream":true,"model":"Index-Translate-35B-A3B","temperature":0.0,"chat_template_kwargs":{"enable_thinking":false}}"#
        );
    }

    #[tokio::test]
    async fn aggregation_returns_504_after_an_idle_upstream_and_releases_resources() {
        let (api_base, captured_body) =
            start_mock_upstream(MockReply::Idle(Duration::from_secs(2))).await;
        let state = test_state(api_base, 10, 1);
        let inflight = state.inflight.clone();
        let aggregate_slots = state.aggregate_slots.clone();
        let aggregate_budget = state.aggregate_budget.clone();

        let response = dispatch_post(
            state,
            "/chat/completions",
            r#"{"model":"m","messages":[{"role":"user","content":"translate"}],"stream":false}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("upstream SSE idle timeout"));
        let _ = captured_body.await.unwrap();
        assert_eq!(inflight.available_permits(), 1);
        assert_eq!(aggregate_slots.available_permits(), 1);
        assert_eq!(
            aggregate_budget
                .used
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[tokio::test]
    async fn aggregation_returns_504_for_a_slow_repeating_upstream_and_releases_resources() {
        let (api_base, captured_body) = start_mock_upstream(MockReply::RepeatingDelta {
            interval: Duration::from_millis(100),
            chunks: 30,
            send_done: false,
        })
        .await;
        let state = test_state(api_base, 1, 3);
        let inflight = state.inflight.clone();
        let aggregate_slots = state.aggregate_slots.clone();
        let aggregate_budget = state.aggregate_budget.clone();

        let response = dispatch_post(
            state,
            "/chat/completions",
            r#"{"model":"m","messages":[{"role":"user","content":"translate"}],"stream":false}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("upstream SSE request timeout"));
        let _ = captured_body.await.unwrap();
        assert_eq!(inflight.available_permits(), 1);
        assert_eq!(aggregate_slots.available_permits(), 1);
        assert_eq!(
            aggregate_budget
                .used
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[tokio::test]
    async fn aggregation_keeps_repeated_delta_text_until_done() {
        let (api_base, captured_body) = start_mock_upstream(MockReply::RepeatingDelta {
            interval: Duration::from_millis(5),
            chunks: 3,
            send_done: true,
        })
        .await;
        let state = test_state(api_base, 10, 2);
        let inflight = state.inflight.clone();
        let aggregate_slots = state.aggregate_slots.clone();
        let aggregate_budget = state.aggregate_budget.clone();

        let response = dispatch_post(
            state,
            "/chat/completions",
            r#"{"model":"m","messages":[{"role":"user","content":"translate"}],"stream":false}"#,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value["choices"][0]["message"]["content"],
            "repeat.repeat.repeat."
        );
        let _ = captured_body.await.unwrap();
        assert_eq!(inflight.available_permits(), 1);
        assert_eq!(aggregate_slots.available_permits(), 1);
        assert_eq!(
            aggregate_budget
                .used
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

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

    #[test]
    fn chat_accumulator_uses_last_non_null_system_fingerprint() {
        let mut accumulator = ChatAccumulator::default();
        accumulator
            .add_event(r#"{"system_fingerprint":"first"}"#)
            .unwrap();
        accumulator
            .add_event(r#"{"system_fingerprint":null}"#)
            .unwrap();
        accumulator
            .add_event(r#"{"system_fingerprint":"last"}"#)
            .unwrap();
        assert_eq!(
            accumulator.into_value()["system_fingerprint"],
            json!("last")
        );
    }

    #[test]
    fn tool_call_fragments_support_sparse_indices_without_padding() {
        let mut accumulator = ChatAccumulator::default();
        let first = json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 7,
                        "id": "call-7",
                        "type": "function",
                        "function": {
                            "name": "lookup",
                            "arguments": "{\"q\":\""
                        }
                    }]
                }
            }]
        })
        .to_string();
        accumulator.add_event(&first).unwrap();
        accumulator
            .add_event(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":7,"function":{"arguments":"rust"}}]}}]}"#,
            )
            .unwrap();
        let result = accumulator.into_value();
        assert_eq!(
            result["choices"][0]["message"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            result["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            json!("{\"q\":\"rust")
        );
        assert_eq!(
            result["choices"][0]["message"]["tool_calls"][0]["index"],
            Value::Null
        );
    }

    #[test]
    fn tool_calls_accept_large_sparse_indices_without_padding() {
        let mut accumulator = ChatAccumulator::default();
        accumulator
            .add_event(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":4294967296,"function":{"arguments":"{}"}}]}}]}"#,
            )
            .unwrap();
        let result = accumulator.into_value();
        assert_eq!(
            result["choices"][0]["message"]["tool_calls"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            result["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            json!("{}")
        );
    }

    #[test]
    fn tool_call_fragments_require_indices() {
        let mut accumulator = ChatAccumulator::default();
        let error = accumulator
            .add_event(
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"function":{"arguments":"{}"}}]}}]}"#,
            )
            .unwrap_err();
        assert!(error.contains("missing index"));
    }

    #[test]
    fn budgeted_json_writer_reserves_before_allocating_output() {
        let budget = Arc::new(BufferBudget::new(100));
        let mut writer = BudgetedJsonWriter::new(budget.reservation(), 64);
        writer
            .write_all(b"0123456789abcdef0123456789abcdef")
            .unwrap();
        assert!(writer.write_all(&[b'x'; 30]).is_err());
        assert!(writer.budget_exhausted);
    }

    #[test]
    fn buffer_budget_releases_reservations() {
        let budget = Arc::new(BufferBudget::new(16));
        let mut first = budget.reservation();
        assert!(first.try_grow_to(12));
        assert!(!budget.reservation().try_grow_to(8));
        drop(first);
        assert!(budget.reservation().try_grow_to(16));
    }

    #[test]
    fn json_node_estimate_ignores_structure_marks_inside_strings() {
        assert_eq!(json_node_estimate(br#"{"text":"{,[,},]"}"#), 2);
    }

    #[test]
    fn json_node_estimate_tracks_nested_values_and_escaped_quotes() {
        assert_eq!(
            json_node_estimate(br#"{"text":"\"{,\"","values":[0,1]}"#),
            5
        );
    }

    #[test]
    fn buffer_budget_rejects_concurrent_reservations_over_limit() {
        let budget = Arc::new(BufferBudget::new(16));
        let mut first = budget.reservation();
        let mut second = budget.reservation();
        assert!(first.try_grow_to(10));
        assert!(second.try_grow_to(6));
        assert!(!second.try_grow_to(7));
        drop(first);
        assert!(second.try_grow_to(16));
    }

    #[test]
    fn shrinking_reservation_releases_unused_capacity() {
        let budget = Arc::new(BufferBudget::new(32));
        let mut reservation = budget.reservation();
        assert!(reservation.try_grow_to(24));
        reservation.shrink_to(12);
        let mut other = budget.reservation();
        assert!(other.try_grow_to(20));
        drop(other);
        assert!(reservation.try_grow_to(32));
    }
}
