use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

pub const FIELDS: [&str; 14] = [
    "requests",
    "success",
    "failed",
    "input_tokens",
    "output_tokens",
    "reasoning_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "total_tokens",
    "reported_cost_usd_micros",
    "estimated_cost_usd_micros",
    "effective_cost_usd_micros",
    "latency_total_ms",
    "ttft_total_ms",
];
type Counts = [i64; 14];

pub fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open(path)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS daily(day TEXT NOT NULL, fp TEXT NOT NULL, counters TEXT NOT NULL, PRIMARY KEY(day, fp)) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS events(seq INTEGER PRIMARY KEY, fp TEXT NOT NULL, body TEXT NOT NULL);
         CREATE INDEX IF NOT EXISTS events_key ON events(fp, seq);
         CREATE TABLE IF NOT EXISTS key_index(fp TEXT PRIMARY KEY, masked TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS metadata(name TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    Ok(db)
}

pub fn date(s: &str) -> Result<NaiveDate> {
    let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")?;
    ensure!(s.len() == 10 && d.to_string() == s, "invalid date");
    Ok(d)
}

fn add(total: &mut Counts, counts: Counts) -> Result<()> {
    for (a, b) in total.iter_mut().zip(counts) {
        *a = a.checked_add(b).context("counter overflow")?;
    }
    Ok(())
}

fn fields(row: Counts) -> Value {
    Value::Object(
        FIELDS
            .iter()
            .zip(row)
            .map(|(k, v)| (k.to_string(), v.into()))
            .collect(),
    )
}

fn key_entry(fp: &str, masked: &str, counts: Counts) -> Value {
    let mut v = fields(counts);
    v["api_key_fingerprint"] = json!(fp);
    v["api_key_masked"] = json!(masked);
    v
}

// Mirrors Go: a filtered summary always reports that key; otherwise only indexed keys with requests.
pub fn summary(db: &Connection, from: NaiveDate, to: NaiveDate, filter: &str) -> Result<Value> {
    let mut days = vec![[0; 14]; (to - from).num_days() as usize + 1];
    let mut keys = BTreeMap::<String, (String, Counts)>::new();
    let mut total = [0; 14];
    let mut stmt = db.prepare(
        "SELECT day, d.fp, counters, masked FROM daily d LEFT JOIN key_index USING(fp)
         WHERE day BETWEEN ?1 AND ?2 AND (?3 = '' OR d.fp = ?3)",
    )?;
    let mut rows = stmt.query(params![from.to_string(), to.to_string(), filter])?;
    while let Some(row) = rows.next()? {
        let fp: String = row.get(1)?;
        let counts: Counts = serde_json::from_str(&row.get::<_, String>(2)?)?;
        if fp == filter {
            let day = date(&row.get::<_, String>(0)?)?;
            days[(day - from).num_days() as usize] = counts;
            add(&mut total, counts)?;
        }
        if let (true, false, Some(masked)) = (
            filter.is_empty(),
            fp.is_empty(),
            row.get::<_, Option<String>>(3)?,
        ) {
            add(&mut keys.entry(fp).or_insert((masked, [0; 14])).1, counts)?;
        }
    }
    let days: Vec<_> = from
        .iter_days()
        .zip(days)
        .map(|(d, c)| {
            let mut v = fields(c);
            v["date"] = json!(d.to_string());
            v
        })
        .collect();
    let mut out = json!({"from": from.to_string(), "to": to.to_string(), "timezone": "UTC", "days": days, "totals": fields(total)});
    let entries: Vec<_> = if filter.is_empty() {
        let mut entries: Vec<_> = keys
            .into_iter()
            .filter(|(_, (_, c))| c[0] > 0)
            .map(|(fp, (masked, c))| key_entry(&fp, &masked, c))
            .collect();
        entries.sort_by_key(|v| {
            std::cmp::Reverse((v["total_tokens"].as_i64(), v["requests"].as_i64()))
        });
        entries
    } else {
        let masked: Option<String> = db
            .query_row("SELECT masked FROM key_index WHERE fp = ?", [filter], |r| {
                r.get(0)
            })
            .optional()?;
        vec![key_entry(filter, &masked.unwrap_or_default(), total)]
    };
    if !entries.is_empty() {
        out["api_keys"] = Value::Array(entries);
    }
    Ok(out)
}

pub fn events(db: &Connection, limit: i64, before: i64, filter: &str) -> Result<Value> {
    let mut stmt = db.prepare(
        "SELECT body, masked FROM events e LEFT JOIN key_index USING(fp)
         WHERE seq <= ?1 AND (?3 = '' OR e.fp = ?3) ORDER BY seq DESC LIMIT ?2",
    )?;
    let upper = if before == 0 { i64::MAX } else { before - 1 };
    let mut rows = stmt.query(params![upper, limit + 1, filter])?;
    let mut items = vec![];
    while let Some(row) = rows.next()? {
        let mut v: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if let Some(mask) = row.get::<_, Option<String>>(1)?.filter(|m| !m.is_empty()) {
            v["api_key_masked"] = json!(mask);
        }
        items.push(v);
    }
    let mut out = json!({});
    if items.len() > limit as usize {
        items.pop();
        out["next_before"] = items[limit as usize - 1]["sequence"].clone();
    }
    out["items"] = Value::Array(items);
    Ok(out)
}

pub fn pricing(db: &Connection) -> Result<Value> {
    let raw: Option<String> = db
        .query_row(
            "SELECT value FROM metadata WHERE name = 'pricing'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(serde_json::from_str(
        raw.as_deref().unwrap_or(r#"{"revision":0,"models":[]}"#),
    )?)
}
