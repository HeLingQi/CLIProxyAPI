use crate::config::{Config, Cred, Kind, Strategy};
use crate::translate::{self, ChatToResponses, CodexToChat};
use crate::usage::{Record, Recorder, Tokens};
use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures_util::{Stream, StreamExt, stream::BoxStream};
use hyper::{HeaderMap, StatusCode, header};
use serde_json::{Value, json};
use sha2::Digest;
use std::{
    collections::HashMap,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const CODEX_USER_AGENT: &str =
    "codex-tui/0.154.0 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.154.0)";
const CODEX_ORIGINATOR: &str = "codex-tui";
/// Codex client headers Go copies to the upstream when the client sends them.
const CODEX_CLIENT_HEADERS: [&str; 11] = [
    "x-codex-beta-features",
    "version",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-client-request-id",
    "x-codex-window-id",
    "thread-id",
    "session-id",
    "x-openai-internal-codex-responses-lite",
    "x-codex-exclude",
    "x-codex-exclude-stream-fields",
];
static CODEX_CATALOG: &str =
    include_str!("../../internal/registry/models/codex_client_models.json");

#[derive(Clone, Copy, PartialEq)]
pub enum Endpoint {
    Chat,
    Responses,
}

struct Cool {
    until: Instant,
    level: u32,
}

pub struct Proxy {
    cfg: Config,
    clients: Vec<reqwest::Client>,
    codex_models: Vec<String>,
    /// Keyed by (credential, upstream model); "" cools the whole credential.
    cooling: Mutex<HashMap<(usize, String), Cool>>,
    turns: Mutex<HashMap<String, u64>>,
    /// (model, session) → (credential identity, expiry) when routing.session-affinity is on.
    sessions: Mutex<HashMap<String, (String, Instant)>>,
    recorder: Arc<Recorder>,
}

#[derive(Clone)]
pub struct ClientKey(String);

/// The current proxy; reloads swap it while in-flight requests keep their instance.
pub struct Live(std::sync::RwLock<Arc<Proxy>>);

impl Live {
    pub fn new(p: Proxy) -> Live {
        Live(std::sync::RwLock::new(Arc::new(p)))
    }

    pub fn get(&self) -> Arc<Proxy> {
        self.0.read().unwrap().clone()
    }

    /// Swaps in `next`, keeping cooldowns of credentials that still exist.
    pub fn replace(&self, next: Proxy) {
        let old = self.get();
        {
            let old_cool = old.cooling.lock().unwrap();
            let mut new_cool = next.cooling.lock().unwrap();
            for ((i, model), c) in old_cool.iter() {
                let id = old.cfg.creds[*i].identity();
                if let Some(j) = next.cfg.creds.iter().position(|n| n.identity() == id) {
                    new_cool.insert(
                        (j, model.clone()),
                        Cool {
                            until: c.until,
                            level: c.level,
                        },
                    );
                }
            }
        }
        *next.sessions.lock().unwrap() = old.sessions.lock().unwrap().clone();
        *self.0.write().unwrap() = Arc::new(next);
    }
}

fn error(status: StatusCode, message: &str, kind: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": kind}})),
    )
        .into_response()
}

