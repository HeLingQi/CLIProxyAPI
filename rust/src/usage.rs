use crate::store::FIELDS;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    },
};

#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Tokens {
    pub input: i64,
    pub output: i64,
    pub reasoning: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub total: i64,
}

impl Tokens {
    /// Reads Chat Completions or Responses usage objects.
    pub fn from_usage(u: &Value) -> Option<Tokens> {
        let n = |paths: &[&str]| {
            paths
                .iter()
                .find_map(|p| u.pointer(p).and_then(Value::as_i64))
                .unwrap_or(0)
                .max(0)
        };
        if !u.is_object() {
            return None;
        }
        let input = n(&["/prompt_tokens", "/input_tokens"]);
        let output = n(&["/completion_tokens", "/output_tokens"]);
        let total = n(&["/total_tokens"]);
        Some(Tokens {
            input,
            output,
            reasoning: n(&[
                "/completion_tokens_details/reasoning_tokens",
                "/output_tokens_details/reasoning_tokens",
            ]),
            cache_read: n(&[
                "/prompt_tokens_details/cached_tokens",
                "/input_tokens_details/cached_tokens",
            ]),
            cache_write: 0,
            total: if total > 0 { total } else { input + output },
        })
    }
}

pub struct Record {
    pub at: DateTime<Utc>,
    pub provider: String,
    pub model: String,
    pub alias: String,
    pub response_model: String,
    pub api_key: String,
    pub auth_id: String,
    pub auth_index: String,
    pub auth_type: &'static str,
    pub failed: bool,
    pub status: i64,
    pub latency_ms: i64,
    pub ttft_ms: i64,
    pub tokens: Tokens,
}

pub fn fingerprint(key: &str) -> String {
    format!(
        "sha256:{}",
        &format!("{:x}", Sha256::digest(key.trim()))[..16]
    )
}

/// Same masking as Go MaskAPIKey (byte-based; keys are ASCII).
pub fn mask(key: &str) -> String {
    let k = key.trim();
    let tail = |n: usize| &k[k.len() - n..];
    match k.len() {
        0 => String::new(),
        1..=3 => "***".into(),
        4..=8 => format!("{}...{}", &k[..1], tail(1)),
        n if k.starts_with("sk-") && n > 12 => format!("{}...{}", &k[..7], tail(4)),
        _ => format!("{}...{}", &k[..4], tail(4)),
    }
}

struct Price {
    micros: [i64; 4],
    expression: Option<crate::pricing::Expression>,
}

/// The active catalog; price writes swap it so new records use the new revision.
pub type SharedCatalog = Arc<RwLock<Arc<Catalog>>>;

/// Base-price catalog snapshot; expression pricing lands with the pricing write stage.
pub struct Catalog {
    revision: i64,
    prices: HashMap<(String, String), Price>,
}

fn micros(v: &Value) -> Option<i64> {
    let s = v.to_string();
    let (whole, frac) = s.split_once('.').unwrap_or((&s, ""));
    if frac.len() > 6
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    whole
        .parse::<i64>()
        .ok()?
        .checked_mul(1_000_000)?
        .checked_add(format!("{frac:0<6}").parse().ok()?)
}

impl Catalog {
    pub fn load(state: &Value) -> Catalog {
        let mut prices = HashMap::new();
        for m in state["models"].as_array().into_iter().flatten() {
            let key = |k: &str| m[k].as_str().unwrap_or_default().trim().to_lowercase();
            let p = &m["base_prices"];
            let micros = ["input", "output", "cache_read", "cache_write"]
                .map(|k| micros(&p[k]).unwrap_or(-1));
            let expression = m["expression"]
                .as_str()
                .filter(|e| !e.trim().is_empty())
                .and_then(|e| crate::pricing::Expression::compile(e).ok());
            prices.insert(
                (key("provider"), key("model")),
                Price { micros, expression },
            );
        }
        Catalog {
            revision: state["revision"].as_i64().unwrap_or(0),
            prices,
        }
    }

