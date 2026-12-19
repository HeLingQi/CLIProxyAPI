//! Codex OAuth credentials from the Go auth directory: load, refresh before expiry, persist rotations.

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
    time::{Duration, Instant},
};

const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Go CodexOuterRefreshLead.
const REFRESH_LEAD: ChronoDuration = ChronoDuration::hours(96);
const FAILURE_BACKOFF: Duration = Duration::from_secs(300);
/// Go treats these refresh failures as final for the current refresh token.
const FINAL_ERRORS: [&str; 5] = [
    "refresh_token_reused",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "token_revoked",
    "invalid_grant",
];

struct Token {
    access: String,
    refresh: String,
    account_id: String,
    expires: Option<DateTime<Utc>>,
}

pub struct OAuth {
    pub path: PathBuf,
    pub name: String,
    token: RwLock<Token>,
    refreshing: tokio::sync::Mutex<()>,
    retry_at: Mutex<Option<Instant>>,
}

/// File fields that apply to routing (Go auth JSON).
pub struct FileSettings {
    pub base_url: String,
    pub prefix: String,
    pub proxy_url: String,
    pub weight: u64,
}

fn jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn str_field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default().trim()
}

/// Loads enabled Codex OAuth files; others (other providers, SIWC, disabled) are skipped.
pub fn load_dir(dir: &Path) -> Result<Vec<(OAuth, FileSettings)>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(vec![]);
    };
    let mut out = vec![];
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    paths.sort();
    for path in paths {
        let v: Value = match std::fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice(&b)?))
        {
            Ok(v) => v,
            Err(err) => {
                eprintln!("skip auth file {}: {err}", path.display());
                continue;
            }
        };
        if str_field(&v, "type") != "codex" || v["disabled"] == true {
            continue;
        }
        if v["use_siwc"] == true {
            eprintln!(
                "skip {}: SIWC credentials are not supported yet",
                path.display()
            );
            continue;
        }
        if str_field(&v, "access_token").is_empty() && str_field(&v, "refresh_token").is_empty() {
            eprintln!("skip {}: no tokens", path.display());
            continue;
        }
        let expires = DateTime::parse_from_rfc3339(str_field(&v, "expired"))
            .ok()
            .map(|t| t.with_timezone(&Utc));
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let settings = FileSettings {
            base_url: str_field(&v, "base_url").trim_end_matches('/').to_owned(),
            prefix: str_field(&v, "prefix").trim_matches('/').to_owned(),
            proxy_url: str_field(&v, "proxy_url").to_owned(),
            weight: v["weight"].as_u64().unwrap_or(1).min(1_000_000),
        };
        let token = Token {
            access: str_field(&v, "access_token").to_owned(),
            refresh: str_field(&v, "refresh_token").to_owned(),
            account_id: str_field(&v, "account_id").to_owned(),
            expires,
        };
        out.push((
            OAuth {
                path,
                name,
                token: RwLock::new(token),
                refreshing: Default::default(),
                retry_at: Mutex::new(None),
            },
            settings,
        ));
    }
    Ok(out)
}

impl OAuth {
    /// (access token, ChatGPT account id).
    pub fn credentials(&self) -> (String, String) {
        let t = self.token.read().unwrap();
        (t.access.clone(), t.account_id.clone())
    }

