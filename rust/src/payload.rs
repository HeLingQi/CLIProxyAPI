//! Go `payload` rules for the final upstream body: default(-raw), override(-raw), replace, filter.
//! Paths cover plain gjson/sjson keys and indexes, `#(query)` / `#(query)#`, and `#` in replace
//! paths; any other gjson syntax disables the path with a warning instead of matching something else.

use crate::config::text;
use anyhow::{Context, Result, bail};
use hyper::HeaderMap;
use serde_json::{Map, Value};
use serde_yaml_ng::Value as Yaml;
use std::collections::HashSet;

/// ojson refuses to pad an array past this index.
const MAX_PAD: usize = 1 << 24;

enum Part {
    Key(String),
    /// `#(a==1&&b||c)`: OR of AND terms; `true` selects every match (`#(...)#`), else the first.
    Query(Vec<Vec<Term>>, bool),
    /// `#` before further parts: every element (replace paths only).
    Each,
}

struct Term {
    /// None compares the array element itself.
    path: Option<Path>,
    op: String,
    val: String,
}

type Path = Vec<Part>;

/// Splits on `sep` outside quotes and escapes (and outside parentheses when `nest`), as Go does.
fn split<'a>(s: &'a str, sep: &str, nest: bool) -> Vec<&'a str> {
    let b = s.as_bytes();
    let (mut out, mut start, mut depth, mut quote, mut i) = (vec![], 0, 0usize, 0u8, 0);
    while i < b.len() {
        let ch = b[i];
        if ch == b'\\' {
            i += 2;
            continue;
        }
        if quote != 0 {
            if ch == quote {
                quote = 0;
            }
        } else if ch == b'"' || ch == b'\'' {
            quote = ch;
        } else if nest && ch == b'(' {
            depth += 1;
        } else if nest && ch == b')' {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && b[i..].starts_with(sep.as_bytes()) {
            out.push(&s[start..i]);
            i += sep.len();
            start = i;
            continue;
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

/// None for gjson syntax this port does not evaluate (wildcards, modifiers, pipes, multipaths,
/// literals, forced keys, `#` counts). `each` allows `#` projections.
fn parse_path(path: &str, each: bool) -> Option<Path> {
    let parts = split(path.trim(), ".", true);
    let n = parts.len();
    let part = |(i, part): (usize, &str)| {
        if part == "#" {
            return (each && i + 1 < n).then_some(Part::Each);
        }
        if part.starts_with("#(") {
            let close = part.rfind(')')?;
            let all = match &part[close + 1..] {
                "" => false,
                "#" => true,
                _ => return None,
            };
            let ors = split(part[2..close].trim(), "||", false)
                .into_iter()
                .map(|or| split(or, "&&", false).into_iter().map(parse_term).collect())
                .collect::<Option<_>>()?;
            return Some(Part::Query(ors, all));
        }
        if part.starts_with(['[', '{', '!', ':']) {
            return None;
        }
        let mut key = String::new();
        let mut chars = part.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => key.extend(chars.next()),
                '*' | '?' | '#' | '@' | '|' => return None,
                c => key.push(c),
            }
        }
        Some(Part::Key(key))
    };
    parts.into_iter().enumerate().map(part).collect()
}

/// One `path op value` predicate, parsed as ojson parses the inside of `#(...)`.
fn parse_term(term: &str) -> Option<Term> {
    let term = term.trim();
    let b = term.as_bytes();
    let (mut depth, mut op_at, mut i) = (1, None, 0);
    while i < b.len() {
        match b[i] {
            b'!' | b'=' | b'<' | b'>' | b'%' if depth == 1 && op_at.is_none() => op_at = Some(i),
            b'\\' => i += 1,
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            _ => {}
        }
        if depth == 0 {
            return None;
        }
        i += 1;
    }
    // An unbalanced term, a trailing backslash or an unclosed quote overruns the scan.
    if term.is_empty() || depth != 1 || i > b.len() {
        return None;
    }
    let path = |p: &str| match p.trim() {
        "" => Some(None),
        p => parse_path(p, false).map(Some),
    };
    let Some(at) = op_at else {
        return Some(Term {
            path: path(term)?,
            op: String::new(),
            val: String::new(),
        });
    };
    let v = term[at..].trim();
    let (n, v) = match v.as_bytes() {
        [b'!' | b'<' | b'>', b'=', ..] | [b'!', b'%', ..] => (2, v),
        [b'=', b'=', ..] => (1, &v[1..]),
        [b'!', _, ..] => (0, v),
        _ => (1, v),
    };
    let val = v[n..].trim();
    let val = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        if val.contains('\\') {
            serde_json::from_str(val).ok()?
        } else {
            val[1..val.len() - 1].to_owned()
        }
    } else {
        val.to_owned()
    };
    Some(Term {
        path: path(&term[..at])?,
        op: v[..n].to_owned(),
        val,
    })
}

