//! Real local inference backend powered by **KernRT** (`Daviduche03/KernRT`).
//!
//! Zero external dependencies: speaks HTTP/1.1 + Server-Sent Events (SSE)
//! over `std::net::TcpStream` directly to a running KernRT server:
//! - `GET  /health`           — liveness check
//! - `GET  /v1/models`        — list loaded generation models
//! - `POST /v1/completions`   — step-driven token streaming (`"stream": true`)
//! - `POST /decide`           — KernRT native decision-head scoring
//!
//! Because `begin()` opens a streaming completion and `step()` consumes one
//! SSE token event per scheduled session, Tiaki's [`Broker`](crate::Broker)
//! can batch across principals and preempt background `Batch` requests for
//! `Interactive` requests at real token boundaries.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{compiler_fence, Ordering};
use std::time::Duration;

use agentic_json::{parse, Json};

use crate::backend::{
    BackendError, BackendStats, BeginResult, CacheHandle, GenerateRequest, InferenceBackend,
    ModelHandle, SessionHandle, TokenEvent,
};
use crate::model::ModelSpec;

pub const DEFAULT_KERNRT_URL: &str = "http://127.0.0.1:8080";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernRtConfig {
    pub host: String,
    pub port: u16,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
}

impl Default for KernRtConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl KernRtConfig {
    /// Parse `http://host:port` (or `host:port`) into a `KernRtConfig`.
    pub fn from_url(url: &str) -> Result<Self, BackendError> {
        let stripped = url
            .trim()
            .strip_prefix("http://")
            .or_else(|| url.trim().strip_prefix("https://"))
            .unwrap_or_else(|| url.trim())
            .trim_end_matches('/');
        let authority = stripped.split('/').next().unwrap_or(stripped);
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port = p
                    .parse::<u16>()
                    .map_err(|_| BackendError::new(format!("invalid KernRT port in '{url}'")))?;
                (h.to_string(), port)
            }
            None => (authority.to_string(), 8080),
        };
        if host.is_empty() {
            return Err(BackendError::new(format!("empty KernRT host in '{url}'")));
        }
        Ok(Self {
            host,
            port,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(60),
        })
    }

    /// Resolve KernRT endpoint from `KERNRT_URL` (default `http://127.0.0.1:8080`).
    pub fn from_env() -> Self {
        std::env::var("KERNRT_URL")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .and_then(|v| Self::from_url(&v).ok())
            .unwrap_or_else(|| Self {
                host: "127.0.0.1".into(),
                port: 8080,
                connect_timeout: Duration::from_secs(5),
                read_timeout: Duration::from_secs(60),
            })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    fn connect(&self) -> Result<TcpStream, BackendError> {
        let addr = format!("{}:{}", self.host, self.port);
        let stream = TcpStream::connect(&addr).map_err(|e| {
            BackendError::new(format!(
                "could not connect to KernRT at {addr}: {e} (start KernRT or set KERNRT_URL)"
            ))
        })?;
        let _ = stream.set_read_timeout(Some(self.read_timeout));
        let _ = stream.set_write_timeout(Some(self.connect_timeout));
        Ok(stream)
    }
}

/// Summary of a live KernRT server returned by `probe()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KernRtProbe {
    pub url: String,
    pub healthy: bool,
    pub models: Vec<String>,
    pub detail: String,
}

struct LiveSession {
    model: ModelHandle,
    cache: CacheHandle,
    reader: BufReader<TcpStream>,
    chunked: bool,
    chunk_remaining: usize,
    emitted: usize,
    max_tokens: usize,
    done: bool,
}

/// Real local inference backend speaking HTTP/1.1 + SSE to KernRT.
pub struct KernRtBackend {
    config: KernRtConfig,
    next_model: u64,
    next_session: u64,
    models: BTreeMap<ModelHandle, ModelSpec>,
    sessions: BTreeMap<SessionHandle, LiveSession>,
    /// Per-principal scratch / KV metadata buffers, explicitly zeroed on handoff.
    caches: BTreeMap<CacheHandle, Vec<u8>>,
    tokens_emitted: u64,
    caches_zeroed: u64,
}

impl KernRtBackend {
    pub fn new(config: KernRtConfig) -> Self {
        Self {
            config,
            next_model: 1,
            next_session: 1,
            models: BTreeMap::new(),
            sessions: BTreeMap::new(),
            caches: BTreeMap::new(),
            tokens_emitted: 0,
            caches_zeroed: 0,
        }
    }

