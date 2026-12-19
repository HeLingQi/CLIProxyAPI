use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_yaml_ng::{Mapping, Value as Yaml};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Management {
    pub secret_key: String,
    pub allow_remote: bool,
    pub disable_control_panel: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Tls {
    pub enable: bool,
    pub cert: String,
    pub key: String,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// OpenAI-compatible Chat Completions upstream.
    Compat,
    /// Codex Responses upstream.
    Codex,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Strategy {
    RoundRobin,
    Weighted,
    FillFirst,
}

/// Go request-scoped-errors rule; regexes are compiled once, invalid ones skipped as in Go.
pub struct ErrorRule {
    pub status: u16,
    pub matches: Vec<String>,
    pub regexes: Vec<regex::Regex>,
    /// Try the next credential instead of returning the error.
    pub next: bool,
    pub cooldown: bool,
}

impl ErrorRule {
    pub fn hits(&self, status: u16, body: &str) -> bool {
        self.status == status
            && (self
                .matches
                .iter()
                .any(|m| !m.is_empty() && body.contains(m.as_str()))
                || self.regexes.iter().any(|r| r.is_match(body)))
    }
}

/// One upstream key with its group settings already inherited.
pub struct Cred {
    pub provider: String,
    pub kind: Kind,
    pub base_url: String,
    pub api_key: String,
    pub headers: Vec<(String, String)>,
    pub prefix: String,
    pub weight: u64,
    pub proxy_url: String,
    /// (client alias, upstream name); empty means the built-in Codex catalog.
    pub models: Vec<(String, String)>,
    pub excluded: Vec<String>,
    pub retry: Option<u32>,
    pub disable_cooling: Option<bool>,
    pub cloak: bool,
    pub error_rules: Vec<ErrorRule>,
    /// File-backed OAuth token; None for configured API keys.
    pub oauth: Option<Arc<crate::oauth::OAuth>>,
}

impl Cred {
    /// Stable across reloads: cooldowns follow the same key or auth file.
    pub fn identity(&self) -> String {
        let file = self
            .oauth
            .as_ref()
            .map(|o| o.path.display().to_string())
            .unwrap_or_default();
        format!(
            "{}|{}|{}|{file}",
            self.provider, self.base_url, self.api_key
        )
    }
}

pub struct Routing {
    pub strategy: Strategy,
    pub force_prefix: bool,
    pub retry: u32,
    pub max_creds: usize,
    pub max_wait: Duration,
    pub disable_cooling: bool,
    pub transient: Option<Duration>,
    pub session_affinity: bool,
    pub affinity_ttl: Duration,
}

pub struct Config {
    pub host: String,
    pub port: u16,
    pub management: Management,
    pub tls: Tls,
    pub access_keys: Vec<String>,
    pub creds: Vec<Cred>,
    pub routing: Routing,
    pub proxy_url: String,
    pub body_limit: usize,
    pub auth_dir: PathBuf,
    pub passthrough_headers: bool,
    pub nonstream_keepalive: Duration,
    pub payload: crate::payload::Payload,
}

#[derive(Deserialize)]
struct Server {
    host: String,
    port: u16,
    management: Management,
    tls: Tls,
}

/// First present, non-null value among v8 and legacy spellings (v8 listed first wins).
fn get<'a>(y: &'a Yaml, paths: &[&[&str]]) -> Option<&'a Yaml> {
    paths.iter().find_map(|p| {
        p.iter()
            .try_fold(y, |v, k| v.get(*k))
            .filter(|v| !v.is_null())
    })
}