/// '*' matches any run; with `query` (gjson `%`), '?' matches one char and '\' escapes.
fn glob(pattern: &str, s: &str, query: bool) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (pattern.chars().collect(), s.chars().collect());
    let (mut pi, mut si, mut star) = (0, 0, None);
    loop {
        if pi < p.len() {
            if p[pi] == '*' {
                star = Some((pi, si));
                pi += 1;
                continue;
            }
            // None takes any char; a trailing '\' has no literal and never matches.
            let (literal, step) = match p[pi] {
                '?' if query => (None, 1),
                '\\' if query => (Some(p.get(pi + 1)), 2),
                _ => (Some(Some(&p[pi])), 1),
            };
            if si < s.len() && literal.is_none_or(|c| c == Some(&s[si])) {
                pi += step;
                si += 1;
                continue;
            }
        } else if si == s.len() {
            return true;
        }
        // Backtrack: let the last '*' swallow one more char.
        match star {
            Some((sp, ss)) if ss < s.len() => {
                star = Some((sp, ss + 1));
                (pi, si) = (sp + 1, ss + 1);
            }
            _ => return false,
        }
    }
}

/// Go matchModelPattern: an empty pattern matches nothing.
fn wild(pattern: &str, s: &str) -> bool {
    let pattern = pattern.trim();
    !pattern.is_empty() && glob(pattern, s.trim(), false)
}

/// gjson's loose booleans for `~true` / `~false`.
fn truthy(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_f64() != Some(0.0)),
        Value::String(s) => match s.as_str() {
            "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
            "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn term_hit(item: &Value, t: &Term) -> bool {
    let nested = item.is_object() || item.is_array();
    let v = match &t.path {
        Some(p) if nested => resolve(item, p).first().and_then(|c| get(item, c)),
        Some(_) => return false,
        None if nested => None,
        None => Some(item),
    };
    let flag;
    let (v, val) = match t.val.strip_prefix('~') {
        Some(kind) => {
            flag = Value::Bool(match kind {
                "*" => v.is_some(),
                "null" => v.is_none_or(Value::is_null),
                "true" => v.and_then(truthy) == Some(true),
                "false" => v.is_none_or(|v| v.is_null() || truthy(v) == Some(false)),
                _ => return false,
            });
            (Some(&flag), "true")
        }
        None => (v, t.val.as_str()),
    };
    let Some(v) = v else { return false };
    let op = t.op.as_str();
    if op.is_empty() {
        return true;
    }
    let ord = match v {
        Value::String(s) => match op {
            "%" => return glob(val, s, true),
            "!%" => return !glob(val, s, true),
            _ => s.as_str().cmp(val),
        },
        Value::Number(n) => match n.as_f64().partial_cmp(&Some(val.parse().unwrap_or(0.0))) {
            Some(ord) => ord,
            None => return op == "!=",
        },
        // gjson orders false < true and only defines the comparisons that can hold.
        Value::Bool(b) => {
            return match (op, *b) {
                ("=", _) => val == b.to_string(),
                ("!=", _) => val != b.to_string(),
                (">", true) => val == "false",
                ("<", false) => val == "true",
                (">=", true) | ("<=", false) => true,
                _ => false,
            };
        }
        _ => return false,
    };
    match op {
        "=" => ord.is_eq(),
        "!=" => ord.is_ne(),
        "<" => ord.is_lt(),
        "<=" => ord.is_le(),
        ">" => ord.is_gt(),
        ">=" => ord.is_ge(),
        _ => false,
    }
}

