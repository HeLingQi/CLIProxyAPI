use crate::store::FIELDS;
use anyhow::{Context, Result, bail, ensure};
use bbolt_rs::{Bolt, BucketApi, DbApi, TxApi};
use chrono::{DateTime, Datelike, Utc};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Read, path::Path};

const EVENT_STRINGS: [&str; 16] = [
    "request_id",
    "trace_id",
    "provider",
    "executor_type",
    "model",
    "alias",
    "access_provider",
    "api_key_fingerprint",
    "auth_id",
    "auth_index",
    "auth_type",
    "source",
    "failure_code",
    "service_tier",
    "response_model",
    "cost_source",
];

// Go uses big-endian integers but unsigned varints for string lengths.
struct Record<'a>(&'a [u8]);

impl Record<'_> {
    fn bytes<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut b = [0; N];
        self.0.read_exact(&mut b).context("truncated record")?;
        Ok(b)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes::<1>()?[0])
    }
    fn int(&mut self) -> Result<i64> {
        let n = i64::from_be_bytes(self.bytes()?);
        ensure!(n >= 0, "negative counter");
        Ok(n)
    }
    fn text(&mut self, max: usize) -> Result<String> {
        let mut len = 0usize;
        for shift in [0, 7, 14, 21] {
            let b = self.byte()?;
            len |= usize::from(b & 127) << shift;
            if b < 128 {
                ensure!(len <= max && len <= self.0.len(), "invalid string length");
                let (s, rest) = self.0.split_at(len);
                self.0 = rest;
                return Ok(std::str::from_utf8(s)?.to_owned());
            }
        }
        bail!("invalid string length")
    }
    fn v1(&mut self) -> Result<()> {
        ensure!(self.byte()? == 1, "unsupported record version");
        Ok(())
    }
    fn finish(&self) -> Result<()> {
        ensure!(self.0.is_empty(), "unexpected trailing bytes");
        Ok(())
    }
    fn daily(&mut self) -> Result<String> {
        self.v1()?;
        let mut a = [0; 14];
        for v in &mut a {
            *v = self.int()?;
        }
        self.finish()?;
        Ok(serde_json::to_string(&a)?)
    }
    fn event(&mut self, seq: i64) -> Result<Value> {
        self.v1()?;
        ensure!(seq > 0 && self.int()? == seq, "event sequence mismatch");
        let mut e =
            json!({"sequence": seq, "timestamp": go_time(i64::from_be_bytes(self.bytes()?))?});
        let ints = ["failure_status_code", "latency_ms", "ttft_ms"]
            .into_iter()
            .chain(FIELDS[3..12].iter().copied())
            .chain(["pricing_revision"]);
        for k in ints {
            let n = self.int()?;
            // Matches Go omitempty on these two fields only.
            if n != 0 || !matches!(k, "failure_status_code" | "pricing_revision") {
                e[k] = json!(n);
            }
        }
        let failed = self.byte()?;
        ensure!(failed <= 1, "invalid event status");
        e["failed"] = json!(failed == 1);
        for k in EVENT_STRINGS {
            let s = self.text(1 << 20)?;
            if !s.is_empty() || matches!(k, "provider" | "model") {
                e[k] = json!(s);
            }
        }
        self.finish()?;
        Ok(e)
    }
    fn prices(&mut self) -> Result<Value> {
        ensure!(self.0.len() <= 8 << 20, "oversized price catalog");
        let version = self.byte()?;
        ensure!(matches!(version, 1 | 2), "unsupported catalog version");
        let revision = self.int()?;
        let count = u32::from_be_bytes(self.bytes()?);
        ensure!(count <= 10_000, "too many models");
        let mut models = Vec::new();
        for _ in 0..count {
            let mut m =
                json!({"provider": self.text(4096)?, "model": self.text(4096)?, "base_prices": {}});
            for k in ["input", "output", "cache_read", "cache_write"] {
                let n = self.int()?;
                let s = format!("{}.{:06}", n / 1_000_000, n % 1_000_000);
                // Exact decimal text: arbitrary_precision keeps micro-USD without float rounding.
                m["base_prices"][k] =
                    serde_json::from_str(s.trim_end_matches('0').trim_end_matches('.'))?;
            }
            if version == 2 {
                for k in ["expression", "source"] {
                    let s = self.text(4096)?;
                    if !s.is_empty() {
                        m[k] = json!(s);
                    }
                }
            }
            models.push(m);
        }
        self.finish()?;
        Ok(json!({"revision": revision, "models": models}))
    }
}