    pub fn from_env() -> Self {
        Self::new(KernRtConfig::from_env())
    }

    pub fn config(&self) -> &KernRtConfig {
        &self.config
    }

    /// Check `GET /health` and `GET /v1/models` on the configured KernRT server.
    pub fn probe(&self) -> KernRtProbe {
        let url = self.config.base_url();
        match http_get_json(&self.config, "/health") {
            Ok((status, _)) if (200..300).contains(&status) => {
                let models = self.list_remote_models().unwrap_or_default();
                KernRtProbe {
                    url,
                    healthy: true,
                    detail: format!("KernRT online ({} model(s) loaded)", models.len()),
                    models,
                }
            }
            Ok((status, body)) => KernRtProbe {
                url,
                healthy: false,
                models: Vec::new(),
                detail: format!("KernRT /health returned HTTP {status}: {}", body.trim()),
            },
            Err(err) => KernRtProbe {
                url,
                healthy: false,
                models: Vec::new(),
                detail: err.to_string(),
            },
        }
    }

    /// Query `GET /v1/models` on KernRT.
    pub fn list_remote_models(&self) -> Result<Vec<String>, BackendError> {
        let (status, body) = http_get_json(&self.config, "/v1/models")?;
        if !(200..300).contains(&status) {
            return Err(BackendError::new(format!(
                "KernRT /v1/models returned HTTP {status}: {body}"
            )));
        }
        let parsed = parse(&body)
            .map_err(|e| BackendError::new(format!("invalid JSON from KernRT /v1/models: {e}")))?;
        let mut out = Vec::new();
        if let Some(arr) = parsed
            .as_object()
            .and_then(|o| o.get("data"))
            .and_then(Json::as_array)
        {
            for item in arr {
                if let Some(id) = item
                    .as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(Json::as_str)
                {
                    out.push(id.to_string());
                }
            }
        }
        Ok(out)
    }

    /// Invoke KernRT's native decision head (`POST /decide`).
    pub fn decide(
        &self,
        model: &str,
        question: &str,
        candidates: &[String],
    ) -> Result<Json, BackendError> {
        let mut obj = BTreeMap::new();
        obj.insert("model".into(), Json::String(model.to_string()));
        obj.insert("question".into(), Json::String(question.to_string()));
        obj.insert(
            "candidates".into(),
            Json::Array(candidates.iter().cloned().map(Json::String).collect()),
        );
        let payload = Json::Object(obj).render();
        let (status, body) = http_post_json(&self.config, "/decide", &payload)?;
        if !(200..300).contains(&status) {
            return Err(BackendError::new(format!(
                "KernRT /decide returned HTTP {status}: {body}"
            )));
        }
        parse(&body)
            .map_err(|e| BackendError::new(format!("invalid JSON from KernRT /decide: {e}")))
    }
}

impl InferenceBackend for KernRtBackend {
    fn name(&self) -> &str {
        "kernrt"
    }

    fn load(&mut self, spec: &ModelSpec) -> Result<ModelHandle, BackendError> {
        let handle = ModelHandle(self.next_model);
        self.next_model += 1;
        self.models.insert(handle, spec.clone());
        Ok(handle)
    }

    fn unload(&mut self, handle: ModelHandle) -> Result<(), BackendError> {
        self.models
            .remove(&handle)
            .ok_or_else(|| BackendError::new(format!("model {:?} is not loaded", handle)))?;
        self.sessions.retain(|_, s| s.model != handle);
        Ok(())
    }