    /// Mirrors Go calculateCost: candidates response model, model, alias; half-up rounding.
    fn quote(&self, r: &Record) -> Option<i64> {
        let provider = r.provider.trim().to_lowercase();
        let price = [&r.response_model, &r.model, &r.alias]
            .into_iter()
            .filter(|m| !m.trim().is_empty())
            .find_map(|m| {
                self.prices
                    .get(&(provider.clone(), m.trim().to_lowercase()))
            })?;
        let t = r.tokens;
        let uncached = t.input - t.cache_read - t.cache_write;
        if let Some(e) = &price.expression {
            // Go Quote: generic cache writes exclude the 1h/12h buckets; len falls back to the input sum.
            // shortcut: thinking is inferred from reasoning tokens only; Go also counts a requested reasoning effort.
            let inputs = crate::pricing::Inputs {
                uncached,
                cache_read: t.cache_read,
                cache_write: t.cache_write,
                output: t.output,
                input_length: if t.input > 0 {
                    t.input
                } else {
                    uncached + t.cache_read + t.cache_write
                },
                thinking: t.reasoning > 0,
                at: Some(r.at),
                ..Default::default()
            };
            return e.evaluate(&inputs).ok().map(|(micros, _)| micros);
        }
        if price.micros.iter().any(|p| *p < 0) {
            return None;
        }
        let [input, output, cache_read, cache_write] = price.micros;
        let mut sum: i64 = 0;
        for (tokens, price) in [
            (uncached, input),
            (t.cache_read, cache_read),
            (t.cache_write, cache_write),
            (t.output, output),
        ] {
            if tokens < 0 {
                return None;
            }
            sum = sum.checked_add(tokens.checked_mul(price)?)?;
        }
        Some(sum.checked_add(500_000)? / 1_000_000)
    }
}

pub struct Recorder {
    tx: SyncSender<Record>,
    dropped: AtomicU64,
}

impl Recorder {
    pub fn start(db_path: &Path, catalog: SharedCatalog) -> Result<Recorder> {
        let db = crate::store::open(db_path)?;
        // Bounded queue: under overload records are dropped rather than blocking requests (as in Go).
        let (tx, rx) = sync_channel(4096);
        std::thread::Builder::new()
            .name("usage-writer".into())
            .spawn(move || writer(db, rx, catalog))?;
        Ok(Recorder {
            tx,
            dropped: AtomicU64::new(0),
        })
    }

    pub fn record(&self, r: Record) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(r) {
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                eprintln!("usage history queue full; dropped {n} records");
            }
        }
    }
}

fn writer(mut db: Connection, rx: Receiver<Record>, catalog: SharedCatalog) {
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        batch.extend(rx.try_iter().take(511));
        let current = catalog.read().unwrap().clone();
        if let Err(err) = write_batch(&mut db, &batch, &current) {
            eprintln!("usage history write failed: {err:#}");
        }
    }
}

fn add_counts(tx: &rusqlite::Transaction, day: &str, fp: &str, delta: &[i64; 14]) -> Result<()> {
    let current: Option<String> = tx
        .query_row(
            "SELECT counters FROM daily WHERE day = ? AND fp = ?",
            params![day, fp],
            |r| r.get(0),
        )
        .optional()?;
    let mut counts: [i64; 14] = current
        .map(|c| serde_json::from_str(&c))
        .transpose()?
        .unwrap_or([0; 14]);
    for (a, b) in counts.iter_mut().zip(delta) {
        *a = a.checked_add(*b).context("counter overflow")?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO daily VALUES(?, ?, ?)",
        params![day, fp, serde_json::to_string(&counts)?],
    )?;
    Ok(())
}

