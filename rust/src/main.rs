mod config;
mod import;
mod oauth;
mod payload;
mod pricing;
mod proxy;
mod store;
mod translate;
mod usage;

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{ConnectInfo, Query, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use hyper::{StatusCode, header};
use include_dir::{Dir, include_dir};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{sync::Semaphore, task::spawn_blocking};

static WEB: Dir = include_dir!("$CARGO_MANIFEST_DIR/web/dist");
const MAX_FAILURES: u32 = 5;
const BAN: Duration = Duration::from_secs(30 * 60);
const IDLE: Duration = Duration::from_secs(2 * 60 * 60);

struct Fail {
    count: u32,
    until: Option<Instant>,
    last: Instant,
}

struct App {
    path: PathBuf,
    secret: std::sync::RwLock<String>,
    env_secret: String,
    remote: std::sync::atomic::AtomicBool,
    work: Arc<Semaphore>,
    fails: Mutex<HashMap<IpAddr, Fail>>,
    catalog: usage::SharedCatalog,
    live: Arc<proxy::Live>,
}

fn deny(code: StatusCode, message: impl Into<String>) -> Response {
    (code, Json(json!({"error": message.into()}))).into_response()
}

fn same(a: &str, b: &str) -> bool {
    bool::from(Sha256::digest(a).ct_eq(&Sha256::digest(b)))
}

fn provided_key(headers: &header::HeaderMap) -> String {
    let text = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    text("authorization")
        .map(|v| match v.split_once(' ') {
            Some((scheme, key)) if scheme.eq_ignore_ascii_case("bearer") => key,
            _ => v,
        })
        .filter(|v| !v.is_empty())
        .or_else(|| text("x-management-key"))
        .unwrap_or_default()
        .to_owned()
}

// Mirrors Go: ban check, loopback rule, then key; 5 failures ban an IP for 30 minutes.
async fn auth(
    State(app): State<Arc<App>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let ip = addr.ip().to_canonical();
    let now = Instant::now();
    if let Some(f) = app.fails.lock().unwrap().get_mut(&ip) {
        match f.until {
            Some(until) if now < until => {
                let wait = (until - now).as_secs();
                return deny(
                    StatusCode::FORBIDDEN,
                    format!("IP banned due to too many failed attempts. Try again in {wait}s"),
                );
            }
            Some(_) => (f.count, f.until) = (0, None),
            None => {}
        }
    }
    let secret = app.secret.read().unwrap().clone();
    // Go answers 404 when no management key is configured.
    if secret.is_empty() && app.env_secret.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !app.remote.load(std::sync::atomic::Ordering::Relaxed) && !ip.is_loopback() {
        return deny(StatusCode::FORBIDDEN, "remote management disabled");
    }
    let provided = provided_key(req.headers());
    let ok = if provided.is_empty() {
        false
    } else if !app.env_secret.is_empty() && same(&provided, &app.env_secret) {
        true
    } else if secret.starts_with("$2") {
        let Ok(permit) = app.work.clone().try_acquire_owned() else {
            return deny(StatusCode::TOO_MANY_REQUESTS, "management is busy");
        };
        let (secret, key) = (secret.clone(), provided.clone());
        spawn_blocking(move || {
            let _permit = permit;
            bcrypt::verify(key, &secret).unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    } else {
        !secret.is_empty() && same(&provided, &secret)
    };
    {
        let mut fails = app.fails.lock().unwrap();
        if !ok {
            // shortcut: pruning on each failure is O(n); use a periodic sweep if failures come from many IPs.
            fails.retain(|_, f| f.until.is_some_and(|u| u > now) || now - f.last < IDLE);
            let f = fails.entry(ip).or_insert(Fail {
                count: 0,
                until: None,
                last: now,
            });
            f.count += 1;
            f.last = now;
            if f.count >= MAX_FAILURES {
                (f.count, f.until) = (0, Some(now + BAN));
            }
            let message = if provided.is_empty() {
                "missing management key"
            } else {
                "invalid management key"
            };
            return deny(StatusCode::UNAUTHORIZED, message);
        }
        fails.remove(&ip);
    }
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Args {
    from: String,
    to: String,
    api_key_fingerprint: String,
    api_key: String,
    limit: i64,
    before: i64,
}

impl Args {
    fn fp(&self) -> String {
        let key = self.api_key.trim();
        if self.api_key_fingerprint.trim().is_empty() && !key.is_empty() {
            format!("sha256:{}", &format!("{:x}", Sha256::digest(key))[..16])
        } else {
            self.api_key_fingerprint.trim().into()
        }
    }
}

async fn query(
    app: Arc<App>,
    f: impl FnOnce(&Connection) -> Result<Value> + Send + 'static,
) -> Response {
    let Ok(permit) = app.work.clone().try_acquire_owned() else {
        return deny(StatusCode::TOO_MANY_REQUESTS, "management is busy");
    };
    let result = spawn_blocking(move || {
        let _permit = permit;
        f(&Connection::open_with_flags(
            &app.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(err)) => {
            eprintln!("management query failed: {err:#}");
            deny(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        }
        Err(_) => deny(StatusCode::INTERNAL_SERVER_ERROR, "internal server error"),
    }
}

async fn summary(State(app): State<Arc<App>>, Query(a): Query<Args>) -> Response {
    let (from, to) = if a.from.trim().is_empty() && a.to.trim().is_empty() {
        let today = chrono::Utc::now().date_naive();
        (today, today)
    } else {
        match (store::date(a.from.trim()), store::date(a.to.trim())) {
            (Ok(from), Ok(to)) => (from, to),
            _ => return deny(StatusCode::BAD_REQUEST, "invalid usage history date range"),
        }
    };
    if !(0..366).contains(&(to - from).num_days()) {
        return deny(StatusCode::BAD_REQUEST, "invalid usage history date range");
    }
    let fp = a.fp();
    query(app, move |db| store::summary(db, from, to, &fp)).await
}

async fn events(State(app): State<Arc<App>>, Query(a): Query<Args>) -> Response {
    if !(0..=200).contains(&a.limit) || a.before < 0 {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid usage events query: limit must be between 1 and 200",
        );
    }
    let (fp, limit) = (a.fp(), if a.limit == 0 { 50 } else { a.limit });
    query(app, move |db| store::events(db, limit, a.before, &fp)).await
}

fn pricing_error(code: StatusCode, kind: &str, message: &str) -> Response {
    (
        code,
        Json(json!({"error": {"code": kind, "message": message}})),
    )
        .into_response()
}

/// Read-modify-write of the price catalog in one IMMEDIATE transaction, then swap the live catalog.
async fn write_pricing(
    app: Arc<App>,
    sync: Option<Value>,
    f: impl FnOnce(&Value) -> Result<Value> + Send + 'static,
) -> Response {
    let Ok(permit) = app.work.clone().try_acquire_owned() else {
        return deny(StatusCode::TOO_MANY_REQUESTS, "management is busy");
    };
    let (path, catalog) = (app.path.clone(), app.catalog.clone());
    let result = spawn_blocking(move || -> Result<Value> {
        let _permit = permit;
        let mut db = Connection::open(&path)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let next = f(&store::pricing(&tx)?)?;
        tx.execute(
            "INSERT OR REPLACE INTO metadata VALUES('pricing', ?)",
            [next.to_string()],
        )?;
        tx.commit()?;
        *catalog.write().unwrap() = Arc::new(usage::Catalog::load(&next));
        Ok(next)
    })
    .await;
    match result {
        Ok(Ok(mut state)) => {
            // Go reports the sync summary next to the new catalog state, not inside it.
            if let Some(sync) = sync {
                state["sync"] = sync;
            }
            Json(state).into_response()
        }
        Ok(Err(e)) if e.is::<pricing::Conflict>() => pricing_error(
            StatusCode::CONFLICT,
            "pricing_revision_conflict",
            "Pricing catalog changed; reload and retry",
        ),
        Ok(Err(e)) if e.is::<pricing::NotFound>() => pricing_error(
            StatusCode::NOT_FOUND,
            "pricing_model_not_found",
            "Pricing model was not found",
        ),
        Ok(Err(e)) => {
            eprintln!("pricing write failed: {e:#}");
            pricing_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
            )
        }
        Err(_) => pricing_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
        ),
    }
}

async fn put_pricing(State(app): State<Arc<App>>, body: axum::body::Bytes) -> Response {
    let invalid = || {
        pricing_error(
            StatusCode::BAD_REQUEST,
            "invalid_pricing",
            "Invalid pricing model",
        )
    };
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return invalid();
    };
    let revision = match v.get("revision") {
        None => 0,
        Some(r) => match r.as_i64() {
            Some(n) if n >= 0 => n,
            _ => return invalid(),
        },
    };
    let Ok(model) = pricing::normalize_model(&v) else {
        return invalid();
    };
    write_pricing(app, None, move |state| {
        pricing::mutate(state, revision, |models| {
            pricing::upsert(models, model);
            Ok(())
        })
    })
    .await
}

/// Go SyncPricingModels: imports BaseLLM expressions for the models this instance serves.
async fn sync_pricing(State(app): State<Arc<App>>, body: axum::body::Bytes) -> Response {
    let revision = serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(Value::is_object)
        .and_then(|v| match v.get("revision") {
            None => Some(0),
            Some(r) => r.as_i64().filter(|n| *n >= 0),
        });
    let Some(revision) = revision else {
        return pricing_error(
            StatusCode::BAD_REQUEST,
            "invalid_revision",
            "Pricing revision must be a non-negative integer",
        );
    };
    let targets = app.live.get().price_targets();
    let loaded: Result<(Vec<Value>, Value)> = async {
        let url = std::env::var("CLIPROXY_TEST_BASELLM_URL")
            .unwrap_or_else(|_| pricing::BASELLM_SOURCE.into());
        // A hung source must not hold the management request open forever.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        let mut resp = client.get(url).send().await?.error_for_status()?;
        let mut raw = vec![];
        while let Some(chunk) = resp.chunk().await? {
            raw.extend_from_slice(&chunk);
            ensure!(raw.len() <= 4 << 20, "pricing source exceeds size limit");
        }
        pricing::basellm_models(&raw, &targets)
    }
    .await;
    let (models, summary) = match loaded {
        Ok(v) => v,
        Err(e) => {
            eprintln!("pricing source sync failed: {e:#}");
            return pricing_error(
                StatusCode::BAD_GATEWAY,
                "pricing_sync_failed",
                "Failed to synchronize model pricing",
            );
        }
    };
    write_pricing(app, Some(summary), move |state| {
        pricing::mutate(state, revision, |all| {
            models.into_iter().for_each(|m| pricing::upsert(all, m));
            Ok(())
        })
    })
    .await
}

async fn delete_pricing(
    State(app): State<Arc<App>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(revision) = q
        .get("revision")
        .and_then(|r| r.trim().parse::<i64>().ok())
        .filter(|r| *r >= 0)
    else {
        return pricing_error(
            StatusCode::BAD_REQUEST,
            "invalid_revision",
            "Pricing revision must be a non-negative integer",
        );
    };
    let key = |k: &str| {
        q.get(k)
            .map(|v| v.trim().to_lowercase())
            .unwrap_or_default()
    };
    let (provider, model) = (key("provider"), key("model"));
    if provider.is_empty() || model.is_empty() {
        return pricing_error(
            StatusCode::BAD_REQUEST,
            "invalid_pricing",
            "Invalid pricing model",
        );
    }
    write_pricing(app, None, move |state| {
        pricing::mutate(state, revision, |models| {
            let before = models.len();
            models
                .retain(|m| !(m["provider"] == provider.as_str() && m["model"] == model.as_str()));
            anyhow::ensure!(models.len() < before, pricing::NotFound);
            Ok(())
        })
    })
    .await
}

fn auth_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".json"))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Reloads the proxy and management settings when the config, the auth file set, or an auth file's token changes.
/// The listener address and TLS settings still need a restart.
async fn watch(
    path: PathBuf,
    live: Arc<proxy::Live>,
    app: Arc<App>,
    recorder: Arc<usage::Recorder>,
) {
    let stamp = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut seen = (stamp(&path), auth_names(live.get().auth_dir()));
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let now = (stamp(&path), auth_names(live.get().auth_dir()));
        if now == seen && !live.get().auth_rotated_externally() {
            continue;
        }
        seen = now;
        let reloaded = config::load(&path).and_then(|mut cfg| {
            let management = std::mem::take(&mut cfg.management);
            let next = proxy::Proxy::new(cfg, recorder.clone())?;
            Ok((management, next))
        });
        match reloaded {
            Ok((management, next)) => {
                *app.secret.write().unwrap() = management.secret_key;
                app.remote.store(
                    management.allow_remote,
                    std::sync::atomic::Ordering::Relaxed,
                );
                live.replace(next);
                eprintln!("configuration reloaded");
            }
            Err(err) => eprintln!(
                "configuration reload failed, keeping the previous configuration: {err:#}"
            ),
        }
    }
}