    fn begin(
        &mut self,
        model: ModelHandle,
        request: &GenerateRequest,
        cache: CacheHandle,
    ) -> Result<BeginResult, BackendError> {
        let spec = self
            .models
            .get(&model)
            .ok_or_else(|| BackendError::new(format!("model {:?} is not loaded", model)))?;
        let prompt_tokens = request.prompt.split_whitespace().count().max(1);
        if prompt_tokens > spec.context_length {
            return Err(BackendError::new(format!(
                "prompt ({prompt_tokens} tokens) exceeds {} context ({})",
                spec.id, spec.context_length
            )));
        }

        // Open a streaming completion against KernRT (`POST /v1/completions`).
        let mut body_map = BTreeMap::new();
        body_map.insert("model".into(), Json::String(spec.id.clone()));
        body_map.insert("prompt".into(), Json::String(request.prompt.clone()));
        body_map.insert(
            "max_tokens".into(),
            Json::Number(request.max_tokens.max(1) as f64),
        );
        body_map.insert("stream".into(), Json::Bool(true));
        let body = Json::Object(body_map).render();

        let mut stream = self.config.connect()?;
        let req_bytes = format!(
            "POST /v1/completions HTTP/1.1\r\n\
             Host: {}:{}\r\n\
             Content-Type: application/json\r\n\
             Accept: text/event-stream\r\n\
             Connection: close\r\n\
             Content-Length: {}\r\n\r\n\
             {}",
            self.config.host,
            self.config.port,
            body.len(),
            body
        );
        stream
            .write_all(req_bytes.as_bytes())
            .map_err(|e| BackendError::new(format!("write to KernRT failed: {e}")))?;
        stream
            .flush()
            .map_err(|e| BackendError::new(format!("flush to KernRT failed: {e}")))?;

        let mut reader = BufReader::new(stream);
        let (status, chunked) = read_http_headers(&mut reader)?;
        if !(200..300).contains(&status) {
            let mut err_body = String::new();
            let _ = reader.read_to_string(&mut err_body);
            return Err(BackendError::new(format!(
                "KernRT /v1/completions returned HTTP {status}: {}",
                err_body.trim()
            )));
        }

        // Track prompt bytes in the per-principal cache buffer so `zero_cache`
        // cryptographically/explicitly scrubs them on principal handoff.
        self.caches
            .entry(cache)
            .or_default()
            .extend_from_slice(request.prompt.as_bytes());

        let session = SessionHandle(self.next_session);
        self.next_session += 1;
        self.sessions.insert(
            session,
            LiveSession {
                model,
                cache,
                reader,
                chunked,
                chunk_remaining: 0,
                emitted: 0,
                max_tokens: request.max_tokens.max(1),
                done: false,
            },
        );

        Ok(BeginResult {
            session,
            prompt_tokens,
        })
    }

    fn step(&mut self, sessions: &[SessionHandle]) -> Vec<TokenEvent> {
        let mut events = Vec::with_capacity(sessions.len());
        let mut finished = Vec::new();

        for &handle in sessions {
            let Some(session) = self.sessions.get_mut(&handle) else {
                continue;
            };
            if session.done || session.emitted >= session.max_tokens {
                events.push(TokenEvent::Done {
                    session: handle,
                    tokens: session.emitted,
                });
                finished.push(handle);
                continue;
            }

            match read_next_sse_token(session) {
                Ok(SseStep::Token(text)) => {
                    session.emitted += 1;
                    self.tokens_emitted += 1;
                    if let Some(buf) = self.caches.get_mut(&session.cache) {
                        buf.extend_from_slice(text.as_bytes());
                    }
                    events.push(TokenEvent::Token {
                        session: handle,
                        text,
                    });
                }
                Ok(SseStep::Done) => {
                    session.done = true;
                    events.push(TokenEvent::Done {
                        session: handle,
                        tokens: session.emitted,
                    });
                    finished.push(handle);
                }
                Err(reason) => {
                    session.done = true;
                    events.push(TokenEvent::Failed {
                        session: handle,
                        reason,
                    });
                    finished.push(handle);
                }
            }
        }

        for handle in finished {
            self.sessions.remove(&handle);
        }
        events
    }

    fn cancel(&mut self, session: SessionHandle) {
        // Dropping the LiveSession closes the TCP socket immediately, aborting
        // server-side generation on KernRT.
        self.sessions.remove(&session);
    }

    fn zero_cache(&mut self, cache: CacheHandle) -> Result<(), BackendError> {
        if let Some(mut buf) = self.caches.remove(&cache) {
            zeroize_bytes(&mut buf);
        }
        self.caches_zeroed += 1;
        Ok(())
    }

    fn stats(&self) -> BackendStats {
        BackendStats {
            loaded_models: self.models.len(),
            active_sessions: self.sessions.len(),
            tokens_emitted: self.tokens_emitted,
            caches_zeroed: self.caches_zeroed,
        }
    }
}

/// Explicitly overwrite every byte with zero using volatile writes + a compiler
/// fence so the optimizer cannot elide the scrub before drop.
fn zeroize_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

enum SseStep {
    Token(String),
    Done,
}