// Go encodes time.Time as RFC3339Nano without trailing fractional zeros.
pub(crate) fn go_time(nanos: i64) -> Result<String> {
    let t = DateTime::<Utc>::from_timestamp_nanos(nanos);
    ensure!((0..=9999).contains(&t.year()), "event time out of range");
    let mut s = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    let frac = t.timestamp_subsec_nanos();
    if frac > 0 {
        s += format!(".{frac:09}").trim_end_matches('0');
    }
    s.push('Z');
    Ok(s)
}

pub fn snapshot(db: &mut Connection, path: &Path) -> Result<usize> {
    ensure!(
        path.is_file() && path.metadata()?.len() >= 8192,
        "expected a bbolt snapshot"
    );
    let source = Bolt::open_ro(path)?;
    let read = source.begin()?;
    let bucket = read.bucket("cpa_kv").context("missing cpa_kv bucket")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let empty: bool = tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM daily UNION ALL SELECT 1 FROM events UNION ALL SELECT 1 FROM metadata UNION ALL SELECT 1 FROM key_index)",
        [],
        |r| r.get(0),
    )?;
    ensure!(empty, "import requires an empty destination");
    let now = Utc::now()
        .timestamp_nanos_opt()
        .context("clock out of range")?;
    let mut count = 0;
    for (k, v) in bucket.iter_entries() {
        // Only usage and pricing move; credentials, leases and caches stay behind.
        if !k.starts_with(b"usage-history:") && k != b"usage-pricing:catalog" {
            continue;
        }
        let key = std::str::from_utf8(k)?;
        let mut r = Record(v);
        r.v1()?;
        let expires = i64::from_be_bytes(r.bytes()?);
        if expires > 0 && expires <= now {
            continue;
        }
        if key == "usage-pricing:catalog" {
            tx.execute(
                "INSERT INTO metadata VALUES('pricing', ?)",
                [r.prices()?.to_string()],
            )?;
        } else {
            let rest = &key["usage-history:".len()..];
            let (kind, suffix) = rest.split_once(':').unwrap_or((rest, ""));
            match kind {
                "day" | "sk-day" | "sk-total" => {
                    let (fp, date) = match kind {
                        "day" => ("", suffix),
                        "sk-day" => suffix.rsplit_once(':').context("invalid key day")?,
                        _ => (suffix, ""),
                    };
                    if kind != "sk-total" {
                        crate::store::date(date)?;
                    }
                    ensure!(kind == "day" || !fp.is_empty(), "missing key fingerprint");
                    tx.prepare_cached("INSERT INTO daily VALUES(?, ?, ?)")?
                        .execute(params![date, fp, r.daily()?])?;
                }
                "event" => {
                    let seq = suffix.parse()?;
                    let event = r.event(seq)?;
                    let fp = event["api_key_fingerprint"].as_str().unwrap_or_default();
                    tx.prepare_cached("INSERT INTO events VALUES(?, ?, ?)")?
                        .execute(params![seq, fp, event.to_string()])?;
                }
                "event-sequence" => {
                    let n: i64 = std::str::from_utf8(r.0)?.parse()?;
                    ensure!(n >= 0, "invalid event sequence");
                    tx.execute("INSERT INTO metadata VALUES('sequence', ?)", [n])?;
                }
                "sk-index" => {
                    let keys: BTreeMap<String, Value> = serde_json::from_slice(r.0)?;
                    for (fp, item) in keys {
                        ensure!(item["api_key_fingerprint"] == fp, "invalid key index");
                        let masked = item["api_key_masked"]
                            .as_str()
                            .context("missing key mask")?;
                        tx.execute("INSERT INTO key_index VALUES(?, ?)", params![fp, masked])?;
                    }
                }
                _ => bail!("unsupported usage record {kind}"),
            }
        }
        count += 1;
    }
    ensure!(count > 0, "no usage or pricing records");
    tx.commit()?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(values: [i64; 14]) -> Vec<u8> {
        let mut b = vec![1];
        for v in values {
            b.extend(v.to_be_bytes());
        }
        b
    }

    #[test]
    fn rejects_corrupt_counters() {
        let mut values = [0; 14];
        assert!(Record(&day(values)).daily().is_ok());
        values[3] = -1;
        assert!(Record(&day(values)).daily().is_err());
        let mut trailing = day([0; 14]);
        trailing.push(0);
        assert!(Record(&trailing).daily().is_err());
    }

    #[test]
    fn formats_go_time() {
        assert_eq!(go_time(1_120_000_000).unwrap(), "1970-01-01T00:00:01.12Z");
        assert_eq!(go_time(0).unwrap(), "1970-01-01T00:00:00Z");
    }
}