    /// True when someone else replaced the file's refresh token (operator re-login); our own writes match memory.
    pub fn disk_rotated(&self) -> bool {
        let on_disk = std::fs::read(&self.path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        on_disk.is_none_or(|v| str_field(&v, "refresh_token") != self.token.read().unwrap().refresh)
    }

    pub fn due(&self, now: DateTime<Utc>) -> bool {
        let t = self.token.read().unwrap();
        let backoff = self
            .retry_at
            .lock()
            .unwrap()
            .is_some_and(|r| Instant::now() < r);
        !t.refresh.is_empty()
            && !backoff
            && (t.access.is_empty() || t.expires.is_none_or(|e| e - now <= REFRESH_LEAD))
    }

    /// Refreshes once at a time; the rotated refresh token is written before the new access token is used.
    pub async fn refresh(&self, client: &reqwest::Client) -> Result<()> {
        let _guard = self.refreshing.lock().await;
        let refresh_token = self.token.read().unwrap().refresh.clone();
        ensure!(!refresh_token.is_empty(), "no refresh token");
        let url =
            std::env::var("CLIPROXY_TEST_CODEX_TOKEN_URL").unwrap_or_else(|_| TOKEN_URL.into());
        let form = [
            ("client_id", CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
            ("scope", "openid profile email"),
        ];
        let result = async {
            let resp = client
                .post(url)
                .header("Accept", "application/json")
                .form(&form)
                .send()
                .await?;
            let status = resp.status();
            let body = resp.text().await?;
            if !status.is_success() {
                bail!(
                    "token refresh failed with status {}: {}",
                    status.as_u16(),
                    body.chars().take(300).collect::<String>()
                );
            }
            let v: Value = serde_json::from_str(&body).context("invalid refresh response")?;
            let (access, refresh, expires_in) = (
                str_field(&v, "access_token"),
                str_field(&v, "refresh_token"),
                v["expires_in"].as_i64().unwrap_or(0),
            );
            ensure!(
                !access.is_empty() && !refresh.is_empty() && expires_in > 0,
                "incomplete refresh response"
            );
            Ok(v)
        }
        .await;
        let v = match result {
            Ok(v) => v,
            Err(err) => {
                // Final errors wait for an operator to replace the file; others retry after the Go backoff.
                let wait = if FINAL_ERRORS.iter().any(|e| err.to_string().contains(e)) {
                    Duration::from_secs(1800)
                } else {
                    FAILURE_BACKOFF
                };
                *self.retry_at.lock().unwrap() = Some(Instant::now() + wait);
                return Err(err);
            }
        };
        let now = Utc::now();
        let claims = jwt_claims(str_field(&v, "id_token")).unwrap_or(Value::Null);
        let auth = &claims["https://api.openai.com/auth"];
        let account_id = Some(str_field(auth, "chatgpt_account_id"))
            .filter(|a| !a.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.token.read().unwrap().account_id.clone());
        let expires = now + ChronoDuration::seconds(v["expires_in"].as_i64().unwrap_or(0));
        let mut file: Value = serde_json::from_slice(&std::fs::read(&self.path)?)?;
        file["access_token"] = v["access_token"].clone();
        file["refresh_token"] = v["refresh_token"].clone();
        if !str_field(&v, "id_token").is_empty() {
            file["id_token"] = v["id_token"].clone();
        }
        file["account_id"] = json!(account_id);
        if let Some(email) = claims["email"].as_str().filter(|e| !e.is_empty()) {
            file["email"] = json!(email);
        }
        file["expired"] = json!(expires.to_rfc3339_opts(SecondsFormat::Secs, true));
        file["last_refresh"] = json!(now.to_rfc3339_opts(SecondsFormat::Secs, true));
        write_atomic(&self.path, &serde_json::to_vec_pretty(&file)?)?;
        *self.token.write().unwrap() = Token {
            access: str_field(&v, "access_token").into(),
            refresh: str_field(&v, "refresh_token").into(),
            account_id,
            expires: Some(expires),
        };
        *self.retry_at.lock().unwrap() = None;
        Ok(())
    }
}

/// Write-then-rename so a crash never leaves a half-written credential.
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().context("auth file has no directory")?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_account_from_id_token() {
        use base64::Engine;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            br#"{"email":"a@b.c","https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#,
        );
        let claims = jwt_claims(&format!("h.{payload}.s")).unwrap();
        assert_eq!(
            claims["https://api.openai.com/auth"]["chatgpt_account_id"],
            "acct-1"
        );
        assert_eq!(claims["email"], "a@b.c");
    }
}