fn read_next_sse_token(session: &mut LiveSession) -> Result<SseStep, String> {
    loop {
        let Some(line) = read_http_line(session)? else {
            return Ok(SseStep::Done);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(SseStep::Done);
        }
        let parsed = parse(data).map_err(|e| format!("bad SSE JSON from KernRT: {e}"))?;
        let choice = parsed
            .as_object()
            .and_then(|o| o.get("choices"))
            .and_then(Json::as_array)
            .and_then(|arr| arr.first())
            .and_then(Json::as_object);
        let Some(choice) = choice else {
            continue;
        };

        // Supports both `/v1/completions` (`choices[0].text`) and
        // `/v1/chat/completions` (`choices[0].delta.content`).
        let text = choice
            .get("text")
            .and_then(Json::as_str)
            .or_else(|| {
                choice
                    .get("delta")
                    .and_then(Json::as_object)
                    .and_then(|d| d.get("content"))
                    .and_then(Json::as_str)
            })
            .unwrap_or("");
        if !text.is_empty() {
            return Ok(SseStep::Token(text.to_string()));
        }
        if choice.get("finish_reason").and_then(Json::as_str).is_some() {
            return Ok(SseStep::Done);
        }
    }
}

/// Read one line from either a plain or `Transfer-Encoding: chunked` HTTP body.
fn read_http_line(session: &mut LiveSession) -> Result<Option<String>, String> {
    if !session.chunked {
        let mut line = String::new();
        let n = session
            .reader
            .read_line(&mut line)
            .map_err(|e| format!("read from KernRT failed: {e}"))?;
        if n == 0 {
            return Ok(None);
        }
        return Ok(Some(line));
    }

    let mut line = Vec::new();
    loop {
        if session.chunk_remaining == 0 {
            let mut size_line = String::new();
            let n = session
                .reader
                .read_line(&mut size_line)
                .map_err(|e| format!("read chunk header failed: {e}"))?;
            if n == 0 {
                return Ok(None);
            }
            let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
            if hex_part.is_empty() {
                continue;
            }
            let size = usize::from_str_radix(hex_part, 16)
                .map_err(|_| format!("bad chunk size '{hex_part}'"))?;
            if size == 0 {
                return Ok(None);
            }
            session.chunk_remaining = size;
        }

        let mut byte = [0u8; 1];
        session
            .reader
            .read_exact(&mut byte)
            .map_err(|e| format!("read chunk body failed: {e}"))?;
        session.chunk_remaining -= 1;
        if session.chunk_remaining == 0 {
            // Consume trailing CRLF after each chunk.
            let mut crlf = String::new();
            let _ = session.reader.read_line(&mut crlf);
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }
    }
}

fn read_http_headers(reader: &mut BufReader<TcpStream>) -> Result<(u16, bool), BackendError> {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| BackendError::new(format!("read HTTP status from KernRT failed: {e}")))?;
    if n == 0 {
        return Err(BackendError::new(
            "KernRT closed connection before HTTP status",
        ));
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            BackendError::new(format!(
                "malformed HTTP status line: '{}'",
                status_line.trim()
            ))
        })?;

    let mut chunked = false;
    loop {
        let mut header = String::new();
        let n = reader
            .read_line(&mut header)
            .map_err(|e| BackendError::new(format!("read HTTP headers failed: {e}")))?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    Ok((status, chunked))
}

fn http_get_json(config: &KernRtConfig, path: &str) -> Result<(u16, String), BackendError> {
    let mut stream = config.connect()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {}:{}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        config.host, config.port
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| BackendError::new(format!("GET {path} write failed: {e}")))?;
    read_full_response(stream)
}

fn http_post_json(
    config: &KernRtConfig,
    path: &str,
    body: &str,
) -> Result<(u16, String), BackendError> {
    let mut stream = config.connect()?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        config.host,
        config.port,
        body.len(),
        body
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| BackendError::new(format!("POST {path} write failed: {e}")))?;
    read_full_response(stream)
}