fn write_batch(db: &mut Connection, batch: &[Record], catalog: &Catalog) -> Result<()> {
    let tx = db.transaction()?;
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM metadata WHERE name = 'sequence'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let max_event: i64 =
        tx.query_row("SELECT coalesce(max(seq), 0) FROM events", [], |r| r.get(0))?;
    let mut seq = stored
        .map(|s| s.parse::<i64>())
        .transpose()?
        .unwrap_or(0)
        .max(max_event);
    for r in batch {
        seq += 1;
        let t = r.tokens;
        let estimated = catalog.quote(r);
        let effective = estimated.unwrap_or(0);
        let fp = if r.api_key.is_empty() {
            String::new()
        } else {
            fingerprint(&r.api_key)
        };
        let counts = [
            1,
            i64::from(!r.failed),
            i64::from(r.failed),
            t.input,
            t.output,
            t.reasoning,
            t.cache_read,
            t.cache_write,
            t.total,
            0,
            effective,
            effective,
            r.latency_ms,
            r.ttft_ms,
        ];
        debug_assert_eq!(counts.len(), FIELDS.len());
        let mut e = json!({
            "sequence": seq,
            "timestamp": crate::import::go_time(r.at.timestamp_nanos_opt().context("time out of range")?)?,
            "provider": r.provider.trim().to_lowercase(),
            "model": r.model.trim().to_lowercase(),
            "failed": r.failed,
            "latency_ms": r.latency_ms,
            "ttft_ms": r.ttft_ms,
            "input_tokens": t.input,
            "output_tokens": t.output,
            "reasoning_tokens": t.reasoning,
            "cache_read_tokens": t.cache_read,
            "cache_write_tokens": t.cache_write,
            "total_tokens": t.total,
            "reported_cost_usd_micros": 0,
            "estimated_cost_usd_micros": effective,
            "effective_cost_usd_micros": effective,
        });
        // Go omits these when empty or zero.
        for (k, v) in [
            ("alias", &r.alias),
            ("api_key_fingerprint", &fp),
            ("auth_id", &r.auth_id),
            ("auth_index", &r.auth_index),
            ("response_model", &r.response_model),
        ] {
            if !v.is_empty() {
                e[k] = json!(v);
            }
        }
        e["auth_type"] = json!(r.auth_type);
        if r.failed && r.status > 0 {
            e["failure_status_code"] = json!(r.status);
        }
        if estimated.is_some() {
            e["cost_source"] = json!("catalog");
        }
        if catalog.revision > 0 {
            e["pricing_revision"] = json!(catalog.revision);
        }
        tx.execute(
            "INSERT INTO events VALUES(?, ?, ?)",
            params![seq, fp, e.to_string()],
        )?;
        let day = r.at.format("%Y-%m-%d").to_string();
        add_counts(&tx, &day, "", &counts)?;
        if !fp.is_empty() {
            add_counts(&tx, &day, &fp, &counts)?;
            add_counts(&tx, "", &fp, &counts)?;
            tx.execute(
                "INSERT INTO key_index VALUES(?, ?) ON CONFLICT(fp) DO UPDATE SET masked = excluded.masked",
                params![fp, mask(&r.api_key)],
            )?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO metadata VALUES('sequence', ?)",
        [seq.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_like_go() {
        assert_eq!(mask("abc"), "***");
        assert_eq!(mask("abcdefgh"), "a...h");
        assert_eq!(mask("sk-1234567890abcd"), "sk-1234...abcd");
        assert_eq!(mask("synthetic-testing-key-only"), "synt...only");
        assert_eq!(
            fingerprint("synthetic-testing-key-only"),
            "sha256:f5fcb1834bf4d218"
        );
    }

    #[test]
    fn quotes_like_go() {
        let catalog = Catalog::load(&serde_json::from_str(r#"{"revision":1,"models":[{"provider":"openai","model":"fixture","base_prices":{"input":1.234567,"output":5,"cache_read":0,"cache_write":0}}]}"#).unwrap());
        let r = Record {
            at: Utc::now(),
            provider: "OpenAI".into(),
            model: "up".into(),
            alias: "Fixture".into(),
            response_model: String::new(),
            api_key: String::new(),
            auth_id: String::new(),
            auth_index: String::new(),
            auth_type: "apikey",
            failed: false,
            status: 0,
            latency_ms: 0,
            ttft_ms: 0,
            tokens: Tokens {
                input: 10,
                output: 5,
                total: 15,
                ..Tokens::default()
            },
        };
        assert_eq!(catalog.quote(&r), Some(37));
        let tiered = Catalog::load(&serde_json::from_str(r#"{"revision":2,"models":[{"provider":"openai","model":"fixture","base_prices":{"input":0,"output":0,"cache_read":0,"cache_write":0},"expression":"len > 5 ? tier(\"long\", p*2 + c*10) : p"}]}"#).unwrap());
        assert_eq!(tiered.quote(&r), Some(70));
        assert_eq!(
            micros(&serde_json::from_str("1.5").unwrap()),
            Some(1_500_000)
        );
    }
}