/// Concrete key/index paths for `path` in `root`; queries and `#` expand against the current document.
fn resolve(root: &Value, path: &[Part]) -> Vec<Vec<String>> {
    let mut paths = vec![vec![]];
    for part in path {
        if let Part::Key(k) = part {
            paths.iter_mut().for_each(|p| p.push(k.clone()));
            continue;
        }
        let first_only = matches!(part, Part::Query(_, false));
        paths = paths
            .into_iter()
            .flat_map(|base| {
                let items = get(root, &base).and_then(Value::as_array);
                let hits = items.into_iter().flatten().enumerate().filter(|(_, item)| {
                    let Part::Query(ors, _) = part else {
                        return true;
                    };
                    ors.iter().any(|and| and.iter().all(|t| term_hit(item, t)))
                });
                hits.take(if first_only { 1 } else { usize::MAX })
                    .map(|(i, _)| [base.as_slice(), &[i.to_string()]].concat())
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    paths
}

/// Array index of a path component; oversized numbers saturate so they are refused, not wrapped.
fn index(key: &str) -> Option<usize> {
    (!key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()))
        .then(|| key.parse().unwrap_or(usize::MAX))
}

fn get<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, k| match v {
        Value::Object(m) => m.get(k),
        Value::Array(a) => a.get(index(k)?),
        _ => None,
    })
}

fn get_mut<'a>(v: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    path.iter().try_fold(v, |v, k| match v {
        Value::Object(m) => m.get_mut(k),
        Value::Array(a) => a.get_mut(index(k)?),
        _ => None,
    })
}

/// sjson write: creates missing objects, and arrays for numeric or "-1" keys, padding with nulls.
fn set(v: &mut Value, path: &[String], new: Value) -> bool {
    // Checked up front so a refused write leaves nothing half-created.
    if path.iter().any(|k| index(k).is_some_and(|i| i > MAX_PAD)) {
        return false;
    }
    let Some((k, rest)) = path.split_first() else {
        *v = new;
        return true;
    };
    let append = k == "-1" || k.is_empty();
    match v {
        Value::Object(m) => set(m.entry(k.as_str()).or_insert(Value::Null), rest, new),
        Value::Array(a) => {
            let Some(i) = (if append { Some(a.len()) } else { index(k) }) else {
                return false;
            };
            if i >= a.len() {
                a.resize(i + 1, Value::Null);
            }
            set(&mut a[i], rest, new)
        }
        _ => {
            *v = if append || index(k).is_some() {
                Value::Array(vec![])
            } else {
                Value::Object(Map::new())
            };
            set(v, path, new)
        }
    }
}

fn delete(v: &mut Value, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    match get_mut(v, parents) {
        Some(Value::Object(m)) => {
            m.shift_remove(last);
        }
        // Unlike writes, Go's document delete does not read "-1" as the last element.
        Some(Value::Array(a)) => {
            if let Some(i) = index(last).filter(|i| *i < a.len()) {
                a.remove(i);
            }
        }
        _ => {}
    }
}

/// JSON equality with numbers compared by value (Go decodes both sides to float64).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

fn from_protocol(protocol: &str) -> String {
    match protocol.trim().to_ascii_lowercase().as_str() {
        "openai-response" | "openai-responses" | "response" => "responses".to_owned(),
        other => other.to_owned(),
    }
}

struct Selector {
    name: String,
    protocol: String,
    from: String,
    headers: Vec<(String, String)>,
    /// (path, expected value, negated) from match / not-match.
    values: Vec<(Path, Value, bool)>,
    /// (path, negated) from exist / not-exist.
    present: Vec<(Path, bool)>,
}