async fn asset(uri: hyper::Uri) -> Response {
    let path = match uri.path() {
        "/management.html" => "index.html",
        s => s.trim_start_matches('/'),
    };
    let Some(file) = WEB.get_file(path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("js") => "text/javascript",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        _ => "text/html; charset=utf-8",
    };
    let headers = [
        (header::CONTENT_TYPE, mime),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    ];
    (headers, file.contents()).into_response()
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut path = PathBuf::from("config.yaml");
    let mut snapshot = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--config") => path = args.next().context("missing config path")?.into(),
            Some("--payload-oracle") => {
                return payload::oracle(&PathBuf::from(args.next().context("missing cases path")?));
            }
            Some("--pricing-oracle") => {
                return pricing::oracle(&PathBuf::from(args.next().context("missing cases path")?));
            }
            Some("--translate-oracle") => {
                return translate::oracle(&PathBuf::from(
                    args.next().context("missing cases path")?,
                ));
            }
            Some("--import-bbolt") => {
                snapshot = Some(PathBuf::from(args.next().context("missing snapshot path")?))
            }
            _ => bail!("usage: cliproxy [--config config.yaml] [--import-bbolt kv.db]"),
        }
    }
    let mut cfg = config::load(&path)?;
    let db_path = path.with_extension("sqlite3");
    ensure!(path != db_path, "config path must not end with .sqlite3");
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&db_path)?;
    }
    let mut db = store::open(&db_path)?;
    if let Some(file) = snapshot {
        println!("Imported {} records", import::snapshot(&mut db, &file)?);
        return Ok(());
    }
    let catalog: usage::SharedCatalog = Arc::new(std::sync::RwLock::new(Arc::new(
        usage::Catalog::load(&store::pricing(&db)?),
    )));
    drop(db);
    let recorder = Arc::new(usage::Recorder::start(&db_path, catalog.clone())?);
    let management = std::mem::take(&mut cfg.management);
    let tls = std::mem::take(&mut cfg.tls);
    let (cfg_host, cfg_port) = (std::mem::take(&mut cfg.host), cfg.port);
    let live = Arc::new(proxy::Live::new(proxy::Proxy::new(cfg, recorder.clone())?));
    let refresher = live.clone();
    tokio::spawn(async move {
        loop {
            refresher.get().refresh_due().await;
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });

    let env_secret = std::env::var("MANAGEMENT_PASSWORD").unwrap_or_default();
    let state = Arc::new(App {
        path: db_path,
        secret: std::sync::RwLock::new(management.secret_key),
        env_secret,
        remote: management.allow_remote.into(),
        work: Arc::new(Semaphore::new(8)),
        fails: Mutex::default(),
        catalog,
        live: live.clone(),
    });
    let mut app = Router::new().route("/healthz", get(|| async { Json(json!({"status": "ok"})) }));
    tokio::spawn(watch(path.clone(), live.clone(), state.clone(), recorder));
    {
        let admin = Router::new()
            .route("/usage/summary", get(summary))
            .route("/usage/events", get(events))
            .route(
                "/pricing/models",
                get(|State(app): State<Arc<App>>| query(app, store::pricing))
                    .put(put_pricing)
                    .delete(delete_pricing),
            )
            .route("/pricing/models/sync", post(sync_pricing))
            .route_layer(middleware::from_fn_with_state(state.clone(), auth))
            .with_state(state);
        app = app.nest("/v8/management/observability", admin);
    }
    let v1 = Router::new()
        .route("/models", get(proxy::models))
        .route("/chat/completions", post(proxy::chat))
        .route("/responses", post(proxy::responses))
        .route_layer(middleware::from_fn_with_state(live.clone(), proxy::auth))
        .with_state(live);
    app = app.nest("/v1", v1);
    if !management.disable_control_panel {
        app = app
            .route("/management.html", get(asset))
            .route("/assets/{*rest}", get(asset));
    }
    // Empty host binds every interface like Go; [::] is dual-stack on Linux.
    let host = match cfg_host.as_str() {
        "" => "::",
        "localhost" => "127.0.0.1",
        s => s,
    };
    let addr = SocketAddr::new(host.parse().context("invalid server.host")?, cfg_port);
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    eprintln!("listening on {addr}");
    if tls.enable {
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(tls.cert, tls.key).await?;
        axum_server::bind_rustls(addr, tls).serve(service).await?;
    } else {
        axum_server::bind(addr).serve(service).await?;
    }
    Ok(())
}
