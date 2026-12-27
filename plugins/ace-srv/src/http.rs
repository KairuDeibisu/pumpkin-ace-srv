//! Non-blocking HTTPS client over `wasi:http` (TLS is done by the host). Requests start immediately and are polled
//! once per tick, so a slow Discord API never holds up the server. Honours Discord's 429 `retry_after`.

use crate::state::State;
use futures_util::future::{Either, join, select};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use wasip3::clocks::monotonic_clock::wait_for;
use wasip3::http::client;
use wasip3::http::types::{
    Fields, Method as WMethod, Request as OutgoingRequest, RequestOptions,
    Response as IncomingResponse, Scheme,
};
use wasip3::wit_bindgen::StreamResult;

const MAX_IN_FLIGHT: usize = 6;
const MAX_ATTEMPTS: u8 = 4;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const USER_AGENT: &str = concat!(
    "DiscordBot (https://github.com/ashfaqizop/ace-studio, ",
    env!("CARGO_PKG_VERSION"),
    ") Ace-SRV"
);

#[derive(Clone, Copy, Debug)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

pub struct Response {
    /// HTTP status, or 0 when the request failed before a response arrived.
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

pub type Callback = Box<dyn FnOnce(&mut State, Response) + Send>;

pub struct Request {
    pub method: Method,
    pub host: &'static str,
    pub path: String,
    /// `Bot <token>` authorisation header; None for webhook calls.
    pub auth: Option<String>,
    pub body: Option<Vec<u8>>,
    pub callback: Option<Callback>,
    attempts: u8,
    not_before: Option<Instant>,
}

impl Request {
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        Request {
            method,
            host: "discord.com",
            path: path.into(),
            auth: None,
            body: None,
            callback: None,
            attempts: 0,
            not_before: None,
        }
    }

    fn contains_path_secret(&self) -> bool {
        self.path.starts_with("/api/v10/interactions/")
            || (!matches!(self.method, Method::Get) && self.path.starts_with("/api/v10/webhooks/"))
    }

    fn log_path(&self) -> &str {
        if self.contains_path_secret() {
            "<private Discord endpoint>"
        } else {
            &self.path
        }
    }

    pub fn json(mut self, body: &serde_json::Value) -> Self {
        self.body = Some(body.to_string().into_bytes());
        self
    }

    pub fn auth(mut self, token: &str) -> Self {
        self.auth = Some(format!("Bot {token}"));
        self
    }

    pub fn then(mut self, cb: impl FnOnce(&mut State, Response) + Send + 'static) -> Self {
        self.callback = Some(Box::new(cb));
        self
    }
}

struct InFlight {
    result: Receiver<Result<Response, String>>,
    req: Request,
}

#[derive(Default)]
pub struct Http {
    queue: VecDeque<Request>,
    in_flight: Vec<InFlight>,
    /// Global pause after a global rate limit.
    paused_until: Option<Instant>,
    pub debug: bool,
}

fn start(req: &Request) -> impl Future<Output = Result<Response, String>> + 'static {
    let method = req.method;
    let host = req.host;
    let path = req.path.clone();
    let auth = req.auth.clone();
    let body = req.body.clone();
    async move {
        let request = send(method, host, &path, auth.as_deref(), body);
        match select(
            pin!(request),
            pin!(wait_for(REQUEST_TIMEOUT.as_nanos() as u64)),
        )
        .await
        {
            Either::Left((result, _)) => result,
            Either::Right(_) => Err("request timed out".into()),
        }
    }
}

async fn send(
    method: Method,
    host: &str,
    path: &str,
    auth: Option<&str>,
    bytes: Option<Vec<u8>>,
) -> Result<Response, String> {
    let mut headers = vec![("user-agent".into(), USER_AGENT.as_bytes().to_vec())];
    if let Some(auth) = auth {
        headers.push(("authorization".into(), auth.as_bytes().to_vec()));
    }
    if let Some(bytes) = &bytes {
        headers.push(("content-type".into(), b"application/json".to_vec()));
        headers.push((
            "content-length".into(),
            bytes.len().to_string().into_bytes(),
        ));
    }
    let fields = Fields::from_list(&headers).map_err(|_| "invalid request headers")?;
    let options = RequestOptions::new();
    options
        .set_connect_timeout(Some(5_000_000_000))
        .map_err(|_| "could not set connection timeout")?;

    let (writer, contents) = match bytes {
        Some(data) => {
            let (mut tx, rx) = wasip3::wit_stream::new();
            let writer = async move { tx.write_all(data).await.is_empty() };
            (Some(writer), Some(rx))
        }
        None => (None, None),
    };
    let (trailers, input) = wasip3::wit_future::new(|| Ok(None));
    drop(trailers);
    let (request, _) = OutgoingRequest::new(fields, contents, input, Some(options));
    let method = match method {
        Method::Get => WMethod::Get,
        Method::Post => WMethod::Post,
        Method::Put => WMethod::Put,
        Method::Patch => WMethod::Patch,
        Method::Delete => WMethod::Delete,
    };
    request.set_method(&method).map_err(|()| "invalid method")?;
    request
        .set_scheme(Some(&Scheme::Https))
        .map_err(|()| "invalid scheme")?;
    request
        .set_authority(Some(host))
        .map_err(|()| "invalid host")?;
    request
        .set_path_with_query(Some(path))
        .map_err(|()| "invalid request path")?;

    let response = if let Some(writer) = writer {
        let (sent, response) = join(writer, client::send(request)).await;
        if !sent {
            return Err("could not send request body".into());
        }
        response
    } else {
        client::send(request).await
    }
    .map_err(|_| "Discord HTTP request failed")?;
    let status = response.get_status_code();
    let (result, input) = wasip3::wit_future::new(|| Ok(()));
    drop(result);
    let (mut stream, trailers) = IncomingResponse::consume_body(response, input);
    let mut body = Vec::new();
    loop {
        let (read, chunk) = stream.read(Vec::with_capacity(16 * 1024)).await;
        body.extend(chunk);
        if body.len() > 8 * 1024 * 1024 {
            return Err("response too large".into());
        }
        match read {
            StreamResult::Complete(_) => {}
            StreamResult::Dropped => break,
            StreamResult::Cancelled => return Err("Discord response cancelled".into()),
        }
    }
    trailers.await.map_err(|_| "Discord response body failed")?;
    Ok(Response { status, body })
}