impl Selector {
    fn hits(
        &self,
        model: &str,
        protocol: &str,
        from: &str,
        headers: &HeaderMap,
        body: &Value,
    ) -> bool {
        let any = |p: &Path, ok: &dyn Fn(&Value) -> bool| {
            resolve(body, p)
                .iter()
                .any(|c| get(body, c).is_some_and(ok))
        };
        (self.protocol.is_empty()
            || protocol.is_empty()
            || self.protocol.eq_ignore_ascii_case(protocol))
            && (self.from.is_empty() || self.from == from)
            && self.headers.iter().all(|(k, pattern)| {
                let mut values = headers.get_all(k.as_str()).iter();
                values.any(|v| wild(pattern, &String::from_utf8_lossy(v.as_bytes())))
            })
            && wild(&self.name, model)
            && self
                .values
                .iter()
                .all(|(p, want, negated)| any(p, &|v| same(v, want)) != *negated)
            && self
                .present
                .iter()
                .all(|(p, negated)| any(p, &|v| !v.is_null()) != *negated)
    }
}

struct Rule {
    models: Vec<Selector>,
    /// Filter rules carry null values.
    params: Vec<(Path, Value)>,
}

enum Target {
    /// Role and its one-based positions; no positions means every message of the role.
    Role(String, Vec<usize>),
    Paths(Vec<Path>),
}

enum Step {
    Literal(String, String),
    Regex(regex::Regex, String),
}

struct Replace {
    models: Vec<Selector>,
    target: Target,
    steps: Vec<Step>,
}

/// Text of one message: a string, or its text blocks (`input_text` too in Responses bodies).
fn content(v: &mut Value, responses: bool, edit: &mut dyn FnMut(&mut String)) {
    match v {
        Value::String(s) => edit(s),
        Value::Array(blocks) => {
            for b in blocks {
                let text = b["type"] == "text" || (responses && b["type"] == "input_text");
                if text
                    && b["thought"] != true
                    && let Some(Value::String(s)) = b.get_mut("text")
                {
                    edit(s);
                }
            }
        }
        _ => {}
    }
}