pub(crate) fn text(v: Option<&Yaml>) -> String {
    v.and_then(Yaml::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Go duration strings such as "1h", "90s", "1h30m".
fn duration(text: &str) -> Result<Duration> {
    let mut total = 0f64;
    let mut rest = text.trim();
    ensure!(!rest.is_empty(), "empty duration");
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .with_context(|| format!("invalid duration {text:?}"))?;
        let value: f64 = rest[..n]
            .parse()
            .with_context(|| format!("invalid duration {text:?}"))?;
        let unit_len = rest[n..]
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(rest.len() - n);
        total += value
            * match &rest[n..n + unit_len] {
                "h" => 3600.0,
                "m" => 60.0,
                "s" => 1.0,
                "ms" => 0.001,
                unit => bail!("invalid duration unit {unit:?}"),
            };
        rest = &rest[n + unit_len..];
    }
    Ok(Duration::from_secs_f64(total))
}

fn int(v: Option<&Yaml>, what: &str) -> Result<Option<i64>> {
    v.map(|v| {
        v.as_i64()
            .with_context(|| format!("{what} must be an integer"))
    })
    .transpose()
}

fn strings(v: Option<&Yaml>, what: &str) -> Result<Vec<String>> {
    match v {
        None => Ok(vec![]),
        Some(Yaml::Sequence(s)) => s
            .iter()
            .map(|x| {
                x.as_str()
                    .map(|s| s.trim().to_owned())
                    .with_context(|| format!("{what} must contain strings"))
            })
            .collect(),
        Some(_) => bail!("{what} must be a list"),
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let yaml: Yaml = serde_yaml_ng::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid YAML"))?;
    ensure!(yaml.is_mapping(), "expected YAML mapping");
    if let Some(version) = yaml.get("config-version") {
        ensure!(version.as_u64() == Some(8), "unsupported config-version");
    }
    let mut flat = Mapping::new();
    for (key, default) in [
        ("host", Yaml::String(String::new())),
        ("port", Yaml::Number(8317.into())),
        ("tls", Yaml::Mapping(Mapping::new())),
    ] {
        flat.insert(
            key.into(),
            get(&yaml, &[&["server", key], &[key]])
                .cloned()
                .unwrap_or(default),
        );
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
    for p in [&yaml["server"]["trusted-proxies"], &yaml["trusted-proxies"]] {
        ensure!(
            p.as_sequence().is_none_or(Vec::is_empty),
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
    let server: Server = serde_yaml_ng::from_value(Yaml::Mapping(flat))
        .map_err(|_| anyhow::anyhow!("invalid server or management settings"))?;
    ensure!(server.port > 0, "invalid port");
    if server.management.secret_key.starts_with("$2") {
        let parts = server
            .management
            .secret_key
            .parse::<bcrypt::HashParts>()
            .map_err(|_| anyhow::anyhow!("invalid bcrypt hash"))?;
        ensure!(parts.get_cost() <= 16, "bcrypt cost exceeds 16");
    }

    // v8 keeps client keys under access; legacy used a root list of strings.
    let access = get(&yaml, &[&["access", "api-keys"]])
        .or_else(|| yaml.get("api-keys").filter(|v| v.is_sequence()));
    let cloak_off = get(
        &yaml,
        &[
            &["upstream", "codex", "disable-codex-cloaking"],
            &["codex", "disable-codex-cloaking"],
        ],
    )
    .and_then(Yaml::as_bool)
    .unwrap_or(false);
    let mut creds = groups(
        &yaml,
        Kind::Compat,
        "openai-compatibility",
        "openai-compatibility",
        cloak_off,
    )?;
    creds.extend(groups(
        &yaml,
        Kind::Codex,
        "codex",
        "codex-api-key",
        cloak_off,
    )?);
    let dir = Some(text(get(&yaml, &[&["oauth", "auth-dir"], &["auth-dir"]])))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "~/.cli-proxy-api".into());
    let auth_dir = match dir.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(dir),
    };
    for (oauth, file) in crate::oauth::load_dir(&auth_dir)? {
        creds.push(Cred {
            provider: "codex".into(),
            kind: Kind::Codex,
            base_url: if file.base_url.is_empty() {
                "https://chatgpt.com/backend-api/codex".into()
            } else {
                file.base_url
            },
            api_key: String::new(),
            headers: vec![],
            prefix: file.prefix,
            weight: file.weight,
            proxy_url: file.proxy_url,
            models: vec![],
            excluded: vec![],
            retry: None,
            disable_cooling: None,
            cloak: !cloak_off,
            error_rules: vec![],
            oauth: Some(Arc::new(oauth)),
        });
    }

    let strategy = match text(get(&yaml, &[&["routing", "strategy"]])).as_str() {
        "" | "round-robin" => Strategy::RoundRobin,
        "weighted-round-robin" => Strategy::Weighted,
        "fill-first" => Strategy::FillFirst,
        other => bail!("unsupported routing.strategy {other:?}"),
    };
    let transient = int(
        get(
            &yaml,
            &[
                &["routing", "cooldown", "transient-error-cooldown-seconds"],
                &["transient-error-cooldown-seconds"],
            ],
        ),
        "transient-error-cooldown-seconds",
    )?
    .unwrap_or(0);
    let routing = Routing {
        strategy,
        force_prefix: get(
            &yaml,
            &[&["routing", "force-model-prefix"], &["force-model-prefix"]],
        )
        .and_then(Yaml::as_bool)
        .unwrap_or(false),
        retry: int(
            get(
                &yaml,
                &[&["routing", "retry", "request-retry"], &["request-retry"]],
            ),
            "request-retry",
        )?
        .unwrap_or(3)
        .max(0) as u32,
        max_creds: int(
            get(
                &yaml,
                &[
                    &["routing", "retry", "max-retry-credentials"],
                    &["max-retry-credentials"],
                ],
            ),
            "max-retry-credentials",
        )?
        .unwrap_or(0)
        .max(0) as usize,
        max_wait: Duration::from_secs(
            int(
                get(
                    &yaml,
                    &[
                        &["routing", "retry", "max-retry-interval"],
                        &["max-retry-interval"],
                    ],
                ),
                "max-retry-interval",
            )?
            .unwrap_or(30)
            .max(0) as u64,
        ),
        disable_cooling: get(
            &yaml,
            &[
                &["routing", "cooldown", "disable-cooling"],
                &["disable-cooling"],
            ],
        )
        .and_then(Yaml::as_bool)
        .unwrap_or(false),
        // Go: 0 keeps the legacy 60 seconds, negative disables transient cooldowns.
        transient: match transient {
            0 => Some(Duration::from_secs(60)),
            n if n < 0 => None,
            n => Some(Duration::from_secs(n as u64)),
        },
        session_affinity: get(
            &yaml,
            &[&["routing", "session-affinity"], &["session-affinity"]],
        )
        .and_then(Yaml::as_bool)
        .unwrap_or(false),
        affinity_ttl: duration(
            &Some(text(get(
                &yaml,
                &[
                    &["routing", "session-affinity-ttl"],
                    &["session-affinity-ttl"],
                ],
            )))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "1h".into()),
        )?,
    };
    let body_limit = int(
        get(&yaml, &[&["server", "max-request-body-bytes"]]),
        "max-request-body-bytes",
    )?
    .unwrap_or(0)
    .max(0) as usize;
    Ok(Config {
        host: server.host,
        port: server.port,
        management: server.management,
        tls: server.tls,
        access_keys: strings(access, "access.api-keys")?,
        creds,
        routing,
        proxy_url: text(get(&yaml, &[&["requests", "proxy-url"], &["proxy-url"]])),
        body_limit,
        auth_dir,
        passthrough_headers: get(
            &yaml,
            &[
                &["requests", "passthrough-headers"],
                &["passthrough-headers"],
            ],
        )
        .and_then(Yaml::as_bool)
        .unwrap_or(false),
        nonstream_keepalive: Duration::from_secs(
            int(
                get(
                    &yaml,
                    &[
                        &["requests", "nonstream-keepalive-interval"],
                        &["nonstream-keepalive-interval"],
                    ],
                ),
                "nonstream-keepalive-interval",
            )?
            .unwrap_or(0)
            .max(0) as u64,
        ),
        payload: crate::payload::Payload::parse(get(
            &yaml,
            &[&["requests", "payload"], &["payload"]],
        ))?,
    })
}

fn error_rules(v: Option<&Yaml>) -> Result<Vec<ErrorRule>> {
    let mut out = vec![];
    for r in v.and_then(Yaml::as_sequence).into_iter().flatten() {
        let (next, cooldown) = match text(r.get("action")).as_str() {
            "stop" => (false, false),
            "stop-and-cooldown" => (false, true),
            "continue" => (true, false),
            "continue-and-cooldown" => (true, true),
            other => bail!("request-scoped-errors: unsupported action {other:?}"),
        };
        let regexes = strings(r.get("match-regexr"), "match-regexr")?
            .iter()
            .filter(|p| !p.is_empty())
            .filter_map(|p| regex::Regex::new(p).ok())
            .collect();
        let status = int(r.get("status"), "status")?.unwrap_or(0);
        let rule = ErrorRule {
            status: u16::try_from(status).unwrap_or(0),
            matches: strings(r.get("match"), "match")?,
            regexes,
            next,
            cooldown,
        };
        // Go ignores rules without a status or without any pattern.
        if rule.status > 0 && (!rule.matches.is_empty() || !rule.regexes.is_empty()) {
            out.push(rule);
        }
    }
    Ok(out)
}

fn groups(yaml: &Yaml, kind: Kind, v8: &str, legacy: &str, cloak_off: bool) -> Result<Vec<Cred>> {
    let Some(list) = get(yaml, &[&["api-keys", v8], &[legacy]]) else {
        return Ok(vec![]);
    };
    let list = list
        .as_sequence()
        .with_context(|| format!("{v8} must be a list"))?;
    let mut out = vec![];
    for g in list {
        if g.get("disabled").and_then(Yaml::as_bool) == Some(true) {
            continue;
        }
        let name = text(g.get("name"));
        let provider = match kind {
            Kind::Codex => "codex".to_owned(),
            Kind::Compat if name.is_empty() => "openai-compatibility".to_owned(),
            Kind::Compat => name.to_lowercase(),
        };
        // Legacy codex-api-key entries are a single key each; legacy compat used api-key-entries or a string list.
        let keys: Vec<&Yaml> = match g
            .get("keys")
            .or_else(|| g.get("api-key-entries"))
            .or_else(|| g.get("api-keys"))
        {
            Some(Yaml::Sequence(k)) => k.iter().collect(),
            Some(_) => bail!("{v8} {name:?}: keys must be a list"),
            None => vec![g],
        };
        for k in keys {
            // A key-level non-null value overrides the group value.
            let field = |f: &str| {
                k.get(f)
                    .filter(|v| !v.is_null())
                    .or_else(|| g.get(f).filter(|v| !v.is_null()))
            };
            let api_key = k
                .as_str()
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|| text(k.get("api-key")));
            let mut base_url = text(field("base-url")).trim_end_matches('/').to_owned();
            if base_url.is_empty() {
                ensure!(
                    kind == Kind::Codex,
                    "openai-compatibility {name:?} requires base-url"
                );
                base_url = "https://chatgpt.com/backend-api/codex".into();
            }
            ensure!(
                base_url.starts_with("http://") || base_url.starts_with("https://"),
                "{v8} {name:?}: invalid base-url"
            );
            ensure!(
                kind == Kind::Compat || !api_key.is_empty(),
                "codex API key entries require api-key"
            );
            let mut models = vec![];
            if let Some(list) = field("models") {
                for m in list
                    .as_sequence()
                    .with_context(|| format!("{v8} {name:?}: models must be a list"))?
                {
                    let upstream = text(m.get("name"));
                    ensure!(
                        !upstream.is_empty(),
                        "{v8} {name:?}: model name is required"
                    );
                    let alias = Some(text(m.get("alias")))
                        .filter(|a| !a.is_empty())
                        .unwrap_or_else(|| upstream.clone());
                    models.push((alias, upstream));
                }
            }
            let mut headers = vec![];
            if let Some(map) = field("headers") {
                for (hk, hv) in map
                    .as_mapping()
                    .with_context(|| format!("{v8} {name:?}: headers must be a mapping"))?
                {
                    let (Some(hk), Some(hv)) = (hk.as_str(), hv.as_str()) else {
                        bail!("{v8} {name:?}: header values must be strings")
                    };
                    headers.push((hk.to_owned(), hv.to_owned()));
                }
            }
            let weight = int(field("weight"), "weight")?.unwrap_or(1);
            ensure!(weight <= 1_000_000, "weight exceeds 1,000,000");
            out.push(Cred {
                provider: provider.clone(),
                kind,
                base_url,
                api_key,
                headers,
                prefix: text(field("prefix")).trim_matches('/').to_owned(),
                weight: weight.max(0) as u64,
                proxy_url: text(field("proxy-url")),
                models,
                excluded: strings(field("excluded-models"), "excluded-models")?,
                retry: int(field("request-retry"), "request-retry")?
                    .filter(|n| *n >= 0)
                    .map(|n| n as u32),
                disable_cooling: field("disable-cooling").and_then(Yaml::as_bool),
                cloak: kind == Kind::Codex
                    && !cloak_off
                    && field("disable-codex-cloaking").and_then(Yaml::as_bool) != Some(true),
                error_rules: error_rules(field("request-scoped-errors"))?,
                oauth: None,
            });
        }
    }
    Ok(out)
}
