//! Pricing expressions (port of Go internal/pricing/expression.go) and catalog writes.

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const MAX_BYTES: usize = 4096;
const MAX_TOKENS: usize = 2048;
const MAX_DEPTH: usize = 64;
const SCALE: f64 = 1_000_000.0;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Number,
    Bool,
    Str,
}

#[derive(Clone, Debug)]
enum Val {
    Num(f64),
    Bool(bool),
    Str(String),
}

impl Val {
    fn num(&self) -> f64 {
        if let Val::Num(n) = self { *n } else { 0.0 }
    }
    fn boolean(&self) -> bool {
        matches!(self, Val::Bool(true))
    }
}

#[derive(Debug)]
enum Node {
    Lit(Val),
    Var(&'static str),
    Bin(&'static str, Box<Node>, Box<Node>, Kind),
    Cond(Box<Node>, Box<Node>, Box<Node>, Kind),
    Call(&'static str, Vec<Node>, Kind),
}

impl Node {
    fn kind(&self) -> Kind {
        match self {
            Node::Lit(Val::Num(_)) | Node::Var(_) => Kind::Number,
            Node::Lit(Val::Bool(_)) => Kind::Bool,
            Node::Lit(Val::Str(_)) => Kind::Str,
            Node::Bin(.., k) | Node::Cond(.., k) | Node::Call(.., k) => *k,
        }
    }
}

/// Request dimensions an expression can read; token counts are raw, `p` etc. are scaled to millions.
#[derive(Default, Clone, Copy)]
pub struct Inputs {
    pub uncached: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cache_write_1h: i64,
    pub cache_write_12h: i64,
    pub output: i64,
    pub audio_input: i64,
    pub audio_output: i64,
    pub input_length: i64,
    pub image_count: i64,
    pub thinking: bool,
    pub at: Option<DateTime<Utc>>,
}

#[derive(Debug)]
pub struct Expression(Node);

#[derive(Clone, PartialEq, Debug)]
enum Tok {
    Num(String),
    Ident(String),
    Str(String),
    Sym(&'static str),
    Eof,
}

// Go applies unicode.IsSpace to single bytes, so 0x85 and 0xA0 also count.
fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ' | 0x85 | 0xa0)
}

fn lex(src: &str) -> Result<Vec<Tok>> {
    let b = src.as_bytes();
    let (mut i, mut out) = (0, vec![]);
    while i < b.len() {
        let c = b[i];
        if is_space(c) {
            i += 1;
            continue;
        }
        ensure!(
            out.len() < MAX_TOKENS,
            "pricing expression has too many tokens"
        );
        if c.is_ascii_digit() || c == b'.' {
            let start = i;
            let mut dots = 0;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                if b[i] == b'.' {
                    dots += 1;
                    ensure!(dots <= 1, "invalid pricing number");
                }
                i += 1;
            }
            ensure!(&src[start..i] != ".", "invalid pricing number");
            out.push(Tok::Num(src[start..i].into()));
        } else if c == b'_' || c.is_ascii_alphabetic() {
            let start = i;
            while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            out.push(Tok::Ident(src[start..i].into()));
        } else if c == b'"' {
            i += 1;
            let mut v = vec![];
            loop {
                ensure!(i < b.len(), "unterminated pricing string");
                let mut ch = b[i];
                i += 1;
                if ch == b'"' {
                    break;
                }
                if ch == b'\\' {
                    ensure!(i < b.len(), "unterminated pricing string");
                    ch = b[i];
                    i += 1;
                    ensure!(
                        ch == b'"' || ch == b'\\',
                        "unsupported pricing string escape"
                    );
                }
                v.push(ch);
            }
            out.push(Tok::Str(String::from_utf8(v)?));
        } else {
            let rest = &src[i..];
            let sym = ["&&", "||", "<=", ">=", "=="]
                .into_iter()
                .find(|op| rest.starts_with(op))
                .or_else(|| {
                    ["?", ":", "+", "*", "<", ">", "(", ")", ","]
                        .into_iter()
                        .find(|s| s.as_bytes()[0] == c)
                });
            let Some(sym) = sym else {
                bail!("unsupported pricing character {:?}", c as char)
            };
            i += sym.len();
            out.push(Tok::Sym(sym));
        }
    }
    out.push(Tok::Eof);
    Ok(out)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
}

const VARS: [&str; 10] = [
    "p",
    "cr",
    "cc",
    "cc1h",
    "cc12h",
    "c",
    "ai",
    "ao",
    "len",
    "image_count",
];

impl Parser {
    fn cur(&self) -> &Tok {
        &self.toks[self.pos]
    }
    fn advance(&mut self) -> Tok {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn is_sym(&self, syms: &[&str]) -> Option<&'static str> {
        match self.cur() {
            Tok::Sym(s) if syms.contains(s) => Some(*s),
            _ => None,
        }
    }
    fn eat(&mut self, sym: &str) -> bool {
        let hit = self.is_sym(&[sym]).is_some();
        if hit {
            self.advance();
        }
        hit
    }
    fn expect(&mut self, sym: &str) -> Result<()> {
        ensure!(self.eat(sym), "expected {sym:?}");
        Ok(())
    }

    fn ternary(&mut self) -> Result<Node> {
        let cond = self.binary(1)?;
        if !self.eat("?") {
            return Ok(cond);
        }
        ensure!(
            cond.kind() == Kind::Bool,
            "pricing ternary condition must be boolean"
        );
        let yes = self.ternary()?;
        self.expect(":")?;
        let no = self.ternary()?;
        ensure!(
            yes.kind() == no.kind(),
            "pricing ternary branches must have the same type"
        );
        let kind = yes.kind();
        Ok(Node::Cond(
            Box::new(cond),
            Box::new(yes),
            Box::new(no),
            kind,
        ))
    }

    /// Levels: 1 ||, 2 &&, 3 comparisons, 4 +, 5 *, 6 primary.
    fn binary(&mut self, level: u8) -> Result<Node> {
        if level == 6 {
            return self.primary();
        }
        let ops: &[&str] = match level {
            1 => &["||"],
            2 => &["&&"],
            3 => &["<", "<=", ">", ">=", "=="],
            4 => &["+"],
            _ => &["*"],
        };
        let mut left = self.binary(level + 1)?;
        while let Some(op) = self.is_sym(ops) {
            self.advance();
            let right = self.binary(level + 1)?;
            let kind = match level {
                3 if op == "==" => {
                    ensure!(
                        left.kind() == right.kind(),
                        "pricing equality operands must have the same type"
                    );
                    Kind::Bool
                }
                3 => {
                    ensure!(
                        left.kind() == Kind::Number && right.kind() == Kind::Number,
                        "pricing comparison operands must be numbers"
                    );
                    Kind::Bool
                }
                1 | 2 => {
                    ensure!(
                        left.kind() == Kind::Bool && right.kind() == Kind::Bool,
                        "pricing operator {op} has invalid operands"
                    );
                    Kind::Bool
                }
                _ => {
                    ensure!(
                        left.kind() == Kind::Number && right.kind() == Kind::Number,
                        "pricing operator {op} has invalid operands"
                    );
                    Kind::Number
                }
            };
            left = Node::Bin(op, Box::new(left), Box::new(right), kind);
        }
        Ok(left)
    }

    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.depth += 1;
        ensure!(
            self.depth <= MAX_DEPTH,
            "pricing expression nesting is too deep"
        );
        let r = f(self);
        self.depth -= 1;
        r
    }

    fn primary(&mut self) -> Result<Node> {
        match self.advance() {
            Tok::Num(t) => {
                let n: f64 = t.parse().map_err(|_| anyhow!("invalid pricing number"))?;
                ensure!(n.is_finite(), "invalid pricing number");
                Ok(Node::Lit(Val::Num(n)))
            }
            Tok::Str(t) => Ok(Node::Lit(Val::Str(t))),
            Tok::Ident(t) if t == "true" => Ok(Node::Lit(Val::Bool(true))),
            Tok::Ident(t) if self.eat("(") => self.nested(|p| p.call(&t)),
            Tok::Ident(t) => VARS
                .iter()
                .find(|v| **v == t)
                .map(|v| Node::Var(v))
                .ok_or_else(|| anyhow!("unknown pricing identifier {t:?}")),
            Tok::Sym("(") => self.nested(|p| {
                let node = p.ternary()?;
                p.expect(")")?;
                Ok(node)
            }),
            Tok::Sym(s) => bail!("unexpected pricing token {s:?}"),
            Tok::Eof => bail!("unexpected end of pricing expression"),
        }
    }

    fn call(&mut self, name: &str) -> Result<Node> {
        let mut args = vec![];
        if !self.eat(")") {
            loop {
                args.push(self.ternary()?);
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        let literal = |a: &Node, want: &str| matches!(a, Node::Lit(Val::Str(s)) if s == want);
        match name {
            "tier" => {
                ensure!(
                    args.len() == 2
                        && args[0].kind() == Kind::Str
                        && args[1].kind() == Kind::Number,
                    "tier requires a label and numeric value"
                );
                ensure!(
                    matches!(&args[0], Node::Lit(Val::Str(s)) if !s.trim().is_empty()),
                    "tier label must be a non-empty string"
                );
                Ok(Node::Call("tier", args, Kind::Number))
            }
            "fixed" => {
                ensure!(
                    args.len() == 1 && args[0].kind() == Kind::Number,
                    "fixed requires one numeric value"
                );
                Ok(Node::Call("fixed", args, Kind::Number))
            }
            "param" => {
                ensure!(
                    args.len() == 1 && literal(&args[0], "enable_thinking"),
                    "param only supports enable_thinking"
                );
                Ok(Node::Call("param", args, Kind::Bool))
            }
            "weekday" | "hour" => {
                ensure!(
                    args.len() == 1 && literal(&args[0], "UTC"),
                    "{name} only supports UTC"
                );
                Ok(Node::Call(
                    if name == "hour" { "hour" } else { "weekday" },
                    args,
                    Kind::Number,
                ))
            }
            _ => bail!("unsupported pricing function {name:?}"),
        }
    }
}

impl Expression {
    pub fn compile(source: &str) -> Result<Expression> {
        let source = source.trim();
        ensure!(
            !source.is_empty() && source.len() <= MAX_BYTES,
            "pricing expression is empty or too long"
        );
        let mut p = Parser {
            toks: lex(source)?,
            pos: 0,
            depth: 0,
        };
        let root = p.ternary()?;
        ensure!(*p.cur() == Tok::Eof, "unexpected pricing token");
        ensure!(
            root.kind() == Kind::Number,
            "pricing expression must produce a number"
        );
        Ok(Expression(root))
    }

    /// Cost in micro-USD and the selected tier label.
    pub fn evaluate(&self, x: &Inputs) -> Result<(i64, String)> {
        for n in [
            x.uncached,
            x.cache_read,
            x.cache_write,
            x.cache_write_1h,
            x.cache_write_12h,
            x.output,
            x.audio_input,
            x.audio_output,
            x.input_length,
            x.image_count,
        ] {
            ensure!(n >= 0, "pricing expression variable cannot be negative");
        }
        let mut tier = String::new();
        let v = eval(&self.0, x, &mut tier).num();
        ensure!(
            v >= 0.0 && v.is_finite(),
            "pricing expression produced an invalid cost"
        );
        let scaled = v * SCALE;
        ensure!(
            scaled <= i64::MAX as f64 - 0.5,
            "pricing expression cost is out of range"
        );
        Ok((scaled.round() as i64, tier))
    }
}

fn eval(n: &Node, x: &Inputs, tier: &mut String) -> Val {
    match n {
        Node::Lit(v) => v.clone(),
        Node::Var(name) => Val::Num(match *name {
            "p" => x.uncached as f64 / SCALE,
            "cr" => x.cache_read as f64 / SCALE,
            "cc" => x.cache_write as f64 / SCALE,
            "cc1h" => x.cache_write_1h as f64 / SCALE,
            "cc12h" => x.cache_write_12h as f64 / SCALE,
            "c" => x.output as f64 / SCALE,
            "ai" => x.audio_input as f64 / SCALE,
            "ao" => x.audio_output as f64 / SCALE,
            "len" => x.input_length as f64,
            _ => x.image_count as f64,
        }),
        Node::Bin(op, l, r, _) => {
            let a = eval(l, x, tier);
            match (*op, a.boolean()) {
                ("&&", false) => return Val::Bool(false),
                ("||", true) => return Val::Bool(true),
                _ => {}
            }
            let b = eval(r, x, tier);
            match *op {
                "+" => Val::Num(a.num() + b.num()),
                "*" => Val::Num(a.num() * b.num()),
                "<" => Val::Bool(a.num() < b.num()),
                "<=" => Val::Bool(a.num() <= b.num()),
                ">" => Val::Bool(a.num() > b.num()),
                ">=" => Val::Bool(a.num() >= b.num()),
                "==" => Val::Bool(match (&a, &b) {
                    (Val::Bool(p), Val::Bool(q)) => p == q,
                    (Val::Str(p), Val::Str(q)) => p == q,
                    _ => a.num() == b.num(),
                }),
                "&&" => Val::Bool(a.boolean() && b.boolean()),
                _ => Val::Bool(a.boolean() || b.boolean()),
            }
        }
        Node::Cond(c, yes, no, _) => {
            if eval(c, x, tier).boolean() {
                eval(yes, x, tier)
            } else {
                eval(no, x, tier)
            }
        }
        Node::Call(name, args, _) => match *name {
            "tier" => {
                let label = eval(&args[0], x, tier);
                let v = eval(&args[1], x, tier);
                if let Val::Str(s) = label {
                    *tier = s;
                }
                v
            }
            "fixed" => eval(&args[0], x, tier),
            "param" => Val::Bool(x.thinking),
            name => {
                let at = x.at.unwrap_or_else(Utc::now);
                Val::Num(if name == "hour" {
                    at.hour()
                } else {
                    at.weekday().num_days_from_sunday()
                } as f64)
            }
        },
    }
}

/// Strict Go USDPerMillion: non-negative decimal, at most six fractional digits, no sign or exponent.
pub fn price_micros(v: &Value) -> Result<i64> {
    let s = match v {
        Value::Number(_) => v.to_string(),
        _ => bail!("price must be a non-negative decimal number"),
    };
    ensure!(
        !s.contains(['e', 'E', '+', '-']),
        "price must be a non-negative decimal number"
    );
    let (whole, frac) = s.split_once('.').unwrap_or((&s, ""));
    ensure!(
        !whole.is_empty() && (frac.is_empty() != s.contains('.')),
        "price must be a non-negative decimal number"
    );
    ensure!(
        whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit()),
        "price must be a non-negative decimal number"
    );
    ensure!(frac.len() <= 6, "price supports at most six decimal places");
    let whole: i64 = whole
        .parse()
        .map_err(|_| anyhow!("price is out of range"))?;
    whole
        .checked_mul(1_000_000)
        .and_then(|w| w.checked_add(format!("{frac:0<6}").parse::<i64>().ok()?))
        .ok_or_else(|| anyhow!("price is out of range"))
}

/// Exact JSON decimal for micro-USD (Go USDPerMillion.MarshalJSON).
pub fn price_json(micros: i64) -> Value {
    let s = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
    serde_json::from_str(s.trim_end_matches('0').trim_end_matches('.')).unwrap()
}

/// Validates and normalizes one model write (Go normalizeModel).
pub fn normalize_model(v: &Value) -> Result<Value> {
    let field = |k: &str| v[k].as_str().unwrap_or_default().trim().to_owned();
    let (provider, model, expression, mut source) = (
        field("provider").to_lowercase(),
        field("model").to_lowercase(),
        field("expression"),
        field("source"),
    );
    ensure!(
        !provider.is_empty() && !model.is_empty(),
        "provider and model are required"
    );
    ensure!(
        provider.len() <= 4096
            && model.len() <= 4096
            && expression.len() <= MAX_BYTES
            && source.len() <= 4096,
        "pricing field is too long"
    );
    let mut prices = serde_json::Map::new();
    for k in ["input", "output", "cache_read", "cache_write"] {
        let micros = match v["base_prices"].get(k) {
            None => 0,
            Some(p) => price_micros(p)?,
        };
        prices.insert(k.into(), price_json(micros));
    }
    if expression.is_empty() {
        source.clear();
    } else {
        Expression::compile(&expression)?;
    }
    let mut out = json!({"provider": provider, "model": model, "base_prices": prices});
    if !expression.is_empty() {
        out["expression"] = json!(expression);
    }
    if !source.is_empty() {
        out["source"] = json!(source);
    }
    Ok(out)
}

/// Replaces the entry with the same provider and model, or adds one (Go mergeModels).
pub fn upsert(models: &mut Vec<Value>, model: Value) {
    match models
        .iter_mut()
        .find(|m| m["provider"] == model["provider"] && m["model"] == model["model"])
    {
        Some(existing) => *existing = model,
        None => models.push(model),
    }
}

pub const BASELLM_SOURCE: &str =
    "https://basellm.github.io/llm-metadata/api/newapi/ratio_config-v1-base.json";

/// Go LoadBaseLLMModels after the fetch: the source's expressions for the served
/// (provider, model) pairs, matched by model name ignoring case, plus the sync summary.
/// One invalid source expression fails the whole sync, so nothing unbillable is stored.
pub fn basellm_models(body: &[u8], targets: &[(String, String)]) -> Result<(Vec<Value>, Value)> {
    let root: Value = serde_json::from_slice(body).context("pricing source is not JSON")?;
    ensure!(root["success"] == true, "pricing source reported failure");
    let mut expressions = HashMap::new();
    for (name, e) in root["data"]["billing_expr"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let (name, e) = (name.trim(), e.as_str().unwrap_or_default().trim());
        if !name.is_empty() && !e.is_empty() {
            Expression::compile(e)
                .with_context(|| format!("invalid pricing expression for {name}"))?;
            expressions.insert(name.to_lowercase(), e);
        }
    }
    ensure!(
        !expressions.is_empty(),
        "pricing source contains no expressions"
    );
    let (mut seen, mut models, mut unmatched) = (HashSet::new(), vec![], vec![]);
    for (provider, model) in targets {
        let (provider, model) = (provider.trim().to_lowercase(), model.trim());
        let name = model.to_lowercase();
        if provider.is_empty() || model.is_empty() || !seen.insert((provider.clone(), name.clone()))
        {
            continue;
        }
        match expressions.get(&name) {
            Some(e) => models.push(normalize_model(&json!({
                "provider": provider, "model": model, "expression": e, "source": BASELLM_SOURCE
            }))?),
            None => unmatched.push(json!({"provider": provider, "model": model})),
        }
    }
    let summary = json!({
        "source": BASELLM_SOURCE,
        "configured_models": seen.len(),
        "matched": models.len(),
        "updated": models.len(),
        "unmatched": unmatched,
    });
    Ok((models, summary))
}

/// Applies a change at the expected revision; models stay sorted by provider then model.
pub fn mutate(
    state: &Value,
    expected: i64,
    apply: impl FnOnce(&mut Vec<Value>) -> Result<()>,
) -> Result<Value> {
    ensure!(expected >= 0, "pricing revision cannot be negative");
    let revision = state["revision"].as_i64().unwrap_or(0);
    if revision != expected || revision == i64::MAX {
        bail!(Conflict);
    }
    let mut models = state["models"].as_array().cloned().unwrap_or_default();
    apply(&mut models)?;
    let key = |m: &Value| {
        (
            m["provider"].as_str().unwrap_or_default().to_owned(),
            m["model"].as_str().unwrap_or_default().to_owned(),
        )
    };
    models.sort_by_key(key);
    Ok(json!({"revision": revision + 1, "models": models}))
}

#[derive(Debug)]
pub struct Conflict;
impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("pricing revision conflict")
    }
}
impl std::error::Error for Conflict {}