impl Replace {
    fn run(&self, body: &mut Value, protocol: &str) {
        let mut edit = |s: &mut String| {
            for step in &self.steps {
                *s = match step {
                    Step::Literal(from, to) => s.replace(from.as_str(), to),
                    Step::Regex(re, to) => re.replace_all(s, to.as_str()).into_owned(),
                };
            }
        };
        let (role, positions) = match &self.target {
            Target::Role(role, positions) => (role.as_str(), positions),
            Target::Paths(paths) => {
                // Duplicate resolved paths are replaced once per rule.
                let mut found: Vec<_> = paths.iter().flat_map(|p| resolve(body, p)).collect();
                found.sort();
                found.dedup();
                for p in found {
                    if let Some(Value::String(s)) = get_mut(body, &p) {
                        edit(s);
                    }
                }
                return;
            }
        };
        // shortcut: only the layouts of ported upstreams; add Claude and Gemini with those providers.
        let (array, system) = match protocol.trim().to_ascii_lowercase().as_str() {
            "openai" => ("messages", None),
            "codex" | "responses" | "response" | "openai-response" | "openai-responses" => {
                ("input", Some("instructions"))
            }
            _ => return,
        };
        let responses = system.is_some();
        let all = positions.is_empty();
        let last = positions.iter().max().copied().unwrap_or(0);
        let mut pos = 0;
        // Top-level instructions come before system messages and count as one message.
        if role == "system"
            && let Some(sys) = system.and_then(|k| body.get_mut(k))
        {
            pos += 1;
            if all || positions.contains(&pos) {
                content(sys, responses, &mut edit);
            }
        }
        match body.get_mut(array) {
            Some(Value::String(s)) if responses => {
                if role == "user" && (all || positions.contains(&1)) {
                    edit(s);
                }
            }
            Some(Value::Array(messages)) => {
                for m in messages {
                    if !all && pos >= last {
                        break;
                    }
                    let item = responses && m.get("type").is_some_and(|t| *t != "message");
                    if !m.is_object() || m["role"] != role || item {
                        continue;
                    }
                    pos += 1;
                    if (all || positions.contains(&pos))
                        && let Some(c) = m.get_mut("content")
                    {
                        content(c, responses, &mut edit);
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Default)]
pub struct Payload {
    /// default then default-raw: first write wins, only where the client sent nothing.
    default: Vec<Rule>,
    /// override then override-raw: last write wins.
    over: Vec<Rule>,
    replace: Vec<Replace>,
    filter: Vec<Rule>,
}

fn seq(v: Option<&Yaml>) -> impl Iterator<Item = &Yaml> {
    v.and_then(Yaml::as_sequence).into_iter().flatten()
}

fn path(p: &str, each: bool) -> Option<Path> {
    let parsed = parse_path(p, each);
    if parsed.is_none() {
        eprintln!("payload: path {p:?} uses gjson syntax the Rust port does not evaluate; ignored");
    }
    parsed
}

/// A selector with an unsupported condition path is dropped: guessing could apply a rule Go would not.
fn selectors(rule: &Yaml) -> Vec<Selector> {
    let one = |m: &Yaml| {
        let mut s = Selector {
            name: text(m.get("name")),
            protocol: text(m.get("protocol")),
            from: from_protocol(&text(m.get("from-protocol"))),
            headers: vec![],
            values: vec![],
            present: vec![],
        };
        for (k, v) in m
            .get("headers")
            .and_then(Yaml::as_mapping)
            .into_iter()
            .flatten()
        {
            if let Some(k) = k.as_str().map(str::trim).filter(|k| !k.is_empty()) {
                s.headers.push((k.to_owned(), text(Some(v))));
            }
        }
        for (key, negated) in [("match", false), ("not-match", true)] {
            for (k, v) in seq(m.get(key)).filter_map(Yaml::as_mapping).flatten() {
                if let Some(k) = k.as_str().filter(|k| !k.trim().is_empty()) {
                    s.values
                        .push((path(k, false)?, serde_json::to_value(v).ok()?, negated));
                }
            }
        }
        for (key, negated) in [("exist", false), ("not-exist", true)] {
            for k in seq(m.get(key)).filter_map(Yaml::as_str) {
                if !k.trim().is_empty() {
                    s.present.push((path(k, false)?, negated));
                }
            }
        }
        Some(s)
    };
    seq(rule.get("models")).filter_map(one).collect()
}

fn rules(v: Option<&Yaml>, raw: bool) -> Result<Vec<Rule>> {
    let mut out = vec![];
    'rule: for r in seq(v) {
        let mut params = vec![];
        for (k, v) in r
            .get("params")
            .and_then(Yaml::as_mapping)
            .into_iter()
            .flatten()
        {
            let value = match v {
                Yaml::String(s) if raw => match serde_json::from_str(s) {
                    Ok(v) => v,
                    Err(_) => {
                        // Go drops the whole rule rather than send a broken body.
                        eprintln!("payload: raw rule dropped: invalid JSON for {k:?}");
                        continue 'rule;
                    }
                },
                Yaml::Null if raw => continue,
                v => serde_json::to_value(v).context("payload: params must be JSON values")?,
            };
            let key = k.as_str().filter(|k| !k.trim().is_empty());
            if let Some(p) = key.and_then(|k| path(k, false)) {
                params.push((p, value));
            }
        }
        out.push(Rule {
            models: selectors(r),
            params,
        });
    }
    Ok(out)
}

fn replaces(v: Option<&Yaml>) -> Result<Vec<Replace>> {
    let mut out = vec![];
    for (i, r) in seq(v).enumerate() {
        let field = |k: &str| {
            r.get("target")
                .and_then(|t| t.get(k))
                .filter(|v| !v.is_null())
        };
        let role = text(field("role"));
        let all = field("all").and_then(Yaml::as_bool).unwrap_or(false);
        let positions = seq(field("positions"))
            .map(|p| {
                p.as_i64()
                    .context("payload replacement positions must be integers")
            })
            .collect::<Result<Vec<_>>>()?;
        let paths = match field("paths") {
            None => None,
            Some(paths) => Some(
                paths
                    .as_sequence()
                    .context("payload replacement paths must be a list")?
                    .iter()
                    .map(|p| {
                        p.as_str()
                            .context("payload replacement paths must be strings")
                    })
                    .collect::<Result<Vec<_>>>()?,
            ),
        };
        let target = match paths {
            Some(paths)
                if !paths.is_empty()
                    && role.is_empty()
                    && !all
                    && positions.is_empty()
                    && paths.iter().all(|p| !p.trim().is_empty()) =>
            {
                Some(Target::Paths(
                    paths.iter().filter_map(|p| path(p, true)).collect(),
                ))
            }
            None if ["system", "developer", "user"].contains(&role.as_str())
                && all == positions.is_empty()
                && positions.iter().all(|p| *p >= 1) =>
            {
                Some(Target::Role(
                    role,
                    positions.iter().map(|p| *p as usize).collect(),
                ))
            }
            _ => None,
        };
        let mut steps = vec![];
        let mut valid = true;
        for (j, entry) in seq(r.get("replacements")).enumerate() {
            let pairs = entry
                .as_mapping()
                .context("payload replacement must be a mapping")?
                .iter()
                .map(|(k, v)| k.as_str().zip(v.as_str()))
                .collect::<Option<Vec<_>>>()
                .context("payload replacement operands must be strings")?;
            let regex = |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| *v);
            match (pairs.as_slice(), regex("pattern"), regex("replacement")) {
                ([(from, _)], ..) if from.is_empty() => valid = false,
                ([(from, to)], ..) => {
                    steps.push(Step::Literal((*from).to_owned(), (*to).to_owned()))
                }
                ([_, _], Some(pattern), Some(to)) => match regex::Regex::new(pattern) {
                    Ok(re) if !pattern.is_empty() => steps.push(Step::Regex(re, to.to_owned())),
                    _ => eprintln!(
                        "payload.replace rule {} replacement {} skipped: invalid regex",
                        i + 1,
                        j + 1
                    ),
                },
                _ => bail!(
                    "payload replacement must contain either one string mapping or pattern and replacement"
                ),
            }
        }
        match target {
            Some(target) if valid && !steps.is_empty() => out.push(Replace {
                models: selectors(r),
                target,
                steps,
            }),
            _ => eprintln!("payload.replace rule {} dropped: invalid rule", i + 1),
        }
    }
    Ok(out)
}

impl Payload {
    pub fn parse(v: Option<&Yaml>) -> Result<Self> {
        let Some(v) = v else {
            return Ok(Self::default());
        };
        let both = |plain: &str, raw: &str| -> Result<Vec<Rule>> {
            let mut out = rules(v.get(plain), false)?;
            out.extend(rules(v.get(raw), true)?);
            Ok(out)
        };
        let filter = seq(v.get("filter")).map(|r| Rule {
            models: selectors(r),
            params: seq(r.get("params"))
                .filter_map(Yaml::as_str)
                .filter(|k| !k.trim().is_empty())
                .filter_map(|k| Some((path(k, false)?, Value::Null)))
                .collect(),
        });
        Ok(Self {
            default: both("default", "default-raw")?,
            over: both("override", "override-raw")?,
            replace: replaces(v.get("replace"))?,
            filter: filter.collect(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.default.is_empty()
            && self.over.is_empty()
            && self.replace.is_empty()
            && self.filter.is_empty()
    }

    /// Runs after every built-in mutation. `original` is the translated client body before them,
    /// so defaults fill only what the client did not send. `models` is (upstream, requested).
    pub fn apply(
        &self,
        body: &mut Value,
        original: &Value,
        protocol: &str,
        from: &str,
        models: (&str, &str),
        headers: &HeaderMap,
    ) {
        let from = from_protocol(from);
        // Go candidates: upstream model, requested base, requested with its "(suffix)".
        let requested = models.1.trim();
        let base = requested
            .strip_suffix(')')
            .and_then(|m| m.rfind('(').map(|i| &m[..i]))
            .unwrap_or(requested);
        let models = [models.0, base, requested];
        let hit = |selectors: &[Selector], body: &Value| {
            models.iter().any(|m| {
                !m.trim().is_empty()
                    && selectors
                        .iter()
                        .any(|s| s.hits(m, protocol, &from, headers, body))
            })
        };
        let mut applied = HashSet::new();
        for r in &self.default {
            if !hit(&r.models, body) {
                continue;
            }
            for (path, value) in &r.params {
                for p in resolve(body, path) {
                    if get(original, &p).is_none()
                        && !applied.contains(&p)
                        && set(body, &p, value.clone())
                    {
                        applied.insert(p);
                    }
                }
            }
        }
        for r in &self.over {
            if !hit(&r.models, body) {
                continue;
            }
            for (path, value) in &r.params {
                for p in resolve(body, path) {
                    set(body, &p, value.clone());
                }
            }
        }
        for r in &self.replace {
            if hit(&r.models, body) {
                r.run(body, protocol);
            }
        }
        for r in &self.filter {
            if !hit(&r.models, body) {
                continue;
            }
            for (path, _) in &r.params {
                // Highest index first so earlier removals do not shift later ones.
                for p in resolve(body, path).iter().rev() {
                    delete(body, p);
                }
            }
        }
    }
}

/// Runs the corpus of tests/payload/cases.json for comparison with Go (tests/payload/oracle.go).
pub fn oracle(path: &std::path::Path) -> Result<()> {
    let mut cases: Vec<Value> = serde_json::from_slice(&std::fs::read(path)?)?;
    for c in &mut cases {
        let s = |k: &str| c[k].as_str().unwrap_or_default().to_owned();
        let (protocol, from, model, requested) =
            (s("protocol"), s("from"), s("model"), s("requested"));
        let yaml: Yaml = serde_yaml_ng::from_str(&s("config"))?;
        let mut headers = HeaderMap::new();
        for (k, v) in c["headers"].as_object().into_iter().flatten() {
            headers.append(
                hyper::header::HeaderName::from_bytes(k.as_bytes())?,
                v.as_str().unwrap_or_default().parse()?,
            );
        }
        let mut body = c["body"].clone();
        let original = if c["original"].is_null() {
            &c["body"]
        } else {
            &c["original"]
        };
        c["output"] = match Payload::parse(yaml.get("payload")) {
            Ok(rules) => {
                rules.apply(
                    &mut body,
                    original,
                    &protocol,
                    &from,
                    (&model, &requested),
                    &headers,
                );
                body
            }
            Err(_) => serde_json::json!({"config_error": true}),
        };
    }
    println!("{}", serde_json::to_string_pretty(&cases)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(yaml: &str, body: Value) -> Value {
        let rules = Payload::parse(Some(&serde_yaml_ng::from_str(yaml).unwrap())).unwrap();
        let mut out = body.clone();
        rules.apply(
            &mut out,
            &body,
            "codex",
            "openai",
            ("gpt-up", "gpt-test(high)"),
            &HeaderMap::new(),
        );
        out
    }

    #[test]
    fn rules_run_in_go_order_with_query_paths() {
        let out = run(
            r##"
default:
  - models: [{name: "gpt-*", protocol: codex}]
    params: {temperature: 0.5, "reasoning.effort": low}
override:
  - models: [{name: gpt-test, exist: ['tools.#(type=="web_search").type']}]
    params: {'tools.#(type=="function")#.strict': true, "a.1.b": 1}
override-raw:
  - models: [{name: "*", from-protocol: responses}]
    params: {skipped: "1"}
replace:
  - models: [{name: "*"}]
    target: {paths: ['tools.#.name']}
    replacements: [{pattern: '^f(\d)$', replacement: 'fn_${1}'}]
filter:
  - models: [{name: "*", not-match: [{temperature: 0.5}]}]
    params: ['tools.#(type=="web_search"||name=="fn_2")#', store]
"##,
            json!({"model": "gpt-up", "temperature": 1, "store": false, "tools": [
                {"type": "function", "name": "f1"},
                {"type": "web_search"},
                {"type": "function", "name": "f2"}]}),
        );
        assert_eq!(
            out,
            json!({"model": "gpt-up", "temperature": 1,
                "tools": [{"type": "function", "name": "fn_1", "strict": true}],
                "reasoning": {"effort": "low"}, "a": [null, {"b": 1}]})
        );
    }

    #[test]
    fn unsupported_gjson_syntax_is_refused() {
        for p in ["a.*", "a.#", "a|b", "a.@reverse", "#(x", "a.#()", ":1"] {
            assert!(parse_path(p, false).is_none(), "{p}");
        }
        assert!(parse_path(r"a\.b.#(k\*y>=2)#.c", false).is_some());
        let mut v = json!({"a": [1]});
        assert!(!set(&mut v, &["a".into(), "x".into()], json!(1)));
        assert!(!set(&mut v, &["b".into(), "99999999999".into()], json!(1)));
        assert_eq!(v, json!({"a": [1]}));
    }
}
