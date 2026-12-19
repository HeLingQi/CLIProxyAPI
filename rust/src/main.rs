mod import;
mod store;

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{ConnectInfo, Query, Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use hyper::{StatusCode, header};
use include_dir::{Dir, include_dir};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use serde_yaml_ng::{Mapping, Value as Yaml};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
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
    secret: String,
    env_secret: String,
    remote: bool,
    work: Arc<Semaphore>,
    fails: Mutex<HashMap<IpAddr, Fail>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
struct Management {
    secret_key: String,
    allow_remote: bool,
    disable_control_panel: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Tls {
    enable: bool,
    cert: String,
    key: String,
}

#[derive(Deserialize)]
struct Config {
    host: String,
    port: u16,
    management: Management,
    tls: Tls,
}

fn config(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let yaml: Yaml = serde_yaml_ng::from_str(&text).map_err(|_| anyhow::anyhow!("invalid YAML"))?;
    ensure!(yaml.is_mapping(), "expected YAML mapping");
    if let Some(version) = yaml.get("config-version") {
        ensure!(version.as_u64() == Some(8), "unsupported config-version");
    }
    // A present v8 field wins over its legacy spelling, as in Go.
    let mut flat = Mapping::new();
    for (key, default) in [
        ("host", Yaml::String(String::new())),
        ("port", Yaml::Number(8317.into())),
        ("tls", Yaml::Mapping(Mapping::new())),
    ] {
        let value = yaml["server"]
            .get(key)
            .or_else(|| yaml.get(key))
            .cloned()
            .unwrap_or(default);
        flat.insert(key.into(), value);
    }
    let mut management = Mapping::new();
    for name in ["remote-management", "management"] {
        if let Some(v) = yaml.get(name) {
            management.extend(
                v.as_mapping()
                    .context("invalid management section")?
                    .clone(),
            );
        }
    }
    flat.insert("management".into(), Yaml::Mapping(management));
    for proxies in [&yaml["server"]["trusted-proxies"], &yaml["trusted-proxies"]] {
        ensure!(
            proxies.as_sequence().is_none_or(Vec::is_empty),
            "trusted proxies are not supported yet"
        );
    }
    for kv in [
        &yaml["server"]["kv-store"]["disabled"],
        &yaml["kv-store"]["disabled"],
    ] {
        ensure!(
            kv.as_bool() != Some(true),
            "disabled storage is not supported"
        );
    }
    let c: Config = serde_yaml_ng::from_value(Yaml::Mapping(flat))
        .map_err(|_| anyhow::anyhow!("invalid server or management settings"))?;
    ensure!(c.port > 0, "invalid port");
    if c.management.secret_key.starts_with("$2") {
        let parts = c
            .management
            .secret_key
            .parse::<bcrypt::HashParts>()
            .map_err(|_| anyhow::anyhow!("invalid bcrypt hash"))?;
        ensure!(parts.get_cost() <= 16, "bcrypt cost exceeds 16");
    }
    Ok(c)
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
    if !app.remote && !ip.is_loopback() {
        return deny(StatusCode::FORBIDDEN, "remote management disabled");
    }
    let provided = provided_key(req.headers());
    let ok = if provided.is_empty() {
        false
    } else if !app.env_secret.is_empty() && same(&provided, &app.env_secret) {
        true
    } else if app.secret.starts_with("$2") {
        let Ok(permit) = app.work.clone().try_acquire_owned() else {
            return deny(StatusCode::TOO_MANY_REQUESTS, "management is busy");
        };
        let (secret, key) = (app.secret.clone(), provided.clone());
        spawn_blocking(move || {
            let _permit = permit;
            bcrypt::verify(key, &secret).unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    } else {
        !app.secret.is_empty() && same(&provided, &app.secret)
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
            Some("--import-bbolt") => {
                snapshot = Some(PathBuf::from(args.next().context("missing snapshot path")?))
            }
            _ => bail!("usage: cliproxy [--config config.yaml] [--import-bbolt kv.db]"),
        }
    }
    let cfg = config(&path)?;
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
    drop(db);

    let env_secret = std::env::var("MANAGEMENT_PASSWORD").unwrap_or_default();
    let enabled = !(cfg.management.secret_key.is_empty() && env_secret.is_empty());
    let state = Arc::new(App {
        path: db_path,
        secret: cfg.management.secret_key,
        env_secret,
        remote: cfg.management.allow_remote,
        work: Arc::new(Semaphore::new(8)),
        fails: Mutex::default(),
    });
    let mut app = Router::new().route("/healthz", get(|| async { Json(json!({"status": "ok"})) }));
    if enabled {
        let admin = Router::new()
            .route("/usage/summary", get(summary))
            .route("/usage/events", get(events))
            .route(
                "/pricing/models",
                get(|State(app): State<Arc<App>>| query(app, store::pricing)),
            )
            .route_layer(middleware::from_fn_with_state(state.clone(), auth))
            .with_state(state);
        app = app.nest("/v8/management/observability", admin);
    }
    if !cfg.management.disable_control_panel {
        app = app
            .route("/management.html", get(asset))
            .route("/assets/{*rest}", get(asset));
    }
    // Empty host binds every interface like Go; [::] is dual-stack on Linux.
    let host = match cfg.host.as_str() {
        "" => "::",
        "localhost" => "127.0.0.1",
        s => s,
    };
    let addr = SocketAddr::new(host.parse().context("invalid server.host")?, cfg.port);
    let service = app.into_make_service_with_connect_info::<SocketAddr>();
    eprintln!("listening on {addr}");
    if cfg.tls.enable {
        let tls =
            axum_server::tls_rustls::RustlsConfig::from_pem_file(cfg.tls.cert, cfg.tls.key).await?;
        axum_server::bind_rustls(addr, tls).serve(service).await?;
    } else {
        axum_server::bind(addr).serve(service).await?;
    }
    Ok(())
}