#[derive(Debug)]
pub struct NotFound;
impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("pricing model not found")
    }
}
impl std::error::Error for NotFound {}

/// Runs expression cases for the Go oracle comparison (tests/pricing).
pub fn oracle(path: &std::path::Path) -> Result<()> {
    let mut cases: Vec<Value> = serde_json::from_slice(&std::fs::read(path)?)?;
    for c in &mut cases {
        let i = |k: &str| c["inputs"][k].as_i64().unwrap_or(0);
        let x = Inputs {
            uncached: i("p"),
            cache_read: i("cr"),
            cache_write: i("cc"),
            cache_write_1h: i("cc1h"),
            cache_write_12h: i("cc12h"),
            output: i("c"),
            audio_input: i("ai"),
            audio_output: i("ao"),
            input_length: i("len"),
            image_count: i("image_count"),
            thinking: c["inputs"]["thinking"] == true,
            // Go's zero time.Time is 0001-01-01 UTC when the case has no timestamp.
            at: DateTime::parse_from_rfc3339(
                c["inputs"]["at"].as_str().unwrap_or("0001-01-01T00:00:00Z"),
            )
            .ok()
            .map(|t| t.with_timezone(&Utc)),
        };
        c["output"] = match Expression::compile(c["expression"].as_str().unwrap_or_default()) {
            Err(_) => json!({"compile_error": true}),
            Ok(e) => match e.evaluate(&x) {
                Ok((micros, tier)) => json!({"usd_micros": micros, "tier": tier}),
                Err(_) => json!({"eval_error": true}),
            },
        };
    }
    println!("{}", serde_json::to_string_pretty(&cases)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basellm_matches_served_models_ignoring_case() {
        let body = br#"{"success":true,"data":{"billing_expr":{"GPT-Up":"tier(\"standard\", p * 2 + c * 4)","other":"p"}}}"#;
        let pair = |p: &str, m: &str| (p.to_owned(), m.to_owned());
        let targets = [
            pair("OpenAI", "gpt-up"),
            pair("openai", "GPT-UP"),
            pair("codex", "nope"),
        ];
        let (models, summary) = basellm_models(body, &targets).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["provider"], "openai");
        assert_eq!(models[0]["model"], "gpt-up");
        assert_eq!(models[0]["expression"], "tier(\"standard\", p * 2 + c * 4)");
        assert_eq!(models[0]["source"], BASELLM_SOURCE);
        assert_eq!(summary["configured_models"], 2);
        assert_eq!(summary["matched"], 1);
        assert_eq!(
            summary["unmatched"],
            json!([{"provider": "codex", "model": "nope"}])
        );
        for bad in [
            &br#"{"success":false,"data":{"billing_expr":{"a":"p"}}}"#[..],
            br#"{"success":true,"data":{"billing_expr":{}}}"#,
            br#"{"success":true,"data":{"billing_expr":{"a":"p +"}}}"#,
            b"<html>",
        ] {
            assert!(basellm_models(bad, &targets).is_err());
        }
    }
}