impl Http {
    pub fn send(&mut self, req: Request) {
        self.queue.push_back(req);
    }

    #[cfg(test)]
    pub fn take_waiting(&mut self) -> Vec<Request> {
        self.queue.drain(..).collect()
    }

    pub fn is_idle(&self) -> bool {
        self.queue.is_empty() && self.in_flight.is_empty()
    }

    fn start_queued(&mut self) {
        let now = Instant::now();
        if self.paused_until.is_some_and(|t| t > now) {
            return;
        }
        let mut waiting = VecDeque::new();
        while self.in_flight.len() < MAX_IN_FLIGHT {
            let Some(mut req) = self.queue.pop_front() else {
                break;
            };
            if req.not_before.is_some_and(|t| t > now) {
                waiting.push_back(req);
                continue;
            }
            req.attempts += 1;
            let request = start(&req);
            let (tx, result) = mpsc::channel();
            wit_bindgen::spawn_local(async move {
                let _ = tx.send(request.await);
            });
            self.in_flight.push(InFlight { result, req });
        }
        waiting.append(&mut self.queue);
        self.queue = waiting;
    }

    /// Advances every request; returns finished callbacks for the caller to run with `&mut State`.
    pub fn pump(&mut self) -> Vec<(Callback, Response)> {
        self.start_queued();
        let mut done = Vec::new();
        let mut i = 0;
        while i < self.in_flight.len() {
            let result = match self.in_flight[i].result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(TryRecvError::Disconnected) => Err("Discord request task ended".into()),
            };
            let mut req = self.in_flight.swap_remove(i).req;
            let (status, body, failure) = match result {
                Ok(response) => (response.status, response.body, None),
                Err(error) => (0, Vec::new(), Some(error)),
            };
            if self.debug {
                tracing::info!(
                    "[debug] {} {} -> {status}",
                    method_name(req.method),
                    req.log_path()
                );
            }
            if status == 429 && req.attempts < MAX_ATTEMPTS {
                let parsed: Option<serde_json::Value> = serde_json::from_slice(&body).ok();
                let secs = parsed
                    .as_ref()
                    .and_then(|v| v["retry_after"].as_f64())
                    .unwrap_or(1.0);
                let wait = Instant::now() + Duration::from_millis((secs * 1000.0) as u64 + 50);
                if parsed
                    .as_ref()
                    .and_then(|v| v["global"].as_bool())
                    .unwrap_or(false)
                {
                    self.paused_until = Some(wait);
                }
                req.not_before = Some(wait);
                self.queue.push_front(req);
                continue;
            }
            if status >= 500 && req.attempts < MAX_ATTEMPTS {
                req.not_before =
                    Some(Instant::now() + Duration::from_secs(u64::from(req.attempts) * 2));
                self.queue.push_back(req);
                continue;
            }
            if let Some(e) = &failure {
                tracing::warn!(
                    "Discord request {} {} failed: {e}",
                    method_name(req.method),
                    req.log_path()
                );
            } else if !(200..300).contains(&status) {
                tracing::warn!(
                    "Discord answered {status} to {} {}: {}",
                    method_name(req.method),
                    req.log_path(),
                    if req.contains_path_secret() {
                        String::new()
                    } else {
                        String::from_utf8_lossy(&body)
                            .chars()
                            .take(300)
                            .collect::<String>()
                    }
                );
            }
            if let Some(cb) = req.callback.take() {
                done.push((cb, Response { status, body }));
            }
        }
        self.start_queued();
        done
    }

    pub async fn wait_for_idle(&mut self, timeout: Duration) -> Vec<(Callback, Response)> {
        let deadline = Instant::now() + timeout;
        let mut all = Vec::new();
        loop {
            all.extend(self.pump());
            if self.is_idle() || Instant::now() >= deadline {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            wait_for(left.as_nanos().min(50_000_000) as u64).await;
        }
        all
    }
}

fn method_name(m: Method) -> &'static str {
    match m {
        Method::Get => "GET",
        Method::Post => "POST",
        Method::Put => "PUT",
        Method::Patch => "PATCH",
        Method::Delete => "DELETE",
    }
}