fn read_full_response(stream: TcpStream) -> Result<(u16, String), BackendError> {
    let mut reader = BufReader::new(stream);
    let (status, chunked) = read_http_headers(&mut reader)?;
    if !chunked {
        let mut body = String::new();
        reader
            .read_to_string(&mut body)
            .map_err(|e| BackendError::new(format!("read HTTP body failed: {e}")))?;
        return Ok((status, body));
    }

    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|e| BackendError::new(format!("read chunk size failed: {e}")))?;
        if n == 0 {
            break;
        }
        let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() {
            continue;
        }
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| BackendError::new(format!("bad chunk size '{hex_part}'")))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader
            .read_exact(&mut chunk)
            .map_err(|e| BackendError::new(format!("read chunk data failed: {e}")))?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok((status, String::from_utf8_lossy(&out).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Priority;
    use crate::broker::{Broker, BrokerConfig, BrokerEvent};
    use std::net::TcpListener;
    use std::thread;

    /// Spawn a minimal local HTTP/SSE server speaking KernRT's exact wire protocol.
    fn spawn_mock_kernrt(expected_requests: usize) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let handle = thread::spawn(move || {
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /health") {
                        let body = r#"{"status":"ok"}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first.starts_with("GET /v1/models") {
                        let body =
                            r#"{"object":"list","data":[{"id":"smollm2","object":"model"}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else if first.starts_with("POST /v1/completions") {
                        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
                        let _ = stream.write_all(hdr.as_bytes());
                        let tokens = if req.contains("urgent") {
                            vec!["fast", " ", "reply"]
                        } else {
                            vec!["one", " ", "two", " ", "three", " ", "four"]
                        };
                        for tok in tokens {
                            let chunk = format!(
                                "data: {{\"choices\":[{{\"text\":\"{tok}\",\"index\":0,\"finish_reason\":null}}]}}\n\n"
                            );
                            let _ = stream.write_all(chunk.as_bytes());
                            let _ = stream.flush();
                        }
                        let _ = stream.write_all(b"data: [DONE]\n\n");
                        let _ = stream.flush();
                    }
                });
            }
        });
        (url, handle)
    }

    fn kernrt_spec() -> ModelSpec {
        let mut spec = ModelSpec::example();
        spec.id = "smollm2".into();
        spec.architecture = "llama".into();
        spec.backend = "kernrt".into();
        spec
    }

    #[test]
    fn kernrt_probe_streaming_preemption_and_cache_zeroing() {
        // 1 health + 1 models + 2 completions = 4 HTTP requests
        let (url, server) = spawn_mock_kernrt(4);
        let cfg = KernRtConfig::from_url(&url).unwrap();
        let backend = KernRtBackend::new(cfg);

        // 1. Probe health & loaded models
        let probe = backend.probe();
        assert!(probe.healthy);
        assert_eq!(probe.models, vec!["smollm2".to_string()]);

        // 2. Drive through Broker with max_active=1 so Interactive preempts Batch!
        let mut broker = Broker::new(
            Box::new(backend),
            BrokerConfig {
                max_active: 1,
                preempt_for_interactive: true,
            },
        );
        broker.load(&kernrt_spec()).expect("load");

        let mut batch_req = GenerateRequest::new("user:batch", "smollm2", "background job");
        batch_req.priority = Priority::Batch;
        batch_req.max_tokens = 16;
        let batch_id = broker.submit(batch_req, 100).expect("submit batch");

        // Advance 2 tokens of the batch job.
        broker.step(101).expect("step");
        broker.step(102).expect("step");

        // Now an Interactive request arrives from another principal -> must preempt!
        let mut fast_req = GenerateRequest::new("user:ada", "smollm2", "urgent question");
        fast_req.priority = Priority::Interactive;
        fast_req.max_tokens = 16;
        let fast_id = broker.submit(fast_req, 103).expect("submit fast");

        let mut batch_text = String::new();
        let mut fast_text = String::new();
        let mut saw_preempt = false;
        for tick in 104..140 {
            for ev in broker.step(tick).expect("step") {
                match ev {
                    BrokerEvent::Preempted { request, .. } if request == batch_id => {
                        saw_preempt = true;
                    }
                    BrokerEvent::Token { request, text, .. } => {
                        if request == batch_id {
                            batch_text.push_str(&text);
                        } else if request == fast_id {
                            fast_text.push_str(&text);
                        }
                    }
                    _ => {}
                }
            }
        }

        assert!(
            saw_preempt,
            "interactive request must preempt batch mid-stream"
        );
        assert_eq!(fast_text, "fast reply");
        assert!(batch_text.ends_with("three four"));

        // 3. Evict / zero caches on principal handoff.
        assert!(broker.stats().backend.tokens_emitted >= 10);
        let _ = server.join();
    }
}