impl Proxy {
    pub fn new(cfg: Config, recorder: Arc<Recorder>) -> anyhow::Result<Proxy> {
        let mut by_proxy: HashMap<String, reqwest::Client> = HashMap::new();
        let mut clients = vec![];
        for c in &cfg.creds {
            let proxy = if c.proxy_url.is_empty() {
                cfg.proxy_url.clone()
            } else {
                c.proxy_url.clone()
            };
            if !by_proxy.contains_key(&proxy) {
                let mut b = reqwest::Client::builder();
                b = match proxy.as_str() {
                    "" => b,
                    "direct" | "none" => b.no_proxy(),
                    url => b.proxy(
                        reqwest::Proxy::all(url)
                            .map_err(|_| anyhow::anyhow!("invalid proxy-url"))?,
                    ),
                };
                by_proxy.insert(proxy.clone(), b.build()?);
            }
            clients.push(by_proxy[&proxy].clone());
        }
        let catalog: Value = serde_json::from_str(CODEX_CATALOG)?;
        let codex_models = catalog["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["slug"].as_str().map(str::to_owned))
            .collect();
        Ok(Proxy {
            cfg,
            clients,
            codex_models,
            cooling: Mutex::default(),
            turns: Mutex::default(),
            sessions: Mutex::default(),
            recorder,
        })
    }

    fn serves(&self, c: &Cred, model: &str) -> Vec<String> {
        if excluded(&c.excluded, model) {
            return vec![];
        }
        if c.models.is_empty() {
            return if self.codex_models.iter().any(|m| m == model) {
                vec![model.to_owned()]
            } else {
                vec![]
            };
        }
        c.models
            .iter()
            .filter(|(alias, _)| alias == model)
            .map(|(_, up)| up.clone())
            .collect()
    }

    /// Candidate (credential, upstream model) pairs, ordered by the routing strategy.
    fn candidates(&self, requested: &str) -> Vec<(usize, String)> {
        let creds = &self.cfg.creds;
        let (prefix, model) = match requested.split_once('/') {
            Some((p, m)) if creds.iter().any(|c| c.prefix == p) => (Some(p), m),
            _ => (None, requested),
        };
        let mut out = vec![];
        for (i, c) in creds.iter().enumerate() {
            let prefix_ok = match prefix {
                Some(p) => c.prefix == p,
                None => !self.cfg.routing.force_prefix || c.prefix.is_empty() || c.prefix == model,
            };
            if prefix_ok && (c.weight > 0 || self.cfg.routing.strategy != Strategy::Weighted) {
                out.extend(self.serves(c, model).into_iter().map(|up| (i, up)));
            }
        }
        if out.len() > 1 && self.cfg.routing.strategy != Strategy::FillFirst {
            let turn = {
                let mut turns = self.turns.lock().unwrap();
                let t = turns.entry(requested.to_owned()).or_insert(0);
                *t += 1;
                *t - 1
            };
            let start = if self.cfg.routing.strategy == Strategy::Weighted {
                let total: u64 = out.iter().map(|(i, _)| creds[*i].weight).sum();
                let mut pick = turn % total.max(1);
                out.iter()
                    .position(|(i, _)| {
                        let w = creds[*i].weight;
                        if pick < w {
                            true
                        } else {
                            pick -= w;
                            false
                        }
                    })
                    .unwrap_or(0)
            } else {
                (turn % out.len() as u64) as usize
            };
            out.rotate_left(start);
        }
        out
    }

    fn cooling_until(&self, cand: &(usize, String), now: Instant) -> Option<Instant> {
        let cooling = self.cooling.lock().unwrap();
        [(cand.0, String::new()), cand.clone()]
            .iter()
            .filter_map(|k| cooling.get(k).map(|c| c.until))
            .filter(|u| *u > now)
            .max()
    }

    /// Go cooldowns: 401/402/403 30m credential-wide, 404 12h, 429 Retry-After or 1s·2^n up to 30m, transient 60s.
    fn cool(&self, cand: &(usize, String), status: u16, retry_after: Option<Duration>) {
        let c = &self.cfg.creds[cand.0];
        if c.disable_cooling
            .unwrap_or(self.cfg.routing.disable_cooling)
        {
            return;
        }
        let mut cooling = self.cooling.lock().unwrap();
        let now = Instant::now();
        let (key, wait) = match status {
            401..=403 => ((cand.0, String::new()), Some(Duration::from_secs(1800))),
            404 => (
                cand.clone(),
                Some(retry_after.unwrap_or(Duration::from_secs(12 * 3600))),
            ),
            429 => {
                let level = cooling
                    .get(cand)
                    .filter(|c| c.until > now)
                    .map_or(0, |c| c.level + 1);
                let backoff =
                    Duration::from_secs(1u64 << level.min(11)).min(Duration::from_secs(1800));
                let until = now + retry_after.unwrap_or(backoff);
                cooling.insert(cand.clone(), Cool { until, level });
                return;
            }
            _ => (cand.clone(), self.cfg.routing.transient),
        };
        if let Some(wait) = wait {
            cooling.insert(
                key,
                Cool {
                    until: now + wait,
                    level: 0,
                },
            );
        }
    }

    /// Refreshes OAuth tokens that are due; run at startup and then every minute.
    pub async fn refresh_due(&self) {
        let now = chrono::Utc::now();
        for (i, c) in self.cfg.creds.iter().enumerate() {
            if let Some(o) = c.oauth.as_ref().filter(|o| o.due(now)) {
                match o.refresh(&self.clients[i]).await {
                    Ok(()) => eprintln!("refreshed codex token {}", o.name),
                    Err(err) => eprintln!("codex token refresh failed for {}: {err:#}", o.name),
                }
            }
        }
    }

    pub fn auth_dir(&self) -> &std::path::Path {
        &self.cfg.auth_dir
    }

    pub fn auth_rotated_externally(&self) -> bool {
        self.cfg
            .creds
            .iter()
            .filter_map(|c| c.oauth.as_ref())
            .any(|o| o.disk_rotated())
    }

    /// Client-facing model names of one credential, without its prefix.
    fn names(&self, c: &Cred) -> Vec<String> {
        if c.models.is_empty() {
            self.codex_models
                .iter()
                .filter(|m| !excluded(&c.excluded, m))
                .cloned()
                .collect()
        } else {
            c.models.iter().map(|(alias, _)| alias.clone()).collect()
        }
    }

    /// Sorted (provider, model) pairs to price, as Go lists the available provider models.
    pub fn price_targets(&self) -> Vec<(String, String)> {
        let pairs = |c: &Cred| {
            let provider = c.provider.to_lowercase();
            self.names(c)
                .into_iter()
                .map(move |n| (provider.clone(), n))
        };
        let mut out: Vec<_> = self.cfg.creds.iter().flat_map(pairs).collect();
        out.sort();
        out
    }

    pub fn models(&self) -> Value {
        let mut seen = std::collections::BTreeSet::new();
        for c in &self.cfg.creds {
            for n in self.names(c) {
                let id = if c.prefix.is_empty() {
                    n
                } else {
                    format!("{}/{n}", c.prefix)
                };
                seen.insert((id, c.provider.clone()));
            }
        }
        let data: Vec<_> = seen
            .into_iter()
            .map(
                |(id, owner)| json!({"id": id, "object": "model", "created": 0, "owned_by": owner}),
            )
            .collect();
        json!({"object": "list", "data": data})
    }
}

/// Session key from explicit client signals (Go ExtractSessionID order), else a hash of the first user message.
// shortcut: Go's LCP prefix matching and derived context identity (steps 10-11) are not ported.
fn session_key(h: &HeaderMap, body: &Value) -> Option<String> {
    let header = |n: &str| {
        h.get(n)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let field = |p: &str| {
        body.pointer(p)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let user_id = field("/metadata/user_id");
    header("x-claude-code-session-id")
        .or_else(|| {
            user_id
                .as_deref()
                .and_then(|u| u.split_once("_session_"))
                .map(|(_, s)| s.to_owned())
        })
        .or_else(|| header("session-id").or_else(|| header("session_id")))
        .or_else(|| header("x-session-id"))
        .or_else(|| header("x-session-affinity"))
        .or_else(|| header("x-client-request-id"))
        .or_else(|| field("/session_id").or_else(|| field("/sessionId")))
        .or_else(|| {
            field("/prompt_cache_key")
                .or_else(|| field("/conversation"))
                .or_else(|| field("/conversation/id"))
        })
        .or_else(|| user_id.clone().or_else(|| field("/conversation_id")))
        .or_else(|| {
            let first = match &body["input"] {
                Value::String(t) => Some(Value::String(t.clone())),
                _ => body["messages"]
                    .as_array()
                    .or(body["input"].as_array())
                    .and_then(|m| m.iter().find(|x| x["role"] == "user"))
                    .map(|m| m["content"].clone()),
            }?;
            let digest = format!("{:x}", sha2::Sha256::digest(first.to_string()));
            Some(format!("msg:{}", &digest[..16]))
        })
}

/// Go FilterUpstreamHeaders: hop-by-hop, connection-scoped, cookies, length/encoding, CORS, reserved and gateway headers stay behind.
fn passthrough(src: &reqwest::header::HeaderMap) -> Vec<(header::HeaderName, header::HeaderValue)> {
    const BLOCKED: [&str; 18] = [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "set-cookie",
        "content-length",
        "content-encoding",
        "access-control-allow-credentials",
        "access-control-allow-headers",
        "access-control-allow-methods",
        "access-control-allow-origin",
        "access-control-expose-headers",
        "access-control-max-age",
        "x-cpa-trace-id",
    ];
    const GATEWAYS: [&str; 6] = [
        "x-litellm-",
        "helicone-",
        "x-portkey-",
        "cf-aig-",
        "x-kong-",
        "x-bt-",
    ];
    let scoped: Vec<String> = src
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    src.iter()
        .filter(|(k, _)| {
            let k = k.as_str();
            !BLOCKED.contains(&k)
                && !scoped.iter().any(|s| s == k)
                && !GATEWAYS.iter().any(|g| k.starts_with(g))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Sends blank lines every `every` while a non-streaming response is pending, so idle timeouts do not fire.
fn keepalive(
    inner: impl std::future::Future<Output = Response> + Send + 'static,
    every: Duration,
) -> Response {
    struct Abort(tokio::task::JoinHandle<Response>);
    impl Drop for Abort {
        // A disconnected client cancels the upstream call.
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let task = Abort(tokio::spawn(inner));
    let stream = futures_util::stream::unfold(Some(task), move |task| async move {
        let mut task = task?;
        tokio::select! {
            done = &mut task.0 => {
                let body = match done {
                    Ok(r) => axum::body::to_bytes(r.into_body(), usize::MAX).await.unwrap_or_default(),
                    Err(_) => Bytes::from_static(br#"{"error":{"message":"internal error","type":"server_error"}}"#),
                };
                Some((Ok::<_, std::io::Error>(body), None))
            }
            _ = tokio::time::sleep(every) => Some((Ok(Bytes::from_static(b"\n")), Some(task))),
        }
    });
    (
        [(header::CONTENT_TYPE, "application/json")],
        Body::from_stream(stream),
    )
        .into_response()
}

fn excluded(patterns: &[String], model: &str) -> bool {
    patterns
        .iter()
        .any(|p| match (p.strip_prefix('*'), p.strip_suffix('*')) {
            (Some(rest), _) if rest.ends_with('*') => model.contains(rest.trim_end_matches('*')),
            (Some(suffix), _) => model.ends_with(suffix),
            (None, Some(prefix)) => model.starts_with(prefix),
            (None, None) => p == model,
        })
}

/// "model(high)" → ("model", Some("high")); the suffix overrides the body, as in Go.
fn split_suffix(model: &str) -> (&str, Option<&str>) {
    match model.strip_suffix(')').and_then(|m| m.rsplit_once('(')) {
        Some((base, level)) if !base.is_empty() && !level.is_empty() => (base, Some(level)),
        _ => (model, None),
    }
}

fn client_key(req: &Request) -> String {
    let h = |n: &str| {
        req.headers()
            .get(n)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    h("authorization")
        .map(|v| {
            v.split_once(' ')
                .filter(|(s, _)| s.eq_ignore_ascii_case("bearer"))
                .map_or(v, |(_, k)| k.trim())
        })
        .or_else(|| h("x-api-key"))
        .or_else(|| h("x-goog-api-key"))
        .unwrap_or_default()
        .to_owned()
}

pub async fn auth(State(live): State<Arc<Live>>, mut req: Request, next: Next) -> Response {
    let p = live.get();
    if p.cfg
        .access_keys
        .iter()
        .any(|k| k.starts_with("your-api-key-"))
    {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Proxy API endpoints are disabled because api-keys contains template values. Update access.api-keys, then retry.",
            "invalid_request_error",
        );
    }
    let key = client_key(&req);
    if key.is_empty() {
        return error(
            StatusCode::UNAUTHORIZED,
            "Missing API key",
            "authentication_error",
        );
    }
    let ok = p.cfg.access_keys.iter().fold(false, |ok, k| {
        ok | bool::from(k.as_bytes().ct_eq(key.as_bytes()))
    });
    if !ok {
        return error(
            StatusCode::UNAUTHORIZED,
            "Invalid API key",
            "authentication_error",
        );
    }
    req.extensions_mut().insert(ClientKey(key));
    next.run(req).await
}

pub async fn models(State(live): State<Arc<Live>>) -> Json<Value> {
    Json(live.get().models())
}

pub async fn chat(State(live): State<Arc<Live>>, req: Request) -> Response {
    forward(live.get(), Endpoint::Chat, req).await
}

pub async fn responses(State(live): State<Arc<Live>>, req: Request) -> Response {
    forward(live.get(), Endpoint::Responses, req).await
}

struct Attempt {
    cand: (usize, String),
    requested: String,
    client_key: String,
    started: Instant,
}

impl Attempt {
    fn record(
        &self,
        p: &Proxy,
        failed: bool,
        status: u16,
        tokens: Tokens,
        response_model: String,
        ttft: Option<Instant>,
    ) {
        let c = &p.cfg.creds[self.cand.0];
        let ms = |t: Instant| t.duration_since(self.started).as_millis() as i64;
        p.recorder.record(Record {
            at: chrono::Utc::now(),
            provider: c.provider.clone(),
            model: self.cand.1.clone(),
            alias: if self.requested == self.cand.1 {
                String::new()
            } else {
                self.requested.clone()
            },
            response_model,
            api_key: self.client_key.clone(),
            auth_id: c.oauth.as_ref().map_or_else(
                || format!("{}:apikey:{}", c.provider, self.cand.0),
                |o| o.name.clone(),
            ),
            auth_index: self.cand.0.to_string(),
            auth_type: if c.oauth.is_some() { "oauth" } else { "apikey" },
            failed,
            status: i64::from(status),
            latency_ms: ms(Instant::now()),
            ttft_ms: ttft.map_or(0, ms),
            tokens,
        });
    }
}

fn upstream_body(
    p: &Proxy,
    cand: &(usize, String),
    endpoint: Endpoint,
    client: &Value,
    requested: &str,
    effort: Option<&str>,
    headers: &HeaderMap,
) -> Value {
    let (c, upstream) = (&p.cfg.creds[cand.0], cand.1.as_str());
    let stream = client["stream"] == true;
    let mut body = match (endpoint, c.kind) {
        (Endpoint::Responses, Kind::Compat) => {
            translate::responses_to_chat_request(client, upstream, stream)
        }
        (Endpoint::Chat, Kind::Codex) => translate::chat_to_codex_request(client, upstream, stream),
        _ => client.clone(),
    };
    body["model"] = json!(upstream);
    // Payload rules compare against the translated client body, before the built-in changes below.
    let original = (!p.cfg.payload.is_empty()).then(|| body.clone());
    match (c.kind, effort) {
        (Kind::Compat, Some(e)) => body["reasoning_effort"] = json!(e),
        (Kind::Codex, Some(e)) => body["reasoning"]["effort"] = json!(e),
        _ => {}
    }
    if c.kind == Kind::Compat && body["stream"] == true {
        body["stream_options"]["include_usage"] = json!(true);
    }
    if c.kind == Kind::Codex {
        // Codex upstreams only stream; non-streaming clients get the aggregated response.
        body["stream"] = json!(true);
    }
    // Last semantic step, as in Go: nothing after this may undo a configured value.
    if let Some(original) = original {
        let protocol = if c.kind == Kind::Compat {
            "openai"
        } else {
            "codex"
        };
        let from = if endpoint == Endpoint::Chat {
            "openai"
        } else {
            "openai-response"
        };
        let models = (upstream, requested);
        p.cfg
            .payload
            .apply(&mut body, &original, protocol, from, models, headers);
    }
    body
}

fn upstream_request(
    p: &Proxy,
    cand: &(usize, String),
    client: &HeaderMap,
    body: &Value,
) -> reqwest::RequestBuilder {
    let c = &p.cfg.creds[cand.0];
    let path = if c.kind == Kind::Compat {
        "chat/completions"
    } else {
        "responses"
    };
    let mut r = p.clients[cand.0]
        .post(format!("{}/{path}", c.base_url))
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::ACCEPT,
            if body["stream"] == true {
                "text/event-stream"
            } else {
                "application/json"
            },
        );
    let (token, account) = match &c.oauth {
        Some(o) => o.credentials(),
        None => (c.api_key.clone(), String::new()),
    };
    if !token.is_empty() {
        r = r.bearer_auth(token);
    }
    if c.kind == Kind::Codex {
        for name in CODEX_CLIENT_HEADERS {
            for v in client.get_all(name) {
                r = r.header(name, v);
            }
        }
        // Go: client values win; cloaking supplies the official UA, and Originator only for OAuth.
        if let Some(ua) = client.get(header::USER_AGENT) {
            r = r.header(header::USER_AGENT, ua);
        } else if c.cloak {
            r = r.header(header::USER_AGENT, CODEX_USER_AGENT);
        }
        if let Some(originator) = client.get("originator") {
            r = r.header("originator", originator);
        } else if c.cloak && c.oauth.is_some() {
            r = r.header("originator", CODEX_ORIGINATOR);
        }
        if c.oauth.is_some() && !account.is_empty() {
            r = r.header("chatgpt-account-id", account);
        }
    }
    for (k, v) in &c.headers {
        // "$Name" copies the client's header; omitted when the client did not send it.
        match v.strip_prefix('$') {
            Some(from) => {
                if let Some(value) = client.get(from) {
                    r = r.header(k, value);
                }
            }
            None => r = r.header(k, v),
        }
    }
    r.json(body)
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    h.get(header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
        .map(Duration::from_secs)
}

async fn forward(p: Arc<Proxy>, endpoint: Endpoint, req: Request) -> Response {
    let every = p.cfg.nonstream_keepalive;
    if every.is_zero() {
        return forward_inner(p, endpoint, req).await;
    }
    // The body decides streaming; read it once and re-enter with a rebuilt request.
    let (parts, body) = req.into_parts();
    let limit = if p.cfg.body_limit == 0 {
        usize::MAX
    } else {
        p.cfg.body_limit
    };
    let Ok(raw) = axum::body::to_bytes(body, limit).await else {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
            "invalid_request_error",
        );
    };
    let stream = serde_json::from_slice::<Value>(&raw).is_ok_and(|v| v["stream"] == true);
    let req = Request::from_parts(parts, Body::from(raw));
    if stream {
        return forward_inner(p, endpoint, req).await;
    }
    keepalive(forward_inner(p, endpoint, req), every)
}

async fn forward_inner(p: Arc<Proxy>, endpoint: Endpoint, req: Request) -> Response {
    let client_key = req
        .extensions()
        .get::<ClientKey>()
        .map(|k| k.0.clone())
        .unwrap_or_default();
    let headers = req.headers().clone();
    let limit = if p.cfg.body_limit == 0 {
        usize::MAX
    } else {
        p.cfg.body_limit
    };
    let Ok(raw) = axum::body::to_bytes(req.into_body(), limit).await else {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
            "invalid_request_error",
        );
    };
    let Ok(body) = serde_json::from_slice::<Value>(&raw) else {
        return error(
            StatusCode::BAD_REQUEST,
            "request body must be a JSON object",
            "invalid_request_error",
        );
    };
    let Some(requested) = body["model"]
        .as_str()
        .map(str::to_owned)
        .filter(|m| !m.is_empty())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "model is required",
            "invalid_request_error",
        );
    };
    let client_stream = body["stream"] == true;
    let (base, effort) = split_suffix(&requested);
    let mut cands = p.candidates(base);
    let session = if p.cfg.routing.session_affinity {
        session_key(&headers, &body).map(|s| format!("{base}\u{0}{s}"))
    } else {
        None
    };
    if let Some(key) = &session {
        let bound = p
            .sessions
            .lock()
            .unwrap()
            .get(key)
            .filter(|(_, until)| *until > Instant::now())
            .map(|(id, _)| id.clone());
        if let Some(pos) = bound.and_then(|id| {
            cands
                .iter()
                .position(|(i, _)| p.cfg.creds[*i].identity() == id)
        }) {
            let c = cands.remove(pos);
            cands.insert(0, c);
        }
    }
    if cands.is_empty() {
        return error(
            StatusCode::NOT_FOUND,
            &format!("model {requested} is not available"),
            "invalid_request_error",
        );
    }
    let routing = &p.cfg.routing;
    let rounds = cands
        .iter()
        .map(|(i, _)| p.cfg.creds[*i].retry.unwrap_or(routing.retry))
        .max()
        .unwrap_or(0);
    let mut last: Option<(u16, Bytes)> = None;
    let mut round = 0;
    while round <= rounds {
        let now = Instant::now();
        let admitted: Vec<_> = cands
            .iter()
            .filter(|(i, _)| p.cfg.creds[*i].retry.unwrap_or(routing.retry) >= round)
            .collect();
        let mut ready: Vec<_> = admitted
            .iter()
            .filter(|c| p.cooling_until(c, now).is_none())
            .copied()
            .collect();
        if routing.max_creds > 0 {
            ready.truncate(routing.max_creds);
        }
        if ready.is_empty() {
            let soonest = admitted
                .iter()
                .filter_map(|c| p.cooling_until(c, now))
                .min();
            match soonest {
                Some(t) if !routing.max_wait.is_zero() && t - now <= routing.max_wait => {
                    tokio::time::sleep(t - now).await;
                    continue;
                }
                _ => break,
            }
        }
        for cand in ready {
            let c = &p.cfg.creds[cand.0];
            let attempt = Attempt {
                cand: cand.clone(),
                requested: base.to_owned(),
                client_key: client_key.clone(),
                started: Instant::now(),
            };
            let up_body = upstream_body(&p, cand, endpoint, &body, &requested, effort, &headers);
            match upstream_request(&p, cand, &headers, &up_body).send().await {
                Err(err) => {
                    eprintln!("upstream {} request failed: {err}", c.provider);
                    p.cool(cand, 502, None);
                    last = Some((502, Bytes::from_static(br#"{"error":{"message":"upstream request failed","type":"upstream_error"}}"#)));
                }
                Ok(resp) if resp.status().is_success() => {
                    if let Some(key) = session {
                        let mut sessions = p.sessions.lock().unwrap();
                        let now = Instant::now();
                        // shortcut: expired bindings are pruned only when the table grows large; fine at expected session counts.
                        if sessions.len() > 10_000 {
                            sessions.retain(|_, (_, until)| *until > now);
                        }
                        sessions.insert(key, (c.identity(), now + p.cfg.routing.affinity_ttl));
                    }
                    let conv = Conv::new(endpoint, c.kind, base, &body);
                    return respond(
                        p.clone(),
                        attempt,
                        conv,
                        client_stream,
                        resp,
                        &up_body,
                        &body,
                    )
                    .await;
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let after = retry_after(resp.headers());
                    let bytes = resp.bytes().await.unwrap_or_default();
                    // Configured rules override the default classification.
                    let text = String::from_utf8_lossy(&bytes);
                    if let Some(rule) = c.error_rules.iter().find(|r| r.hits(status, &text)) {
                        if rule.cooldown {
                            p.cool(cand, status, after);
                        }
                        if !rule.next {
                            attempt.record(
                                &p,
                                true,
                                status,
                                Tokens::default(),
                                String::new(),
                                None,
                            );
                            return passthrough_error(status, bytes);
                        }
                        last = Some((status, bytes));
                        continue;
                    }
                    // Request faults are the client's: return them without failover or cooldown.
                    if matches!(status, 400 | 413 | 422) {
                        attempt.record(&p, true, status, Tokens::default(), String::new(), None);
                        return passthrough_error(status, bytes);
                    }
                    p.cool(cand, status, after);
                    if status == 401
                        && let Some(o) = c.oauth.clone()
                    {
                        let client = p.clients[cand.0].clone();
                        tokio::spawn(async move {
                            if let Err(err) = o.refresh(&client).await {
                                eprintln!(
                                    "codex token refresh after 401 failed for {}: {err:#}",
                                    o.name
                                );
                            }
                        });
                    }
                    last = Some((status, bytes));
                }
            }
        }
        // Only these statuses earn additional rounds (Go routing.retry semantics).
        if !last
            .as_ref()
            .is_some_and(|(s, _)| matches!(s, 403 | 408 | 429 | 500 | 502 | 503 | 504))
        {
            break;
        }
        round += 1;
    }
    let attempt = Attempt {
        cand: cands[0].clone(),
        requested: base.to_owned(),
        client_key,
        started: Instant::now(),
    };
    match last {
        Some((status, bytes)) => {
            attempt.record(&p, true, status, Tokens::default(), String::new(), None);
            passthrough_error(status, bytes)
        }
        None => error(
            StatusCode::TOO_MANY_REQUESTS,
            "all credentials for this model are cooling down",
            "rate_limit_error",
        ),
    }
}

fn passthrough_error(status: u16, bytes: Bytes) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    if serde_json::from_slice::<Value>(&bytes).is_ok() {
        ([(header::CONTENT_TYPE, "application/json")], bytes)
            .into_response()
            .map_status(status)
    } else {
        let message = String::from_utf8_lossy(&bytes);
        error(
            status,
            if message.trim().is_empty() {
                "upstream error"
            } else {
                message.trim()
            },
            "upstream_error",
        )
    }
}

trait MapStatus {
    fn map_status(self, status: StatusCode) -> Self;
}
impl MapStatus for Response {
    fn map_status(mut self, status: StatusCode) -> Self {
        *self.status_mut() = status;
        self
    }
}

/// Usage and response model from one JSON payload of either protocol.
fn scan(v: &Value, tokens: &mut Option<Tokens>, model: &mut String) {
    let response = if v["response"].is_object() {
        &v["response"]
    } else {
        v
    };
    if let Some(t) = Tokens::from_usage(&response["usage"]) {
        *tokens = Some(t);
    }
    if let Some(m) = response["model"].as_str().filter(|m| !m.is_empty()) {
        *model = m.to_owned();
    }
}

async fn respond(
    p: Arc<Proxy>,
    attempt: Attempt,
    conv: Conv,
    client_stream: bool,
    resp: reqwest::Response,
    up_body: &Value,
    client: &Value,
) -> Response {
    let extra = if p.cfg.passthrough_headers {
        passthrough(resp.headers())
    } else {
        vec![]
    };
    let mut out = respond_body(p, attempt, conv, client_stream, resp, up_body, client).await;
    for (k, v) in extra {
        if !out.headers().contains_key(&k) {
            out.headers_mut().insert(k, v);
        }
    }
    out
}

async fn respond_body(
    p: Arc<Proxy>,
    attempt: Attempt,
    conv: Conv,
    client_stream: bool,
    resp: reqwest::Response,
    up_body: &Value,
    client: &Value,
) -> Response {
    let first = Instant::now();
    if client_stream {
        let tap = Tap {
            inner: resp.bytes_stream().boxed(),
            line: vec![],
            tokens: None,
            model: String::new(),
            first: None,
            conv,
            ended: false,
        };
        let body = Body::from_stream(Recording {
            tap,
            ctx: Some((p, attempt)),
        });
        return (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            body,
        )
            .into_response();
    }
    let kind = p.cfg.creds[attempt.cand.0].kind;
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => {
            attempt.record(&p, true, 502, Tokens::default(), String::new(), Some(first));
            return error(
                StatusCode::BAD_GATEWAY,
                "upstream response interrupted",
                "upstream_error",
            );
        }
    };
    let (mut tokens, mut model) = (None, String::new());
    let out = if kind == Kind::Codex {
        // Aggregate the Codex stream: the terminal response object is the non-streaming body.
        let mut terminal = None;
        for line in bytes.split(|b| *b == b'\n') {
            let Some(data) = line.strip_prefix(b"data:") else {
                continue;
            };
            let Ok(v) = serde_json::from_slice::<Value>(data.trim_ascii()) else {
                continue;
            };
            scan(&v, &mut tokens, &mut model);
            if matches!(
                v["type"].as_str(),
                Some("response.completed" | "response.incomplete" | "response.failed")
            ) {
                terminal = Some(v);
            }
        }
        match terminal {
            Some(v) if v["type"] != "response.failed" && matches!(conv, Conv::ToChat(_)) => {
                Bytes::from(translate::codex_to_chat_nonstream(&v, client).to_string())
            }
            Some(v) if v["type"] != "response.failed" => Bytes::from(v["response"].to_string()),
            other => {
                attempt.record(
                    &p,
                    true,
                    502,
                    tokens.unwrap_or_default(),
                    model,
                    Some(first),
                );
                let message = other
                    .as_ref()
                    .and_then(|v| v.pointer("/response/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("upstream stream ended without a response");
                return error(StatusCode::BAD_GATEWAY, message, "upstream_error");
            }
        }
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => {
                scan(&v, &mut tokens, &mut model);
                if matches!(conv, Conv::ToResponses(_)) {
                    Bytes::from(
                        translate::chat_to_responses_nonstream(&v, up_body, client).to_string(),
                    )
                } else {
                    bytes
                }
            }
            Err(_) => bytes,
        }
    };
    attempt.record(
        &p,
        false,
        200,
        tokens.unwrap_or_default(),
        model,
        Some(first),
    );
    ([(header::CONTENT_TYPE, "application/json")], out).into_response()
}

/// How upstream SSE lines become client SSE bytes.
enum Conv {
    Pass,
    ToResponses(Box<ChatToResponses>),
    ToChat(Box<CodexToChat>),
}

impl Conv {
    fn new(endpoint: Endpoint, kind: Kind, model: &str, client: &Value) -> Conv {
        match (endpoint, kind) {
            (Endpoint::Responses, Kind::Compat) => {
                Conv::ToResponses(Box::new(ChatToResponses::new(model, client)))
            }
            (Endpoint::Chat, Kind::Codex) => {
                Conv::ToChat(Box::new(CodexToChat::new(model, client)))
            }
            _ => Conv::Pass,
        }
    }

    fn line(&mut self, line: &[u8], out: &mut Vec<u8>) {
        let data = line.strip_prefix(b"data:").map(<[u8]>::trim_ascii);
        match (self, data) {
            (Conv::Pass, _) => out.extend_from_slice(line),
            (Conv::ToResponses(t), Some(d)) => t
                .on_data(d)
                .iter()
                .for_each(|e| out.extend_from_slice(e.as_bytes())),
            (Conv::ToChat(t), Some(d)) => t
                .on_data(d)
                .iter()
                .for_each(|v| out.extend_from_slice(format!("data: {v}\n\n").as_bytes())),
            _ => {}
        }
    }

    fn end(&mut self, out: &mut Vec<u8>) {
        match self {
            Conv::Pass => {}
            Conv::ToResponses(t) => t
                .finish()
                .iter()
                .for_each(|e| out.extend_from_slice(e.as_bytes())),
            Conv::ToChat(_) => out.extend_from_slice(b"data: [DONE]\n\n"),
        }
    }
}

/// Reads usage from complete upstream `data:` lines and converts them for the client.
struct Tap {
    inner: BoxStream<'static, reqwest::Result<Bytes>>,
    line: Vec<u8>,
    tokens: Option<Tokens>,
    model: String,
    first: Option<Instant>,
    conv: Conv,
    ended: bool,
}

impl Tap {
    fn take_line(&mut self, out: &mut Vec<u8>) {
        if let Some(data) = self.line.strip_prefix(b"data:")
            && let Ok(v) = serde_json::from_slice::<Value>(data.trim_ascii())
        {
            scan(&v, &mut self.tokens, &mut self.model);
        }
        self.conv.line(&self.line, out);
        self.line.clear();
    }

    fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = vec![];
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.line.extend_from_slice(part);
            if self.line.ends_with(b"\n") {
                self.take_line(&mut out);
            }
        }
        out
    }

    fn end(&mut self) -> Vec<u8> {
        let mut out = vec![];
        if !self.line.is_empty() {
            self.take_line(&mut out);
        }
        self.conv.end(&mut out);
        out
    }
}

struct Recording {
    tap: Tap,
    ctx: Option<(Arc<Proxy>, Attempt)>,
}

impl Recording {
    fn finish(&mut self, failed: bool) {
        if let Some((p, attempt)) = self.ctx.take() {
            let t = &mut self.tap;
            attempt.record(
                &p,
                failed,
                if failed { 502 } else { 200 },
                t.tokens.unwrap_or_default(),
                std::mem::take(&mut t.model),
                t.first,
            );
        }
    }
}

impl Stream for Recording {
    type Item = reqwest::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if self.tap.ended {
                return Poll::Ready(None);
            }
            match ready!(self.tap.inner.poll_next_unpin(cx)) {
                Some(Ok(chunk)) => {
                    self.tap.first.get_or_insert_with(Instant::now);
                    let out = self.tap.feed(&chunk);
                    if !out.is_empty() {
                        return Poll::Ready(Some(Ok(Bytes::from(out))));
                    }
                }
                Some(Err(err)) => {
                    self.tap.ended = true;
                    self.finish(true);
                    return Poll::Ready(Some(Err(err)));
                }
                None => {
                    self.tap.ended = true;
                    let out = self.tap.end();
                    self.finish(false);
                    return Poll::Ready((!out.is_empty()).then(|| Ok(Bytes::from(out))));
                }
            }
        }
    }
}

impl Drop for Recording {
    // A client that disconnects mid-stream still produces one record, using whatever usage arrived.
    fn drop(&mut self) {
        self.finish(self.tap.tokens.is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_suffix_and_exclusions() {
        assert_eq!(split_suffix("gpt-5(high)"), ("gpt-5", Some("high")));
        assert_eq!(split_suffix("gpt-5"), ("gpt-5", None));
        let p = |s: &str| vec![s.to_owned()];
        assert!(excluded(&p("gpt-5-*"), "gpt-5-mini"));
        assert!(excluded(&p("*-mini"), "gpt-5-mini"));
        assert!(excluded(&p("*codex*"), "gpt-5-codex-low"));
        assert!(!excluded(&p("gpt-5.1"), "gpt-5.10"));
    }
}
