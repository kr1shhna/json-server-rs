use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header::CONTENT_TYPE},
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::Parser;
use serde_json::{Map, Value, json};
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::HashMap,
    ops::Range,
    path::{Path as FsPath, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, SystemTime},
};
use tower_http::services::ServeDir;

#[derive(Parser)]
#[command(version, about = "A fake REST API from a JSON file")]
struct Args {
    /// Path to the JSON db file (top-level object: arrays become collections, objects become singletons)
    file: PathBuf,
    #[arg(short, long, env = "PORT", default_value_t = 3000)]
    port: u16,
    /// Address to listen on. Use 0.0.0.0 to accept connections from other machines or containers
    #[arg(long, env = "HOST", default_value = "127.0.0.1")]
    host: String,
    /// Folder of static files to serve; repeatable. ./public is served automatically if it exists
    #[arg(short = 's', long = "static")]
    static_dirs: Vec<PathBuf>,
    /// Don't reload the data when the file is edited by hand
    #[arg(long)]
    no_watch: bool,
    /// Accepted so json-server 0.17 commands work; watching is already on by default
    #[arg(short, long, conflicts_with = "no_watch")]
    watch: bool,
    /// JSON file of URL rewrites, like {"/api/*": "/$1", "/blog/:id": "/posts/:id"}
    #[arg(short, long)]
    routes: Option<PathBuf>,
    /// Reject every change with 403, so the data can only be read
    #[arg(long, visible_alias = "ro")]
    read_only: bool,
    /// Wait this many milliseconds before each response, to see how a client handles a slow server
    #[arg(short, long, default_value_t = 0)]
    delay: u64,
}

/// Equality index for one field: value key (see `eq_key`) -> ascending positions of the items holding it.
type EqIndex = HashMap<String, Vec<usize>>;
type EqIndexes = HashMap<String, HashMap<String, EqIndex>>;
/// Indexes are built on first use; cap them so queries on many distinct field names can't grow memory.
const MAX_EQ_INDEXES: usize = 64;

struct Db {
    data: Map<String, Value>,
    /// per collection: id -> position in its array
    index: HashMap<String, HashMap<String, usize>>,
    /// per collection: next auto-assigned numeric id
    next: HashMap<String, u64>,
    /// per collection, per field: equality index, built lazily by readers, kept current by writers
    eq: RwLock<EqIndexes>,
    /// per collection: `q=` search text; built lazily, kept current by writers
    texts: RwLock<HashMap<String, Texts>>,
    file: PathBuf,
}

impl Db {
    fn new(data: Map<String, Value>, file: PathBuf) -> Self {
        let arrays = || {
            data.iter()
                .filter_map(|(k, v)| v.as_array().map(|a| (k.clone(), a)))
        };
        let index = arrays().map(|(k, a)| (k, id_index(a))).collect();
        let next = arrays()
            .map(|(k, a)| {
                (
                    k,
                    a.iter().filter_map(|i| i["id"].as_u64()).max().unwrap_or(0) + 1,
                )
            })
            .collect();
        Db {
            data,
            index,
            next,
            eq: RwLock::default(),
            texts: RwLock::default(),
            file,
        }
    }

    /// After a change that moves or rewrites many items of `c`: rebuild its id index and let the
    /// lazy indexes rebuild on next use.
    fn reindex(&mut self, c: &str) {
        if let Some(a) = self.data.get(c).and_then(Value::as_array) {
            self.index.insert(c.to_string(), id_index(a));
        }
        self.eq.get_mut().unwrap().remove(c);
        self.texts.get_mut().unwrap().remove(c);
    }
}

fn id_index(items: &[Value]) -> HashMap<String, usize> {
    let ids = items.iter().enumerate();
    ids.filter_map(|(i, it)| idstr(it).map(|id| (id, i)))
        .collect()
}

/// One cached GET response: (version it was built at, body, x-total-count).
#[derive(Default)]
struct Slot {
    data: RwLock<Option<(u64, Bytes, Option<usize>)>>,
}

/// Serialized GET responses keyed by path+query.
#[derive(Default)]
struct Cache {
    map: HashMap<String, Arc<Slot>>,
    bytes: usize,
}
// a dev server sees few distinct queries; keep memory small rather than cache everything
const CACHE_MAX_BYTES: usize = 16 << 20;
const CACHE_MAX_ENTRIES: usize = 50_000;

struct App {
    db: RwLock<Db>,
    /// bumped on every change to the data, while the write lock is held
    version: AtomicU64,
    cache: Mutex<Cache>,
    pending: AtomicBool,
    dirty: tokio::sync::Notify,
    static_dirs: Vec<PathBuf>,
    /// the db file's (modified time, size) as last written or read by us, so the watcher skips our own saves
    stamp: Mutex<Option<(SystemTime, u64)>>,
}
type Shared = Arc<App>;
type Res<T> = Result<T, StatusCode>;

impl App {
    /// Call while holding the write lock: invalidates cached reads, schedules a file write.
    fn saved(&self) {
        // shortcut: any write invalidates every cached response; use per-collection versions if write-heavy mixed traffic matters
        self.version.fetch_add(1, SeqCst);
        self.pending.store(true, SeqCst);
        self.dirty.notify_one();
    }
}

fn text(f: &Value) -> Cow<'_, str> {
    match f {
        Value::String(s) => s.as_str().into(),
        _ => f.to_string().into(),
    }
}

/// Like `text`, but formats non-strings into a reusable buffer instead of allocating per call.
fn text_in<'a>(f: &'a Value, buf: &'a mut String) -> &'a str {
    match f {
        Value::String(s) => s,
        _ => {
            use std::fmt::Write;
            buf.clear();
            let _ = write!(buf, "{f}");
            buf
        }
    }
}

/// Field lookup. A linear key scan beats IndexMap's SipHash on the small objects typical of a db file.
fn field<'a>(it: &'a Value, name: &str) -> Option<&'a Value> {
    let o = it.as_object()?;
    if o.len() <= 16 {
        o.iter().find(|(k, _)| k.as_str() == name).map(|(_, v)| v)
    } else {
        o.get(name)
    }
}

/// Like `field`, but `author.name` and `tags.0` reach into nested objects and arrays, as json-server
/// does. An exact key wins, so a key that itself contains a dot still works.
fn path_get<'a>(it: &'a Value, name: &str) -> Option<&'a Value> {
    field(it, name).or_else(|| {
        if !name.contains('.') {
            return None;
        }
        name.split('.').try_fold(it, |v, seg| match v {
            Value::Array(a) => a.get(seg.parse::<usize>().ok()?),
            _ => field(v, seg),
        })
    })
}

/// Case-insensitive substring; `needle` must already be lowercase. No allocation for ASCII text.
fn contains_ci(hay: &str, needle: &str) -> bool {
    if hay.is_ascii() && needle.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    } else {
        hay.to_lowercase().contains(needle)
    }
}

/// Case-insensitive prefix (`end` false) or suffix (`end` true); `needle` must already be lowercase.
fn affix_ci(hay: &str, needle: &str, end: bool) -> bool {
    if hay.is_ascii() && needle.is_ascii() {
        let (h, n) = (hay.as_bytes(), needle.as_bytes());
        let part = if end {
            h.len().checked_sub(n.len()).map(|s| &h[s..])
        } else {
            h.get(..n.len())
        };
        part.is_some_and(|p| p.eq_ignore_ascii_case(n))
    } else if end {
        hay.to_lowercase().ends_with(needle)
    } else {
        hay.to_lowercase().starts_with(needle)
    }
}

fn idstr(v: &Value) -> Option<String> {
    v.get("id").map(|i| text(i).into_owned())
}

fn cmp(a: &Value, b: &Value) -> Ordering {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => text(a).cmp(&text(b)),
    }
}

/// English singular of a collection name, for foreign keys: posts -> post, categories -> category.
// shortcut: suffix rules only, so irregular words (people, children) need regular names; add a table if asked
fn singular(w: &str) -> String {
    if let Some(stem) = w.strip_suffix("ies").filter(|s| !s.is_empty()) {
        format!("{stem}y")
    } else if ["sses", "shes", "ches", "xes", "zes"]
        .iter()
        .any(|s| w.ends_with(s))
    {
        w[..w.len() - 2].to_string()
    } else if w.ends_with('s') && !w.ends_with("ss") {
        w[..w.len() - 1].to_string()
    } else {
        w.to_string()
    }
}

/// English plural, the inverse of `singular`: post -> posts, category -> categories.
fn plural(w: &str) -> String {
    let vowel_y = ["ay", "ey", "iy", "oy", "uy"]
        .iter()
        .any(|s| w.ends_with(s));
    if w.ends_with('y') && !vowel_y {
        format!("{}ies", &w[..w.len() - 1])
    } else if ["s", "x", "z", "ch", "sh"].iter().any(|s| w.ends_with(s)) {
        format!("{w}es")
    } else {
        format!("{w}s")
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Like,
    Contains,
    StartsWith,
    EndsWith,
}

fn op_named(name: &str) -> Option<Op> {
    Some(match name {
        "eq" => Op::Eq,
        "ne" => Op::Ne,
        "gt" => Op::Gt,
        "gte" => Op::Gte,
        "lt" => Op::Lt,
        "lte" => Op::Lte,
        "in" => Op::In,
        "like" => Op::Like,
        "contains" => Op::Contains,
        "startsWith" => Op::StartsWith,
        "endsWith" => Op::EndsWith,
        _ => return None,
    })
}

/// Splits `views:gte` (json-server 1.0) or `views_gte` (0.17) into field and operator.
/// An unknown `:op` returns `None` and the parameter is ignored, as in json-server 1.0.
fn split_key(k: &str) -> Option<(&str, Op)> {
    if let Some((path, op)) = k.rsplit_once(':') {
        return if op.is_empty() {
            Some((path, Op::Eq))
        } else {
            op_named(op).map(|o| (path, o))
        };
    }
    match k.rsplit_once('_') {
        Some((path, op)) if !path.is_empty() => {
            Some(op_named(op).map_or((k, Op::Eq), |o| (path, o)))
        }
        _ => Some((k, Op::Eq)),
    }
}

/// A `field[_op]=value` query parameter, parsed once per request rather than once per item.
struct Filter {
    /// field name, or a dotted path like `author.name`
    field: String,
    op: Op,
    raw: String,
    lower: String,
    num: Value,
    /// the alternatives of an `in` filter, each an equality filter
    parts: Vec<Filter>,
    /// `_like` with regex syntax; plain text uses the faster substring match instead
    re: Option<regex_lite::Regex>,
}

impl Filter {
    fn new(field: &str, op: Op, raw: &str) -> Self {
        let parts = if op == Op::In {
            raw.split(',')
                .map(|p| Filter::new(field, Op::Eq, p.trim()))
                .collect()
        } else {
            Vec::new()
        };
        Self::with_parts(field, op, raw, parts)
    }

    fn with_parts(field: &str, op: Op, raw: &str, parts: Vec<Filter>) -> Self {
        let num = raw.parse::<f64>().map_or_else(|_| json!(raw), |n| json!(n));
        // shortcut: regex-lite folds case for ASCII only, so `(?i)` misses e.g. Σ/σ; switch to the regex crate if that matters
        let has_syntax = raw.contains(['.', '*', '+', '?', '^', '$', '[', '(', '|', '{', '\\']);
        let re = (op == Op::Like && has_syntax)
            .then(|| {
                regex_lite::RegexBuilder::new(raw)
                    .case_insensitive(true)
                    .build()
                    .ok()
            })
            .flatten(); // invalid regex: fall back to a plain substring match
        Filter {
            field: field.to_string(),
            op,
            raw: raw.to_string(),
            lower: raw.to_lowercase(),
            num,
            parts,
            re,
        }
    }

    /// A filter from a `_where` JSON value; `in` takes an array or a comma-separated string.
    fn from_json(field: &str, op: Op, v: &Value) -> Self {
        match (op, v) {
            (Op::In, Value::Array(vs)) => {
                let parts = vs
                    .iter()
                    .map(|v| Filter::new(field, Op::Eq, &text(v)))
                    .collect();
                Self::with_parts(field, op, "", parts)
            }
            _ => Filter::new(field, op, &text(v)),
        }
    }

    fn eq(&self, f: &Value, buf: &mut String) -> bool {
        match f {
            Value::String(s) => *s == self.raw,
            Value::Number(n) => self.num.as_f64().is_some_and(|r| n.as_f64() == Some(r)),
            _ => text_in(f, buf) == self.raw,
        }
    }

    fn matches(&self, it: &Value, buf: &mut String) -> bool {
        let Some(f) = path_get(it, &self.field) else {
            return false;
        };
        let string = || f.as_str();
        match self.op {
            Op::Eq => self.eq(f, buf),
            Op::Ne => !self.eq(f, buf),
            Op::Gt => cmp(f, &self.num) == Ordering::Greater,
            Op::Gte => cmp(f, &self.num) != Ordering::Less,
            Op::Lt => cmp(f, &self.num) == Ordering::Less,
            Op::Lte => cmp(f, &self.num) != Ordering::Greater,
            Op::In => self.parts.iter().any(|p| p.eq(f, buf)),
            Op::Like => match &self.re {
                Some(re) => re.is_match(text_in(f, buf)),
                None => contains_ci(text_in(f, buf), &self.lower),
            },
            Op::Contains => string().is_some_and(|s| contains_ci(s, &self.lower)),
            Op::StartsWith => string().is_some_and(|s| affix_ci(s, &self.lower, false)),
            Op::EndsWith => string().is_some_and(|s| affix_ci(s, &self.lower, true)),
        }
    }

    /// Equality-style filters, which an `EqIndex` can answer.
    fn indexable(&self) -> bool {
        matches!(self.op, Op::Eq | Op::In)
    }
}

fn num_key(x: f64) -> String {
    format!("n:{}", if x == 0.0 { 0.0 } else { x }) // -0 == 0, as in Filter's numeric compare
}

/// Index key with exactly Filter's `Eq` semantics: strings by text, numbers by numeric value, the rest by JSON text.
fn eq_key(v: &Value) -> String {
    match v {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => num_key(n.as_f64().unwrap_or(f64::NAN)),
        _ => format!("o:{v}"),
    }
}

fn build_eq(items: &[Value], name: &str) -> EqIndex {
    let mut idx = EqIndex::new();
    for (i, it) in items.iter().enumerate() {
        if let Some(v) = path_get(it, name) {
            idx.entry(eq_key(v)).or_default().push(i);
        }
    }
    idx
}

/// Positions matching an `Eq` or `In` filter: the union of the string, number and other keys
/// each raw value can mean.
fn eq_lookup<'i>(idx: &'i EqIndex, f: &Filter) -> Cow<'i, [usize]> {
    let mut keys = Vec::new();
    for p in if f.op == Op::In {
        f.parts.iter().collect()
    } else {
        vec![f]
    } {
        keys.extend([format!("s:{}", p.raw), format!("o:{}", p.raw)]);
        if let Some(r) = p.num.as_f64() {
            keys.push(num_key(r));
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let lists: Vec<&Vec<usize>> = keys.iter().filter_map(|k| idx.get(k)).collect();
    match lists.as_slice() {
        [] => Cow::Borrowed(&[]),
        [one] => Cow::Borrowed(one.as_slice()),
        many => {
            let mut all: Vec<usize> = many.iter().flat_map(|l| l.iter().copied()).collect();
            all.sort_unstable();
            all.dedup();
            Cow::Owned(all)
        }
    }
}

/// Writers: add the item at position `i` to every equality index of collection `c`.
fn eq_add(eq: &mut EqIndexes, c: &str, i: usize, item: &Value) {
    for (name, idx) in eq.get_mut(c).into_iter().flatten() {
        if let Some(v) = path_get(item, name) {
            let list = idx.entry(eq_key(v)).or_default();
            list.insert(list.partition_point(|&p| p < i), i);
        }
    }
}

/// Writers: drop the item at position `i` from every equality index of collection `c`.
fn eq_remove(eq: &mut EqIndexes, c: &str, i: usize, item: &Value) {
    for (name, idx) in eq.get_mut(c).into_iter().flatten() {
        if let Some(v) = path_get(item, name) {
            let key = eq_key(v);
            if let Some(list) = idx.get_mut(&key) {
                if let Ok(p) = list.binary_search(&i) {
                    list.remove(p);
                }
                if list.is_empty() {
                    idx.remove(&key);
                }
            }
        }
    }
}

/// What `q=` searches: each value lowercased on its own (so case folding never crosses values), joined by \0.
fn search_text(item: &Value) -> String {
    let mut buf = String::new();
    item.as_object().map_or_else(String::new, |o| {
        o.values()
            .map(|v| text_in(v, &mut buf).to_lowercase())
            .collect::<Vec<_>>()
            .join("\0")
    })
}

/// A collection's `q=` search text in one buffer: each item's `search_text` followed by \0, so a single
/// SIMD substring search covers the whole collection. A needle without \0 can never span two items.
#[derive(Default)]
struct Texts {
    buf: String,
    /// where each item's text starts in `buf`
    starts: Vec<usize>,
}

impl Texts {
    fn build(items: &[Value]) -> Self {
        let mut t = Texts::default();
        items.iter().for_each(|it| t.push(it));
        t
    }

    fn push(&mut self, item: &Value) {
        self.starts.push(self.buf.len());
        self.buf.push_str(&search_text(item));
        self.buf.push('\0');
    }

    /// Replaces item `i`'s text, or removes it (`None`), shifting every later offset.
    fn replace(&mut self, i: usize, item: Option<&Value>) {
        let span = self.starts[i]..self.starts.get(i + 1).copied().unwrap_or(self.buf.len());
        let new = item.map(|it| search_text(it) + "\0").unwrap_or_default();
        let delta = new.len() as isize - span.len() as isize;
        self.buf.replace_range(span, &new);
        let from = if item.is_some() {
            i + 1
        } else {
            self.starts.remove(i);
            i
        };
        self.starts[from..]
            .iter_mut()
            .for_each(|s| *s = s.wrapping_add_signed(delta));
    }

    /// Ascending positions of the items whose text contains `needle` (lowercase, no \0).
    fn find(&self, needle: &str) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for at in memchr::memmem::find_iter(self.buf.as_bytes(), needle.as_bytes()) {
            let i = self.starts.partition_point(|&s| s <= at) - 1;
            if out.last() != Some(&i) {
                out.push(i);
            }
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Paging {
    All,
    /// 0.17: `_page` and/or `_limit`, answered with a plain array
    Page {
        page: usize,
        limit: usize,
    },
    /// 0.17: `_start`, `_end`, `_limit`
    Slice {
        start: usize,
        end: Option<usize>,
    },
    /// 1.0: `_per_page`, answered with `{first, prev, next, last, pages, items, data}`
    Envelope {
        page: usize,
        per: usize,
    },
}

/// A `_where` condition: every filter in `all`, and in each `or` group at least one branch.
#[derive(Default)]
struct Where {
    all: Vec<Filter>,
    any: Vec<Vec<Where>>,
}

impl Where {
    /// `{"views": {"gte": 100}, "author": {"name": {"eq": "a"}}, "or": [{...}, {...}]}`, as in json-server 1.0.
    /// A plain value means equality (json-server 1.0 never matches it). Returns false for a malformed `or`.
    fn parse(v: &Map<String, Value>, prefix: &str, out: &mut Where) -> bool {
        for (k, val) in v {
            if k == "or" && prefix.is_empty() {
                let Some(alts) = val.as_array() else {
                    return false;
                };
                let mut group = Vec::new();
                for alt in alts {
                    let mut w = Where::default();
                    if !alt.as_object().is_some_and(|o| Where::parse(o, "", &mut w)) {
                        return false;
                    }
                    group.push(w);
                }
                out.any.push(group);
                continue;
            }
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            match val {
                Value::Object(o) if o.keys().any(|op| op_named(op).is_some()) => {
                    // unknown operator keys are ignored, as in json-server
                    let ops = o
                        .iter()
                        .filter_map(|(op, v)| op_named(op).map(|op| (op, v)));
                    out.all
                        .extend(ops.map(|(op, v)| Filter::from_json(&path, op, v)));
                }
                Value::Object(o) => {
                    if !Where::parse(o, &path, out) {
                        return false;
                    }
                }
                _ => out.all.push(Filter::from_json(&path, Op::Eq, val)),
            }
        }
        true
    }

    fn matches(&self, it: &Value, buf: &mut String) -> bool {
        self.all.iter().all(|f| f.matches(it, buf))
            && self
                .any
                .iter()
                .all(|alts| alts.iter().any(|w| w.matches(it, buf)))
    }
}

/// A list query, parsed once per request.
struct Parsed<'q> {
    filters: Vec<Filter>,
    /// `or` groups from `_where`
    any: Vec<Vec<Where>>,
    /// `_where` was not a valid JSON object
    bad: bool,
    search: Option<String>,
    /// (field, descending)
    sort: Vec<(&'q str, bool)>,
    paging: Paging,
}

impl<'q> Parsed<'q> {
    fn new(q: &'q HashMap<String, String>) -> Self {
        let mut filters: Vec<Filter> = q
            .iter()
            .filter(|(k, _)| !k.starts_with('_') && *k != "q")
            .filter_map(|(k, v)| split_key(k).map(|(field, op)| Filter::new(field, op, v)))
            .collect();
        // `_where` adds to the other filters (json-server 1.0 uses it instead of them)
        let (mut any, mut bad) = (Vec::new(), false);
        if let Some(w) = q.get("_where") {
            let mut parsed = Where::default();
            match serde_json::from_str::<Value>(w) {
                Ok(Value::Object(o)) if Where::parse(&o, "", &mut parsed) => {
                    filters.extend(parsed.all);
                    any = parsed.any;
                }
                _ => bad = true,
            }
        }
        let get = |k: &str| q.get(k).and_then(|v| v.trim().parse::<usize>().ok());
        let positive = |k: &str| get(k).filter(|n| *n > 0);
        let paging = if q.contains_key("_per_page") {
            Paging::Envelope {
                page: positive("_page").unwrap_or(1),
                per: positive("_per_page").unwrap_or(1),
            }
        } else if q.contains_key("_start") || q.contains_key("_end") {
            let start = get("_start").unwrap_or(0);
            Paging::Slice {
                start,
                end: get("_end").or(get("_limit").map(|l| start.saturating_add(l))),
            }
        } else if q.contains_key("_page") || q.contains_key("_limit") {
            Paging::Page {
                page: positive("_page").unwrap_or(1),
                limit: positive("_limit").unwrap_or(10),
            }
        } else {
            Paging::All
        };
        // `_sort=views,-likes` (1.0) and `_sort=views,likes&_order=asc,desc` (0.17)
        let orders: Vec<&str> = q
            .get("_order")
            .map_or(Vec::new(), |o| o.split(',').map(str::trim).collect());
        let sort = q.get("_sort").map_or(Vec::new(), |s| {
            s.split(',')
                .map(str::trim)
                .filter(|f| !f.is_empty() && *f != "-")
                .enumerate()
                .map(|(i, f)| match f.strip_prefix('-') {
                    Some(f) => (f, true),
                    None => (
                        f,
                        orders
                            .get(i)
                            .or(orders.last())
                            .is_some_and(|o| o.eq_ignore_ascii_case("desc")),
                    ),
                })
                .collect()
        });
        Parsed {
            filters,
            any,
            bad,
            search: q.get("q").map(|s| s.to_lowercase()),
            sort,
            paging,
        }
    }

    /// Page number and page count for the 1.0 envelope; the page is clamped into range, as json-server does.
    fn envelope_page(page: usize, per: usize, len: usize) -> (usize, usize) {
        let pages = len.div_ceil(per).max(1);
        (page.clamp(1, pages), pages)
    }

    fn window(&self, len: usize) -> Range<usize> {
        let span = |start: usize, end: usize| start.min(len)..end.min(len).max(start.min(len));
        match self.paging {
            Paging::All => 0..len,
            Paging::Page { page, limit } => {
                span((page - 1).saturating_mul(limit), page.saturating_mul(limit))
            }
            Paging::Slice { start, end } => span(start, end.unwrap_or(len)),
            Paging::Envelope { page, per } => {
                let (page, _) = Self::envelope_page(page, per, len);
                span((page - 1).saturating_mul(per), page.saturating_mul(per))
            }
        }
    }

    /// Returns (page of items, total matching). `lookup` gives the positions matching an equality
    /// filter when that field is indexed; `None` means scan.
    /// `texts` is the collection's precomputed search text, when built.
    fn run<'a, 'i>(
        &self,
        items: &'a [Value],
        lookup: impl Fn(&Filter) -> Option<Cow<'i, [usize]>>,
        texts: Option<&Texts>,
    ) -> (Vec<&'a Value>, usize) {
        // candidates: the smallest indexed equality filter's matches; that filter then needs no re-check
        let mut best: Option<(usize, Cow<[usize]>)> = None;
        for (k, f) in self.filters.iter().enumerate() {
            if f.indexable()
                && let Some(found) = lookup(f)
                && best.as_ref().is_none_or(|(_, b)| found.len() < b.len())
            {
                best = Some((k, found));
            }
        }
        let used = best.as_ref().map(|(k, _)| *k);
        let rest: Vec<&Filter> = self
            .filters
            .iter()
            .enumerate()
            .filter(|(k, _)| Some(*k) != used)
            .map(|(_, f)| f)
            .collect();

        // q= hits from the precomputed text; exact except for an empty or \0-containing needle, which scan
        let hits = match (texts, self.search.as_deref()) {
            (Some(t), Some(s)) if !s.is_empty() && !s.contains('\0') => Some(t.find(s)),
            _ => None,
        };

        // fast path: at most one candidate list, no per-item checks and no sort, so the page is a slice
        let single = match (&best, &hits) {
            (None, None) if self.search.is_none() => Some(None),
            (Some((_, pos)), None) if self.search.is_none() => Some(Some(&pos[..])),
            (None, Some(h)) => Some(Some(&h[..])),
            _ => None,
        };
        if rest.is_empty()
            && self.any.is_empty()
            && self.sort.is_empty()
            && let Some(cands) = single
        {
            return match cands {
                None => (
                    items[self.window(items.len())].iter().collect(),
                    items.len(),
                ),
                Some(pos) => (
                    pos[self.window(pos.len())]
                        .iter()
                        .map(|&i| &items[i])
                        .collect(),
                    pos.len(),
                ),
            };
        }

        let mut buf = String::new();
        let mut keep = |i: usize| {
            let it = &items[i];
            let found = |s: &str, buf: &mut String| match &hits {
                Some(h) => h.binary_search(&i).is_ok(),
                None => it
                    .as_object()
                    .is_some_and(|o| o.values().any(|f| contains_ci(text_in(f, buf), s))),
            };
            self.search.as_deref().is_none_or(|s| found(s, &mut buf))
                && rest.iter().all(|f| f.matches(it, &mut buf))
                && (self.any.iter()).all(|alts| alts.iter().any(|w| w.matches(it, &mut buf)))
        };
        let mut out: Vec<&Value> = match (&best, &hits) {
            (Some((_, pos)), _) => pos
                .iter()
                .copied()
                .filter(|&i| keep(i))
                .map(|i| &items[i])
                .collect(),
            (None, Some(h)) => h
                .iter()
                .copied()
                .filter(|&i| keep(i))
                .map(|i| &items[i])
                .collect(),
            (None, None) => (0..items.len())
                .filter(|&i| keep(i))
                .map(|i| &items[i])
                .collect(),
        };
        if !self.sort.is_empty() {
            // stable, field by field; items missing a sort field go last in either direction
            out.sort_by(|a, b| {
                for &(name, desc) in &self.sort {
                    let o = match (path_get(a, name), path_get(b, name)) {
                        (None, None) => Ordering::Equal,
                        (None, Some(_)) => Ordering::Greater,
                        (Some(_), None) => Ordering::Less,
                        (Some(x), Some(y)) if desc => cmp(y, x),
                        (Some(x), Some(y)) => cmp(x, y),
                    };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                Ordering::Equal
            });
        }
        let total = out.len();
        let w = self.window(total);
        out.truncate(w.end);
        out.drain(..w.start);
        (out, total)
    }
}

fn file_stamp(file: &FsPath) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

fn atomic_save(
    file: &FsPath,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // Replace the target of a symlink, leaving the link itself intact.
    let target = file.canonicalize()?;
    let permissions = target.metadata()?.permissions();
    if permissions.readonly() {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let mut temp = tempfile::NamedTempFile::new_in(target.parent().unwrap())?;
    write(temp.as_file_mut())?;
    temp.as_file().set_permissions(permissions)?;
    temp.as_file().sync_all()?;
    temp.persist(target)?;
    Ok(())
}

fn flush(s: &App) -> std::io::Result<()> {
    // the stamp lock is held from serializing to recording the new stamp, so a reload can't slip in between
    let mut stamp = s.stamp.lock().unwrap();
    let (text, file) = {
        let db = s.db.read().unwrap();
        // A write after this snapshot will mark the next batch pending.
        if !s.pending.swap(false, SeqCst) {
            return Ok(());
        }
        (
            serde_json::to_string_pretty(&db.data).unwrap(),
            db.file.clone(),
        )
    };
    if let Err(e) = atomic_save(&file, |out| std::io::Write::write_all(out, text.as_bytes())) {
        s.pending.store(true, SeqCst);
        return Err(std::io::Error::new(
            e.kind(),
            format!("cannot save {}: {e}", file.display()),
        ));
    }
    *stamp = file_stamp(&file);
    Ok(())
}

/// Reloads the data if the file changed since we last wrote or read it. Bad JSON keeps the current data.
fn reload_if_changed(s: &App) {
    let mut stamp = s.stamp.lock().unwrap();
    let file = s.db.read().unwrap().file.clone();
    let now = file_stamp(&file);
    if now.is_none() || now == *stamp {
        return;
    }
    *stamp = now; // whatever the outcome, don't retry this version of the file
    let parsed = std::fs::read_to_string(&file)
        .map_err(|e| e.to_string())
        .and_then(|t| match serde_json::from_str(&t) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err("the top level must be a JSON object".into()),
            Err(e) => Err(e.to_string()),
        });
    match parsed {
        Ok(data) => {
            let mut db = s.db.write().unwrap();
            *db = Db::new(data, file.clone());
            s.pending.store(false, SeqCst);
            s.version.fetch_add(1, SeqCst); // invalidate cached reads; no save, the file is already current
            println!("reloaded {}", file.display());
        }
        Err(e) => eprintln!(
            "{} changed but could not be loaded, keeping the current data: {e}",
            file.display()
        ),
    }
}

fn coll<'a>(data: &'a mut Map<String, Value>, name: &str) -> Res<&'a mut Vec<Value>> {
    data.get_mut(name)
        .and_then(Value::as_array_mut)
        .ok_or(StatusCode::NOT_FOUND)
}

fn pos(db: &Db, c: &str, id: &str) -> Res<usize> {
    db.index
        .get(c)
        .and_then(|m| m.get(id))
        .copied()
        .ok_or(StatusCode::NOT_FOUND)
}

fn json_response(body: Bytes, total: Option<usize>) -> Response {
    let mut r = ([(CONTENT_TYPE, "application/json")], body).into_response();
    if let Some(t) = total {
        r.headers_mut().insert("x-total-count", t.into());
    }
    r
}

/// Serves a GET from the cache when nothing was written since it was built; otherwise builds and caches it.
fn cached(
    s: &App,
    uri: &Uri,
    build: impl FnOnce(&Db) -> Res<(Vec<u8>, Option<usize>)>,
) -> Res<Response> {
    let key = uri.path_and_query().map_or("/", |p| p.as_str());
    // A response built at version >= `arrived` includes every write that finished before this request
    // arrived, so it is a correct answer even if newer writes landed since.
    let arrived = s.version.load(SeqCst);
    let fresh = |slot: &Slot| match &*slot.data.read().unwrap() {
        Some((v, body, total)) if *v >= arrived => Some(json_response(body.clone(), *total)),
        _ => None,
    };
    let slot = {
        let mut cache = s.cache.lock().unwrap();
        match cache.map.get(key) {
            Some(slot) => slot.clone(),
            None => {
                if cache.map.len() >= CACHE_MAX_ENTRIES {
                    *cache = Cache::default();
                }
                let slot = Arc::new(Slot::default());
                cache.map.insert(key.to_string(), slot.clone());
                slot
            }
        }
    };
    if let Some(hit) = fresh(&slot) {
        return Ok(hit);
    }
    // Misses rebuild in parallel rather than queueing on one builder: under steady writes nearly every
    // read needs a new scan, and 12 cores scanning beat 1 (measured: single-flight cut mixed reads ~25%).
    let (body, total, now) = {
        let db = s.db.read().unwrap();
        let now = s.version.load(SeqCst); // stable while the read lock is held
        let (bytes, total) = build(&db)?;
        (Bytes::from(bytes), total, now)
    };
    let mut data = slot.data.write().unwrap();
    // parallel rebuilds can finish out of order: never replace a newer response with an older one
    if data.as_ref().is_none_or(|(v, ..)| *v <= now) {
        let old = data.replace((now, body.clone(), total));
        drop(data);
        let mut cache = s.cache.lock().unwrap();
        cache.bytes = (cache.bytes + body.len()).saturating_sub(old.map_or(0, |o| o.1.len()));
        if cache.bytes > CACHE_MAX_BYTES {
            *cache = Cache::default();
        }
    }
    Ok(json_response(body, total))
}

/// Tries each static folder in order; `None` if no folder has the file.
async fn serve_static(dirs: &[PathBuf], uri: &Uri, headers: &HeaderMap) -> Option<Response> {
    for dir in dirs {
        let mut req = Request::new(Body::empty());
        *req.uri_mut() = uri.clone();
        *req.headers_mut() = headers.clone();
        if let Ok(res) = ServeDir::new(dir).try_call(req).await
            && res.status() != StatusCode::NOT_FOUND
        {
            return Some(res.map(Body::new));
        }
    }
    None
}

/// The API owns every name in the db; any other path may be a static file.
async fn static_or_404(s: &App, uri: &Uri, headers: &HeaderMap) -> Response {
    serve_static(&s.static_dirs, uri, headers)
        .await
        .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
}

/// An API 404 for a name that isn't in the db falls through to the static files.
/// Checked only after a 404, so API hits pay nothing for it.
async fn or_static(
    s: &App,
    name: &str,
    uri: &Uri,
    headers: &HeaderMap,
    res: Res<Response>,
) -> Res<Response> {
    match res {
        Err(StatusCode::NOT_FOUND)
            if !s.static_dirs.is_empty() && !s.db.read().unwrap().data.contains_key(name) =>
        {
            Ok(static_or_404(s, uri, headers).await)
        }
        r => r,
    }
}

/// Query pairs, parsed only when a response is built rather than on every cached hit.
fn pairs(uri: &Uri) -> Vec<(String, String)> {
    Query::try_from_uri(uri).map(|q| q.0).unwrap_or_default()
}

async fn fallback(
    State(s): State<Shared>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    if method == Method::GET || method == Method::HEAD {
        static_or_404(&s, &uri, &headers).await
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn root(State(s): State<Shared>, uri: Uri, headers: HeaderMap) -> Res<Response> {
    // a static index.html (e.g. public/index.html) takes the home page, as in json-server
    if let Some(page) = serve_static(&s.static_dirs, &uri, &headers).await {
        return Ok(page);
    }
    // browsers get a page of links, as in json-server; curl and fetch still get the data
    let browser = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|a| a.to_str().ok())
        .is_some_and(|a| a.contains("text/html"));
    if browser {
        let page = home_page(&s.db.read().unwrap().data);
        return Ok(axum::response::Html(page).into_response());
    }
    cached(&s, &uri, |db| {
        Ok((serde_json::to_vec(&db.data).unwrap(), None))
    })
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn home_page(data: &Map<String, Value>) -> String {
    let rows: String = data
        .iter()
        .map(|(name, v)| {
            let what = match v {
                Value::Array(a) => format!("{} items", a.len()),
                Value::Object(_) => "object".to_string(),
                _ => "value".to_string(),
            };
            // percent-encode the link the same way a browser would need it
            let href: String = name
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect();
            format!(
                "<li><a href=\"/{href}\">/{}</a> <span>{what}</span></li>",
                html_escape(name)
            )
        })
        .collect();
    format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
<title>json-server-rs</title><style>body{{font:16px/1.5 system-ui,sans-serif;max-width:40rem;margin:3rem auto;padding:0 1rem;color:#222}}\
a{{color:#0550ae}}span{{color:#666;margin-left:.5rem}}li{{margin:.25rem 0}}@media(prefers-color-scheme:dark){{body{{background:#111;color:#ddd}}a{{color:#6cb6ff}}span{{color:#999}}}}</style>\
<h1>json-server-rs</h1><p>Resources:</p><ul>{rows}</ul><p>The whole database as JSON: <a href=\"/db\">/db</a></p></html>"
    )
}

/// Builds the collection's search text the first time it is searched.
fn ensure_texts(db: &Db, c: &str, items: &[Value]) {
    if db.texts.read().unwrap().contains_key(c) {
        return;
    }
    let mut texts = db.texts.write().unwrap();
    if !texts.contains_key(c) {
        texts.insert(c.to_string(), Texts::build(items));
    }
}

/// Builds an equality index for `c.name` if missing (one scan, then reused until the cap).
fn ensure_eq_index(db: &Db, c: &str, name: &str, items: &[Value]) {
    let has = |eq: &EqIndexes| eq.get(c).is_some_and(|m| m.contains_key(name));
    if has(&db.eq.read().unwrap()) {
        return;
    }
    let mut eq = db.eq.write().unwrap();
    if !has(&eq) && eq.values().map(HashMap::len).sum::<usize>() < MAX_EQ_INDEXES {
        let built = build_eq(items, name);
        eq.entry(c.to_string())
            .or_default()
            .insert(name.to_string(), built);
    }
}

/// `_embed=comments` attaches children, `_embed=post` or `_expand=post` attaches the parent.
/// Values may repeat or be comma-separated. Returns (name, parent only).
fn relations(pairs: &[(String, String)]) -> Vec<(&str, bool)> {
    pairs
        .iter()
        .filter(|(k, _)| k == "_embed" || k == "_expand")
        .flat_map(|(k, v)| {
            v.split(',')
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(move |r| (r, k == "_expand"))
        })
        .collect()
}

/// The related data for one item of collection `c`, or `None` when there is nothing to attach.
fn related(db: &Db, c: &str, item: &Value, rel: &str, parent_only: bool) -> Option<Value> {
    let array = |name: &str| db.data.get(name).and_then(Value::as_array);
    // children: posts?_embed=comments -> comments whose postId is this post's id
    if !parent_only && let Some(children) = array(rel) {
        let fk = format!("{}Id", singular(c));
        let id = idstr(item)?;
        let f = Filter::new(&fk, Op::Eq, &id);
        ensure_eq_index(db, rel, &fk, children);
        let eq = db.eq.read().unwrap();
        let found: Vec<Value> = match eq.get(rel).and_then(|m| m.get(&fk)) {
            Some(idx) => eq_lookup(idx, &f)
                .iter()
                .map(|&i| children[i].clone())
                .collect(),
            None => children
                .iter()
                .filter(|it| f.matches(it, &mut String::new()))
                .cloned()
                .collect(),
        };
        return Some(Value::Array(found));
    }
    // parent: comments?_embed=post -> the post whose id is this comment's postId
    let parents_name = plural(rel);
    array(&parents_name)?;
    let fk = field(item, &format!("{rel}Id"))?;
    let i = pos(db, &parents_name, &text(fk)).ok()?;
    Some(db.data[parents_name.as_str()][i].clone())
}

fn with_relations(db: &Db, c: &str, item: &Value, rels: &[(&str, bool)]) -> Value {
    let mut out = item.clone();
    for &(rel, parent_only) in rels {
        if let (Some(v), Some(o)) = (related(db, c, item, rel, parent_only), out.as_object_mut()) {
            o.insert(rel.to_string(), v);
        }
    }
    out
}

/// The JSON for a list request. `parent` adds a `postId=1` style filter, for nested routes.
fn list_json(
    db: &Db,
    c: &str,
    pairs: &[(String, String)],
    parent: Option<(&str, &str)>,
) -> Res<(Vec<u8>, Option<usize>)> {
    let items = match db.data.get(c) {
        // singleton (object) resources are returned as-is
        Some(obj @ Value::Object(_)) if parent.is_none() => {
            return Ok((serde_json::to_vec(obj).unwrap(), None));
        }
        Some(Value::Array(items)) => items,
        _ => return Err(StatusCode::NOT_FOUND),
    };
    let q: HashMap<String, String> = pairs
        .iter()
        .filter(|(k, _)| k != "_embed" && k != "_expand")
        .cloned()
        .collect();
    let mut p = Parsed::new(&q);
    if p.bad {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some((fk, id)) = parent {
        p.filters.push(Filter::new(fk, Op::Eq, id));
    }
    for f in p.filters.iter().filter(|f| f.indexable()) {
        ensure_eq_index(db, c, &f.field, items);
    }
    if p.search.is_some() {
        ensure_texts(db, c, items);
    }
    let (page, total) = {
        let (eq, texts) = (db.eq.read().unwrap(), db.texts.read().unwrap());
        let fields = eq.get(c);
        p.run(
            items,
            |f| fields?.get(&f.field).map(|idx| eq_lookup(idx, f)),
            texts.get(c),
        )
    }; // index locks released here: attaching relations may need to build an index
    let rels = relations(pairs);
    let data = if rels.is_empty() {
        serde_json::to_vec(&page)
    } else {
        let full: Vec<Value> = page
            .iter()
            .map(|it| with_relations(db, c, it, &rels))
            .collect();
        serde_json::to_vec(&full)
    }
    .unwrap();
    let Paging::Envelope { page, per } = p.paging else {
        return Ok((data, Some(total)));
    };
    let (page, pages) = Parsed::envelope_page(page, per, total);
    let meta = json!({
        "first": 1,
        "prev": (page > 1).then(|| page - 1),
        "next": (page < pages).then(|| page + 1),
        "last": pages,
        "pages": pages,
        "items": total,
    });
    let mut out = serde_json::to_vec(&meta).unwrap();
    out.pop(); // reopen the object to append the already-serialized page
    out.extend_from_slice(b",\"data\":");
    out.extend_from_slice(&data);
    out.push(b'}');
    Ok((out, Some(total)))
}

async fn list(
    State(s): State<Shared>,
    uri: Uri,
    headers: HeaderMap,
    Path(c): Path<String>,
) -> Res<Response> {
    let res = cached(&s, &uri, |db| {
        if c == "db" && !db.data.contains_key("db") {
            return Ok((serde_json::to_vec(&db.data).unwrap(), None)); // json-server 0.17's GET /db
        }
        list_json(db, &c, &pairs(&uri), None)
    });
    or_static(&s, &c, &uri, &headers, res).await
}

async fn one(
    State(s): State<Shared>,
    uri: Uri,
    headers: HeaderMap,
    Path((c, id)): Path<(String, String)>,
) -> Res<Response> {
    let res = cached(&s, &uri, |db| {
        let i = pos(db, &c, &id)?; // before indexing data: an unknown collection must 404, not panic
        let item = &db.data[c.as_str()][i];
        let pairs = pairs(&uri);
        let rels = relations(&pairs);
        let body = if rels.is_empty() {
            serde_json::to_vec(item)
        } else {
            serde_json::to_vec(&with_relations(db, &c, item, &rels))
        };
        Ok((body.unwrap(), None))
    });
    or_static(&s, &c, &uri, &headers, res).await
}

/// `GET /posts/1/comments`: the comments whose postId is 1 (404 if post 1 doesn't exist).
async fn nested_list(
    State(s): State<Shared>,
    uri: Uri,
    headers: HeaderMap,
    Path((c, id, child)): Path<(String, String, String)>,
) -> Res<Response> {
    let res = cached(&s, &uri, |db| {
        pos(db, &c, &id)?;
        let fk = format!("{}Id", singular(&c));
        list_json(db, &child, &pairs(&uri), Some((&fk, &id)))
    });
    or_static(&s, &c, &uri, &headers, res).await
}

/// `POST /posts/1/comments`: creates a comment with postId set to post 1's id.
async fn nested_create(
    State(s): State<Shared>,
    Path((c, id, child)): Path<(String, String, String)>,
    Json(mut body): Json<Value>,
) -> Res<(StatusCode, Json<Value>)> {
    let parent_id = {
        let db = s.db.read().unwrap();
        let i = pos(&db, &c, &id)?;
        db.data[c.as_str()][i]["id"].clone()
    };
    let obj = body.as_object_mut().ok_or(StatusCode::BAD_REQUEST)?;
    obj.insert(format!("{}Id", singular(&c)), parent_id);
    create_item(&s, &child, body)
}

/// PUT replaces, PATCH merges a singleton object resource.
fn update_single(s: Shared, c: String, body: Value, replace: bool) -> Res<Json<Value>> {
    let mut db = s.db.write().unwrap();
    let new = body.as_object().ok_or(StatusCode::BAD_REQUEST)?;
    let Some(Value::Object(cur)) = db.data.get_mut(&c) else {
        return Err(StatusCode::NOT_FOUND);
    };
    if replace {
        cur.clear();
    }
    cur.extend(new.clone());
    let out = Value::Object(cur.clone());
    s.saved();
    Ok(Json(out))
}

async fn put_single(
    State(s): State<Shared>,
    Path(c): Path<String>,
    Json(b): Json<Value>,
) -> Res<Json<Value>> {
    update_single(s, c, b, true)
}

async fn patch_single(
    State(s): State<Shared>,
    Path(c): Path<String>,
    Json(b): Json<Value>,
) -> Res<Json<Value>> {
    update_single(s, c, b, false)
}

fn create_item(s: &App, c: &str, mut body: Value) -> Res<(StatusCode, Json<Value>)> {
    let mut guard = s.db.write().unwrap();
    let db = &mut *guard; // split borrow: data and the indexes are touched together
    let items = coll(&mut db.data, c)?;
    let obj = body.as_object_mut().ok_or(StatusCode::BAD_REQUEST)?;
    let next = db.next.entry(c.to_string()).or_insert(1);
    if !obj.contains_key("id") {
        obj.insert("id".into(), json!(*next));
        *next += 1;
    } else if let Some(n) = obj["id"].as_u64() {
        *next = (*next).max(n + 1);
    }
    let id = idstr(&body).unwrap();
    let index = db.index.entry(c.to_string()).or_default();
    if index.contains_key(&id) {
        return Err(StatusCode::CONFLICT);
    }
    index.insert(id, items.len());
    eq_add(db.eq.get_mut().unwrap(), c, items.len(), &body);
    if let Some(t) = db.texts.get_mut().unwrap().get_mut(c) {
        t.push(&body);
    }
    items.push(body.clone());
    s.saved();
    Ok((StatusCode::CREATED, Json(body)))
}

async fn create(
    State(s): State<Shared>,
    Path(c): Path<String>,
    Json(body): Json<Value>,
) -> Res<(StatusCode, Json<Value>)> {
    create_item(&s, &c, body)
}

/// PUT replaces, PATCH merges; both keep the original id.
fn update(s: Shared, c: String, id: String, body: Value, replace: bool) -> Res<Json<Value>> {
    let mut guard = s.db.write().unwrap();
    let db = &mut *guard;
    let i = pos(db, &c, &id)?;
    let new = body.as_object().ok_or(StatusCode::BAD_REQUEST)?;
    let item = &mut coll(&mut db.data, &c)?[i];
    let eq = db.eq.get_mut().unwrap();
    eq_remove(eq, &c, i, item);
    let old_id = item["id"].clone();
    if replace {
        *item = Value::Object(new.clone());
    } else {
        item.as_object_mut().unwrap().extend(new.clone());
    }
    item["id"] = old_id;
    eq_add(eq, &c, i, item);
    if let Some(t) = db.texts.get_mut().unwrap().get_mut(&c) {
        t.replace(i, Some(item));
    }
    let out = item.clone();
    s.saved();
    Ok(Json(out))
}

async fn put(
    State(s): State<Shared>,
    Path((c, id)): Path<(String, String)>,
    Json(b): Json<Value>,
) -> Res<Json<Value>> {
    update(s, c, id, b, true)
}

async fn patch(
    State(s): State<Shared>,
    Path((c, id)): Path<(String, String)>,
    Json(b): Json<Value>,
) -> Res<Json<Value>> {
    update(s, c, id, b, false)
}

/// `DELETE /posts/1`: other collections' `postId: 1` become `null`, as in json-server 1.0;
/// `?_dependent=comments` (repeatable, or comma-separated) deletes those comments instead.
async fn remove(
    State(s): State<Shared>,
    uri: Uri,
    Path((c, id)): Path<(String, String)>,
) -> Res<Json<Value>> {
    let pairs = pairs(&uri);
    let dependents: Vec<&str> = (pairs.iter())
        .filter(|(k, _)| k == "_dependent")
        .flat_map(|(_, v)| v.split(',').map(str::trim))
        .collect();
    let mut guard = s.db.write().unwrap();
    let db = &mut *guard;
    let i = pos(db, &c, &id)?;
    let item = coll(&mut db.data, &c)?.remove(i);
    let index = db.index.get_mut(&c).unwrap();
    index.remove(&id);
    // items after the removed one shift left, in the id index and every equality index
    index.values_mut().filter(|p| **p > i).for_each(|p| *p -= 1);
    let eq = db.eq.get_mut().unwrap();
    eq_remove(eq, &c, i, &item);
    for list in eq
        .get_mut(&c)
        .into_iter()
        .flat_map(|m| m.values_mut())
        .flat_map(|idx| idx.values_mut())
    {
        list.iter_mut().filter(|p| **p > i).for_each(|p| *p -= 1);
    }
    if let Some(t) = db.texts.get_mut().unwrap().get_mut(&c) {
        t.replace(i, None);
    }
    // unlink or delete what pointed at the removed item; touched collections are reindexed
    let fk = format!("{}Id", singular(&c));
    let link = Filter::new(&fk, Op::Eq, &text(&item["id"]));
    let mut touched = Vec::new();
    for (name, v) in db.data.iter_mut() {
        let Some(items) = v.as_array_mut().filter(|_| *name != c) else {
            continue;
        };
        let mut buf = String::new();
        let before = items.len();
        let mut unlinked = false;
        if dependents.contains(&name.as_str()) {
            items.retain(|it| !link.matches(it, &mut buf));
        } else {
            for it in items.iter_mut().filter(|it| link.matches(it, &mut buf)) {
                it[&fk] = Value::Null;
                unlinked = true;
            }
        }
        if unlinked || items.len() != before {
            touched.push(name.clone());
        }
    }
    for name in touched {
        db.reindex(&name);
    }
    s.saved();
    Ok(Json(item))
}

fn load(data: Map<String, Value>, file: PathBuf, static_dirs: Vec<PathBuf>) -> Shared {
    let stamp = file_stamp(&file);
    Arc::new(App {
        db: RwLock::new(Db::new(data, file)),
        version: AtomicU64::new(0),
        cache: Mutex::default(),
        pending: AtomicBool::new(false),
        dirty: tokio::sync::Notify::new(),
        static_dirs,
        stamp: Mutex::new(stamp),
    })
}

fn app(state: Shared, read_only: bool, delay: Duration) -> Router {
    let mut router = Router::new()
        .route("/", get(root))
        .route(
            "/{c}",
            get(list).post(create).put(put_single).patch(patch_single),
        )
        .route("/{c}/{id}", get(one).put(put).patch(patch).delete(remove))
        .route("/{c}/{id}/{child}", get(nested_list).post(nested_create))
        .fallback(fallback);
    if read_only {
        router = router.layer(from_fn(async |req: Request, next: Next| {
            if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
                next.run(req).await
            } else {
                StatusCode::FORBIDDEN.into_response()
            }
        }));
    }
    if !delay.is_zero() {
        router = router.layer(from_fn(move |req: Request, next: Next| async move {
            tokio::time::sleep(delay).await;
            next.run(req).await
        }));
    }
    // outermost, so browsers can also read the 403s
    router
        .layer(tower_http::cors::CorsLayer::permissive())
        .with_state(state)
}

/// Matches a `--routes` pattern like `/blog/:id` or `/api/*` against a path. Returns the named
/// captures and the `*` captures (`$1`, `$2`, ...). A trailing `*` takes the rest of the path.
fn match_route<'p>(pat: &'p str, path: &str) -> Option<(HashMap<&'p str, String>, Vec<String>)> {
    let ps: Vec<&str> = pat.trim_start_matches('/').split('/').collect();
    let xs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let (mut named, mut stars) = (HashMap::new(), Vec::new());
    for (i, seg) in ps.iter().enumerate() {
        if *seg == "*" && i == ps.len() - 1 {
            stars.push(xs.get(i..).unwrap_or_default().join("/"));
            return Some((named, stars));
        }
        let x = *xs.get(i)?;
        match (*seg, seg.strip_prefix(':')) {
            ("*", _) => stars.push(x.to_string()),
            (_, Some(name)) if !x.is_empty() => drop(named.insert(name, x.to_string())),
            (lit, None) if lit == x => {}
            _ => return None,
        }
    }
    (ps.len() == xs.len()).then_some((named, stars))
}

/// The rewritten path and query for the first matching rule, keeping the request's own query.
// shortcut: patterns can't match on the query string (0.17's "/articles\\?id=:id"); add if asked
fn rewrite(rules: &[(String, String)], path: &str, query: Option<&str>) -> Option<String> {
    let (pat, target) = rules.iter().find(|(p, _)| match_route(p, path).is_some())?;
    let (named, stars) = match_route(pat, path)?;
    let mut out = String::new();
    let mut rest = target.as_str();
    while let Some(at) = rest.find([':', '$']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let len = tail
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(tail.len());
        let (token, after) = tail.split_at(len);
        let value = if rest.as_bytes()[at] == b':' {
            named.get(token).cloned()
        } else {
            token
                .parse::<usize>()
                .ok()
                .and_then(|n| stars.get(n.checked_sub(1)?).cloned())
        };
        match value {
            Some(v) => out.push_str(&v),
            None => out.push_str(&rest[at..at + 1 + len]), // not a capture: keep it as written
        }
        rest = after;
    }
    out.push_str(rest);
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        out.push(if out.contains('?') { '&' } else { '?' });
        out.push_str(q);
    }
    Some(out)
}

/// Applies the `--routes` rewrites before routing (axum routes before any `Router::layer` runs).
fn with_routes(
    router: Router,
    rules: Vec<(String, String)>,
) -> tower::util::MapRequest<Router, impl FnMut(Request) -> Request + Clone> {
    let rules = Arc::new(rules);
    tower::util::MapRequest::new(router, move |mut req: Request| {
        let uri = req.uri();
        if let Some(to) = rewrite(&rules, uri.path(), uri.query())
            && let Ok(to) = to.parse::<Uri>()
        {
            *req.uri_mut() = to;
        }
        req
    })
}

fn load_routes(file: &FsPath) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(file)
        .unwrap_or_else(|e| fail(format!("cannot read {}: {e}", file.display())));
    let Ok(Value::Object(m)) = serde_json::from_str(&text) else {
        fail(format!(
            "{} must be a JSON object of \"pattern\": \"target\" strings",
            file.display()
        ))
    };
    m.into_iter()
        .map(|(k, v)| match v {
            Value::String(t) => (k, t),
            _ => fail(format!(
                "route {k} in {} must map to a string",
                file.display()
            )),
        })
        .collect()
}

fn fail(msg: String) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let text = std::fs::read_to_string(&args.file)
        .unwrap_or_else(|e| fail(format!("cannot read {}: {e}", args.file.display())));
    let data = match serde_json::from_str(&text) {
        Ok(Value::Object(m)) => m,
        Ok(_) => fail(format!(
            "{} must contain a JSON object",
            args.file.display()
        )),
        Err(e) => fail(format!("{} is not valid JSON: {e}", args.file.display())),
    };
    let names: Vec<String> = data.keys().cloned().collect();
    let mut static_dirs: Vec<PathBuf> = Vec::new();
    if FsPath::new("public").is_dir() {
        static_dirs.push("public".into());
    }
    for dir in args.static_dirs {
        if !dir.is_dir() {
            fail(format!("static folder {} does not exist", dir.display()));
        }
        static_dirs.push(dir);
    }
    let rules = args.routes.as_deref().map(load_routes).unwrap_or_default();
    let state = load(data, args.file.clone(), static_dirs.clone());

    let writer = state.clone();
    tokio::spawn(async move {
        loop {
            writer.dirty.notified().await;
            // batching window: a burst of writes becomes one file write; shutdown flushes anything pending
            tokio::time::sleep(Duration::from_millis(250)).await;
            let w = writer.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || flush(&w))
                .await
                .unwrap()
            {
                eprintln!("{e}");
            }
        }
    });
    if !args.no_watch {
        // polling, not OS file events: cheap at this rate, and it works on Docker bind mounts and network drives
        let watcher = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let w = watcher.clone();
                let _ = tokio::task::spawn_blocking(move || reload_if_changed(&w)).await;
            }
        });
    }

    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .unwrap_or_else(|e| fail(format!("cannot listen for SIGTERM: {e}")));
    let listener = tokio::net::TcpListener::bind((args.host.as_str(), args.port))
        .await
        .unwrap_or_else(|e| fail(format!("cannot listen on {}:{}: {e}", args.host, args.port)));
    let base = format!("http://{}:{}", args.host, args.port);
    println!("json-server-rs serving {} at {base}", args.file.display());
    for name in &names {
        println!("  {base}/{name}");
    }
    for dir in &static_dirs {
        println!("  static files from {}", dir.display());
    }
    if !args.no_watch {
        println!("  watching {} for changes", args.file.display());
    }
    for (from, to) in &rules {
        println!("  route {from} -> {to}");
    }
    if args.read_only {
        println!("  read-only: changes are rejected");
    }
    if args.delay > 0 {
        println!("  waiting {} ms before each response", args.delay);
    }
    let shutdown = async move {
        #[cfg(unix)]
        tokio::select! {
            _ = term.recv() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c()
            .await
            .expect("cannot listen for Ctrl+C");
    };
    let router = app(
        state.clone(),
        args.read_only,
        Duration::from_millis(args.delay),
    );
    // the rewrite wrapper costs ~30% on trivial requests (measured), so only add it when asked for
    if rules.is_empty() {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await
            .unwrap();
    } else {
        let service = with_routes(router, rules);
        let service = axum::ServiceExt::<Request>::into_make_service(service);
        axum::serve(listener, service)
            .with_graceful_shutdown(shutdown)
            .await
            .unwrap();
    }
    flush(&state).unwrap_or_else(|e| fail(e.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    fn params(p: &[(&str, &str)]) -> HashMap<String, String> {
        p.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn query<'a>(items: &'a [Value], q: &HashMap<String, String>) -> (Vec<&'a Value>, usize) {
        Parsed::new(q).run(items, |_| None, None)
    }

    #[test]
    fn accepts_json_server_0_17_commands() {
        let parse = |line: &str| Args::try_parse_from(line.split(' '));
        let args =
            parse("json-server --watch db.json --routes routes.json --delay 500 --ro").unwrap();
        assert_eq!(args.file, PathBuf::from("db.json"));
        assert_eq!(args.routes, Some(PathBuf::from("routes.json")));
        assert_eq!(args.delay, 500);
        assert!(args.read_only && !args.no_watch);
        assert!(parse("json-server -w db.json -p 4000 -d 10").is_ok());
        assert!(parse("json-server --watch --no-watch db.json").is_err());
    }

    fn test_app(data: Value) -> Router {
        app(
            load(
                data.as_object().unwrap().clone(),
                "unused.json".into(),
                Vec::new(),
            ),
            false,
            Duration::ZERO,
        )
    }

    #[test]
    fn filter_sort_paginate() {
        let items: Vec<Value> = (1..=5)
            .map(|i| json!({"id": i, "tag": if i % 2 == 0 { "a" } else { "b" }}))
            .collect();
        let q = params;
        let ids = |v: Vec<&Value>| {
            v.iter()
                .map(|i| i["id"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(query(&items, &q(&[("tag", "b")])).1, 3);
        assert_eq!(query(&items, &q(&[("id", "2")])).1, 1);
        assert_eq!(query(&items, &q(&[("id_gte", "2"), ("id_lte", "4")])).1, 3);
        assert_eq!(query(&items, &q(&[("tag_ne", "a")])).1, 3);
        assert_eq!(query(&items, &q(&[("tag_like", "A")])).1, 2);
        assert_eq!(query(&items, &q(&[("q", "b")])).1, 3);
        let (page, total) = query(
            &items,
            &q(&[
                ("_sort", "id"),
                ("_order", "desc"),
                ("_page", "2"),
                ("_limit", "2"),
            ]),
        );
        assert_eq!((total, ids(page)), (5, vec![3, 2]));
        // unfiltered fast path, including a page past the end and a page number that would overflow
        let (page, total) = query(&items, &q(&[("_page", "2"), ("_limit", "2")]));
        assert_eq!((total, ids(page)), (5, vec![3, 4]));
        assert_eq!(query(&items, &q(&[("_page", "9")])).0.len(), 0);
        assert_eq!(
            query(&items, &q(&[("_page", &usize::MAX.to_string())]))
                .0
                .len(),
            0
        );
        assert_eq!(query(&items, &q(&[])).0.len(), 5);
    }

    #[test]
    fn operators_in_both_syntaxes() {
        let items = vec![
            json!({"id": 1, "views": 10, "title": "Hello world", "tag": "a"}),
            json!({"id": 2, "views": 20, "title": "hello there", "tag": "b"}),
            json!({"id": 3, "views": 30, "title": "World", "tag": "c"}),
            json!({"id": 4, "title": 5}),
        ];
        let ids = |q: &[(&str, &str)]| {
            let q = params(q);
            query(&items, &q)
                .0
                .iter()
                .map(|i| i["id"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&[("views:gt", "10")]), [2, 3]);
        assert_eq!(ids(&[("views_gt", "10")]), [2, 3]);
        assert_eq!(ids(&[("views:lt", "30")]), [1, 2]);
        assert_eq!(ids(&[("views_lte", "20")]), [1, 2]);
        assert_eq!(ids(&[("views:gte", "20"), ("views:lte", "20")]), [2]);
        assert_eq!(ids(&[("tag:in", "a, c")]), [1, 3]);
        assert_eq!(ids(&[("tag_in", "b")]), [2]);
        assert_eq!(ids(&[("tag:ne", "a")]), [2, 3]); // a missing field never matches, as in 1.0
        assert_eq!(ids(&[("title:contains", "WORLD")]), [1, 3]);
        assert_eq!(ids(&[("title:startsWith", "hello")]), [1, 2]);
        assert_eq!(ids(&[("title:endsWith", "THERE")]), [2]);
        assert_eq!(ids(&[("title:contains", "5")]), Vec::<u64>::new()); // contains is strings only
        assert_eq!(ids(&[("title_like", "5")]), [4]); // like matches any value's text
        assert_eq!(ids(&[("tag:eq", "b")]), [2]);
        assert_eq!(ids(&[("tag:", "b")]), [2]);
        assert_eq!(ids(&[("tag:bogus", "b")]).len(), 4); // unknown operator: ignored
        assert_eq!(ids(&[("user_id", "1")]).len(), 0); // `_id` isn't an operator: a field named user_id
    }

    #[test]
    fn multi_field_sort_and_missing_values() {
        let items = vec![
            json!({"id": 1, "g": "x", "n": 2}),
            json!({"id": 2, "g": "y", "n": 1}),
            json!({"id": 3, "g": "x", "n": 1}),
            json!({"id": 4}),
        ];
        let ids = |q: &[(&str, &str)]| {
            let q = params(q);
            query(&items, &q)
                .0
                .iter()
                .map(|i| i["id"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&[("_sort", "g,-n")]), [1, 3, 2, 4]);
        assert_eq!(
            ids(&[("_sort", "g,n"), ("_order", "desc,asc")]),
            [2, 3, 1, 4]
        );
        assert_eq!(ids(&[("_sort", "-n")]), [1, 2, 3, 4]); // stable, and missing values last
        assert_eq!(ids(&[("_sort", "n"), ("_order", "desc")]), [1, 2, 3, 4]);
    }

    #[test]
    fn paging_styles() {
        let items: Vec<Value> = (1..=7).map(|i| json!({"id": i})).collect();
        let window = |q: &[(&str, &str)]| {
            let q = params(q);
            let p = Parsed::new(&q);
            (p.paging, p.window(items.len()))
        };
        assert_eq!(window(&[("_start", "2"), ("_end", "4")]).1, 2..4);
        assert_eq!(window(&[("_start", "5"), ("_limit", "10")]).1, 5..7);
        assert_eq!(window(&[("_end", "3")]).1, 0..3);
        assert_eq!(window(&[("_start", "6"), ("_end", "2")]).1, 6..6);
        assert_eq!(window(&[("_per_page", "3")]).1, 0..3);
        assert_eq!(window(&[("_page", "3"), ("_per_page", "3")]).1, 6..7);
        assert_eq!(window(&[("_page", "99"), ("_per_page", "3")]).1, 6..7); // clamped to the last page
        assert_eq!(window(&[("_page", "2"), ("_per_page", "0")]).1, 1..2); // bad per_page -> 1
        assert_eq!(Parsed::envelope_page(99, 3, 7), (3, 3));
        assert_eq!(Parsed::envelope_page(1, 10, 0), (1, 1));
    }

    #[test]
    fn singular_and_plural() {
        for (one, many) in [
            ("post", "posts"),
            ("category", "categories"),
            ("box", "boxes"),
            ("day", "days"),
            ("class", "classes"),
            ("match", "matches"),
        ] {
            assert_eq!(singular(many), one);
            assert_eq!(plural(one), many);
        }
        assert_eq!(singular("data"), "data");
    }

    #[test]
    fn indexes_give_same_results_as_scan() {
        let items = vec![
            json!({"id": 1, "k": "5", "n": 5, "b": true}),
            json!({"id": 2, "k": 5, "n": 5.0}),
            json!({"id": 3, "k": "a", "n": 0, "b": false}),
            json!({"id": 4, "n": -0.0, "b": null}),
            json!({"id": 5, "k": "05", "n": "5"}),
            json!({"id": 6, "k": "a", "n": 7, "b": [1]}),
            json!({"id": 7, "k": "ΣΑΣ", "n": "Straße"}),
            json!([1, 2]),
        ];
        let texts = Texts::build(&items);
        let idx: HashMap<&str, EqIndex> = ["k", "n", "b", "id", "missing"]
            .iter()
            .map(|f| (*f, build_eq(&items, f)))
            .collect();
        let cases: &[&[(&str, &str)]] = &[
            &[("k", "5")],
            &[("k", "05")],
            &[("k", "a")],
            &[("n", "5")],
            &[("n", "0")],
            &[("n", "-0")],
            &[("b", "true")],
            &[("b", "null")],
            &[("b", "[1]")],
            &[("k", "a"), ("n", "7")],
            &[("k", "a"), ("n", "5")],
            &[("k", "a"), ("_sort", "n"), ("_order", "desc")],
            &[("n", "5"), ("_page", "2"), ("_limit", "1")],
            &[("k", "zzz")],
            &[("missing", "1")],
            &[("k", "a"), ("q", "7")],
            &[("k", "a"), ("n_gte", "1")],
            &[("k:in", "a,5")],
            &[("k_in", "05, ΣΑΣ, zzz")],
            &[("n:in", "5,0"), ("k", "5")],
            &[("q", "a")],
            &[("q", "5")],
            &[("q", "true")],
            &[("q", "σας")],
            &[("q", "STRASSE")],
            &[("q", "straße")],
            &[("q", "a\u{0}7")],
            &[("q", "")],
            &[("q", "a"), ("k", "a")],
        ];
        for case in cases {
            let q = params(case);
            let p = Parsed::new(&q);
            let scan = p.run(&items, |_| None, None);
            let indexed = p.run(
                &items,
                |f| idx.get(f.field.as_str()).map(|i| eq_lookup(i, f)),
                Some(&texts),
            );
            assert_eq!(scan, indexed, "{case:?}");
        }
    }

    #[test]
    fn texts_stay_exact_through_edits() {
        let mut items: Vec<Value> = (0..6)
            .map(|i| json!({"id": i, "t": format!("v{i}")}))
            .collect();
        let mut t = Texts::build(&items);
        let edits: &[(usize, Option<Value>)] = &[
            (2, Some(json!({"id": 2, "t": "a much longer value v9"}))),
            (0, None),
            (3, Some(json!({"id": 4}))),
            (4, None),
            (0, Some(json!({"t": "ΣΑΣ"}))),
        ];
        for (i, new) in edits {
            match new {
                Some(v) => items[*i] = v.clone(),
                None => drop(items.remove(*i)),
            }
            t.replace(*i, new.as_ref());
            let fresh = Texts::build(&items);
            assert_eq!((&t.buf, &t.starts), (&fresh.buf, &fresh.starts));
            for needle in ["v", "v9", "1", "σας", "zz"] {
                assert_eq!(t.find(needle), fresh.find(needle), "{needle}");
            }
        }
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, Option<String>) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(CONTENT_TYPE, "application/json");
        let req = req
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let total = res
            .headers()
            .get("x-total-count")
            .map(|v| v.to_str().unwrap().to_string());
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            total,
        )
    }

    async fn raw(app: &Router, uri: &str) -> (StatusCode, String) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn index_ids_and_cache_stay_correct() {
        let app = test_app(
            json!({"posts": [{"id": 1, "t": "a"}, {"id": 2, "t": "b"}, {"id": 3, "t": "c"}, {"id": "x", "t": "s"}], "profile": {"name": "p"}}),
        );

        assert_eq!(call(&app, "GET", "/posts/1", None).await.1["t"], "a");
        assert_eq!(call(&app, "GET", "/posts/x", None).await.1["t"], "s");
        assert_eq!(
            call(&app, "GET", "/posts", None).await.2.as_deref(),
            Some("4")
        );
        assert_eq!(
            call(&app, "POST", "/posts", Some(json!({"id": 2}))).await.0,
            StatusCode::CONFLICT
        );

        // delete shifts positions; cached reads must not serve the old state
        assert_eq!(call(&app, "GET", "/posts/3", None).await.1["t"], "c");
        assert_eq!(
            call(&app, "DELETE", "/posts/2", None).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "GET", "/posts/2", None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(call(&app, "GET", "/posts/3", None).await.1["t"], "c");
        assert_eq!(
            call(&app, "GET", "/posts", None).await.2.as_deref(),
            Some("3")
        );

        // ids keep counting past the max, even after deletes and explicit ids
        assert_eq!(
            call(&app, "POST", "/posts", Some(json!({}))).await.1["id"],
            4
        );
        assert_eq!(
            call(&app, "POST", "/posts", Some(json!({"id": 10})))
                .await
                .1["id"],
            10
        );
        assert_eq!(
            call(&app, "POST", "/posts", Some(json!({}))).await.1["id"],
            11
        );
        assert_eq!(call(&app, "GET", "/posts/11", None).await.0, StatusCode::OK);

        // updates are visible through the cache and keep the id
        call(&app, "PATCH", "/posts/3", Some(json!({"t": "C", "id": 99}))).await;
        assert_eq!(
            call(&app, "GET", "/posts/3", None).await.1,
            json!({"id": 3, "t": "C"})
        );
        call(&app, "PUT", "/profile", Some(json!({"name": "q"}))).await;
        assert_eq!(
            call(&app, "GET", "/profile", None).await.1,
            json!({"name": "q"})
        );

        assert_eq!(
            call(&app, "GET", "/nope", None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "GET", "/profile/1", None).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn eq_index_stays_correct_through_writes() {
        let app = test_app(
            json!({"posts": [{"id": 1, "t": "a"}, {"id": 2, "t": "b"}, {"id": 3, "t": "a"}, {"id": 4, "t": "b"}]}),
        );
        let ids = |v: Value| {
            v.as_array()
                .unwrap()
                .iter()
                .map(|i| i["id"].clone())
                .collect::<Vec<_>>()
        };
        let get = |uri: &'static str| {
            let app = app.clone();
            async move { ids(call(&app, "GET", uri, None).await.1) }
        };

        assert_eq!(get("/posts?t=a").await, [json!(1), json!(3)]); // builds the index
        call(&app, "POST", "/posts", Some(json!({"t": "a"}))).await; // id 5, appended
        assert_eq!(get("/posts?t=a").await, [json!(1), json!(3), json!(5)]);
        call(&app, "PATCH", "/posts/2", Some(json!({"t": "a"}))).await; // b -> a
        assert_eq!(
            get("/posts?t=a").await,
            [json!(1), json!(2), json!(3), json!(5)]
        );
        assert_eq!(get("/posts?t=b").await, [json!(4)]);
        call(&app, "PUT", "/posts/3", Some(json!({"other": 1}))).await; // field removed
        assert_eq!(get("/posts?t=a").await, [json!(1), json!(2), json!(5)]);
        call(&app, "DELETE", "/posts/1", None).await; // shifts every later position
        assert_eq!(get("/posts?t=a").await, [json!(2), json!(5)]);
        assert_eq!(get("/posts?t=b").await, [json!(4)]);
        assert_eq!(get("/posts?t:in=a,b").await, [json!(2), json!(4), json!(5)]);
        let (_, page, total) = call(&app, "GET", "/posts?t=a&_page=2&_limit=1", None).await;
        assert_eq!((ids(page), total.as_deref()), (vec![json!(5)], Some("2")));

        // search text follows writes too
        assert_eq!(get("/posts?q=other").await, Vec::<Value>::new()); // builds the search text; keys are not searched
        call(&app, "POST", "/posts", Some(json!({"t": "Needle"}))).await; // id 6
        assert_eq!(get("/posts?q=needle").await, [json!(6)]);
        call(&app, "PATCH", "/posts/4", Some(json!({"t": "NEEDLE too"}))).await;
        assert_eq!(get("/posts?q=needle").await, [json!(4), json!(6)]);
        call(&app, "DELETE", "/posts/2", None).await;
        assert_eq!(get("/posts?q=needle").await, [json!(4), json!(6)]);
        assert_eq!(get("/posts?q=a").await, [json!(5)]);
    }

    #[tokio::test]
    async fn envelope_pagination() {
        let app = test_app(json!({"posts": (1..=5).map(|i| json!({"id": i})).collect::<Vec<_>>()}));
        let (_, body, total) = call(&app, "GET", "/posts?_page=2&_per_page=2", None).await;
        assert_eq!(
            body,
            json!({"first": 1, "prev": 1, "next": 3, "last": 3, "pages": 3, "items": 5, "data": [{"id": 3}, {"id": 4}]})
        );
        assert_eq!(total.as_deref(), Some("5"));
        let (_, body, _) = call(&app, "GET", "/posts?_page=1&_per_page=10", None).await;
        assert_eq!(
            (
                body["prev"].clone(),
                body["next"].clone(),
                body["pages"].clone()
            ),
            (Value::Null, Value::Null, json!(1))
        );
        assert_eq!(
            call(&app, "GET", "/posts?_start=1&_end=3", None).await.1,
            json!([{"id": 2}, {"id": 3}])
        );
    }

    #[tokio::test]
    async fn relations_embed_expand_and_nested_routes() {
        let app = test_app(json!({
            "posts": [{"id": 1, "title": "a"}, {"id": 2, "title": "b"}],
            "comments": [{"id": 1, "postId": 1, "body": "x"}, {"id": 2, "postId": 2, "body": "y"}, {"id": 3, "postId": 1, "body": "z"}],
            "categories": [{"id": "c1", "name": "news"}],
            "entries": [{"id": 1, "categoryId": "c1"}]
        }));
        let (_, post, _) = call(&app, "GET", "/posts/1?_embed=comments", None).await;
        assert_eq!(
            post["comments"],
            json!([{"id": 1, "postId": 1, "body": "x"}, {"id": 3, "postId": 1, "body": "z"}])
        );
        let (_, list, _) = call(&app, "GET", "/posts?_embed=comments&_sort=-id", None).await;
        assert_eq!(
            list[0]["comments"],
            json!([{"id": 2, "postId": 2, "body": "y"}])
        );

        let (_, comment, _) = call(&app, "GET", "/comments/2?_embed=post", None).await;
        assert_eq!(comment["post"], json!({"id": 2, "title": "b"}));
        let (_, comment, _) = call(&app, "GET", "/comments/3?_expand=post", None).await;
        assert_eq!(comment["post"]["title"], "a");
        let (_, entry, _) = call(&app, "GET", "/entries/1?_embed=category", None).await;
        assert_eq!(entry["category"]["name"], "news");
        let (_, both, _) = call(&app, "GET", "/posts/1?_embed=comments&_embed=nothing", None).await;
        assert!(both.get("nothing").is_none() && both["comments"].is_array());

        let (status, kids, total) = call(&app, "GET", "/posts/1/comments?_sort=-id", None).await;
        assert_eq!((status, total.as_deref()), (StatusCode::OK, Some("2")));
        assert_eq!(kids[0]["id"], 3);
        assert_eq!(
            call(&app, "GET", "/posts/9/comments", None).await.0,
            StatusCode::NOT_FOUND
        );
        // unknown names must 404, never panic (release builds abort on panic)
        for (method, uri) in [
            ("GET", "/nope/1"),
            ("GET", "/nope/1/x"),
            ("POST", "/nope/1/x"),
            ("POST", "/posts/9/comments"),
            ("POST", "/posts/1/nope"),
        ] {
            let status = call(&app, method, uri, Some(json!({}))).await.0;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
        }
        let (status, made, _) = call(
            &app,
            "POST",
            "/posts/2/comments",
            Some(json!({"body": "new"})),
        )
        .await;
        assert_eq!(
            (status, made["postId"].clone(), made["id"].clone()),
            (StatusCode::CREATED, json!(2), json!(4))
        );
        // the children index built above must have picked up the new comment
        let (_, post, _) = call(&app, "GET", "/posts/2?_embed=comments", None).await;
        assert_eq!(post["comments"].as_array().unwrap().len(), 2);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("json-server-rs-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn failed_save_keeps_original_and_removes_partial_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("db.json");
        std::fs::write(&file, "{}").unwrap();
        let result = atomic_save(&file, |out| {
            std::io::Write::write_all(out, b"{")?;
            Err(std::io::Error::other("interrupted"))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(file).unwrap(), "{}");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn save_preserves_symlink_and_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("db.json");
        let link = dir.path().join("link.json");
        std::fs::write(&file, "{}").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&file, &link).unwrap();
        atomic_save(&link, |out| std::io::Write::write_all(out, b"[]")).unwrap();
        assert!(link.is_symlink());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[]");
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o640);
    }

    #[tokio::test]
    async fn shutdown_retries_a_failed_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("db.json");
        let state = load(
            serde_json::from_str(r#"{"posts":[]}"#).unwrap(),
            file.clone(),
            Vec::new(),
        );
        let app = app(state.clone(), false, Duration::ZERO);
        call(&app, "POST", "/posts", Some(json!({}))).await;
        assert!(flush(&state).is_err());
        std::fs::write(&file, "{}").unwrap();
        flush(&state).unwrap();
        let data: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(data["posts"][0]["id"], 1);
    }

    #[tokio::test]
    async fn watch_reloads_external_edits_only() {
        let dir = temp_dir("watch");
        let file = dir.join("db.json");
        std::fs::write(&file, r#"{"posts": [{"id": 1}]}"#).unwrap();
        let state = load(
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap(),
            file.clone(),
            Vec::new(),
        );
        flush(&state).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            r#"{"posts": [{"id": 1}]}"#
        );
        let app = app(state.clone(), false, Duration::ZERO);
        assert_eq!(
            call(&app, "GET", "/posts", None).await.2.as_deref(),
            Some("1")
        );

        // our own save must not count as an external change
        call(&app, "POST", "/posts", Some(json!({}))).await;
        flush(&state).unwrap();
        let saved = std::fs::read_to_string(&file).unwrap();
        reload_if_changed(&state);
        assert_eq!(
            call(&app, "GET", "/posts", None).await.2.as_deref(),
            Some("2")
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);

        // an edit by hand is picked up, including new collections and their indexes
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, r#"{"posts": [{"id": 7, "t": "a"}], "tags": []}"#).unwrap();
        reload_if_changed(&state);
        assert_eq!(
            call(&app, "GET", "/posts", None).await.1,
            json!([{"id": 7, "t": "a"}])
        );
        assert_eq!(
            call(&app, "GET", "/posts?t=a", None).await.2.as_deref(),
            Some("1")
        );
        assert_eq!(call(&app, "GET", "/tags", None).await.0, StatusCode::OK);
        assert_eq!(
            call(&app, "POST", "/posts", Some(json!({}))).await.1["id"],
            8
        );

        // broken JSON keeps the current data
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&file, r#"{"posts": [ oops"#).unwrap();
        reload_if_changed(&state);
        assert_eq!(
            call(&app, "GET", "/posts", None).await.2.as_deref(),
            Some("2")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn static_files_fill_in_around_the_api() {
        let dir = temp_dir("static");
        std::fs::write(dir.join("index.html"), "<h1>home</h1>").unwrap();
        std::fs::create_dir_all(dir.join("css/deep")).unwrap();
        std::fs::write(dir.join("css/site.css"), "body{}").unwrap();
        std::fs::write(dir.join("css/deep/x.css"), "x{}").unwrap();
        std::fs::write(dir.join("posts"), "a file shadowed by the API").unwrap();
        let data = json!({"posts": [{"id": 1}]});
        let app = app(
            load(
                data.as_object().unwrap().clone(),
                "unused.json".into(),
                vec![dir.clone()],
            ),
            false,
            Duration::ZERO,
        );

        assert_eq!(
            raw(&app, "/").await,
            (StatusCode::OK, "<h1>home</h1>".into())
        );
        assert_eq!(
            raw(&app, "/css/site.css").await,
            (StatusCode::OK, "body{}".into())
        );
        assert_eq!(
            raw(&app, "/css/deep/x.css").await,
            (StatusCode::OK, "x{}".into())
        );
        assert_eq!(
            raw(&app, "/posts").await,
            (StatusCode::OK, r#"[{"id":1}]"#.into())
        );
        assert_eq!(raw(&app, "/missing.txt").await.0, StatusCode::NOT_FOUND);
        assert_eq!(raw(&app, "/../Cargo.toml").await.0, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ids_of(items: &[Value], q: &[(&str, &str)]) -> Vec<u64> {
        let q = params(q);
        query(items, &q)
            .0
            .iter()
            .map(|i| i["id"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn nested_paths_and_regex_like() {
        let items = vec![
            json!({"id": 1, "author": {"name": "Ann", "age": 30}, "tags": ["a", "b"], "title": "Hello"}),
            json!({"id": 2, "author": {"name": "Bob", "age": 20}, "tags": ["b"], "title": "world"}),
            json!({"id": 3, "a.b": "lit", "title": "(x)"}),
        ];
        assert_eq!(ids_of(&items, &[("author.name", "Ann")]), [1]);
        assert_eq!(ids_of(&items, &[("author.age:gt", "25")]), [1]);
        assert_eq!(ids_of(&items, &[("tags.0", "b")]), [2]);
        assert_eq!(ids_of(&items, &[("a.b", "lit")]), [3]); // an exact key with a dot still works
        assert_eq!(ids_of(&items, &[("_sort", "author.age")]), [2, 1, 3]);
        assert_eq!(ids_of(&items, &[("_sort", "-author.name")]), [2, 1, 3]);
        assert_eq!(ids_of(&items, &[("title_like", "^hel")]), [1]);
        assert_eq!(ids_of(&items, &[("title_like", "D$")]), [2]);
        assert_eq!(ids_of(&items, &[("title_like", "h|w")]), [1, 2]);
        assert_eq!(ids_of(&items, &[("title_like", "o")]), [1, 2]);
        assert_eq!(ids_of(&items, &[("title_like", "(x")]), [3]); // invalid regex: plain substring
        // a nested-path equality index answers exactly like a scan
        let idx = build_eq(&items, "author.name");
        let q = params(&[("author.name", "Bob")]);
        let p = Parsed::new(&q);
        let indexed = p.run(&items, |f| Some(eq_lookup(&idx, f)), None);
        assert_eq!(indexed, p.run(&items, |_| None, None));
    }

    #[test]
    fn where_filters() {
        let items = vec![
            json!({"id": 1, "views": 10, "tag": "a", "author": {"name": "Ann"}}),
            json!({"id": 2, "views": 20, "tag": "b", "author": {"name": "Bob"}}),
            json!({"id": 3, "views": 30, "tag": "c"}),
        ];
        let w = |json: &str| ids_of(&items, &[("_where", json)]);
        assert_eq!(
            w(r#"{"or": [{"views": {"lt": 15}}, {"tag": {"eq": "c"}}]}"#),
            [1, 3]
        );
        assert_eq!(w(r#"{"views": {"gte": 15, "lte": 25}}"#), [2]);
        assert_eq!(w(r#"{"author": {"name": {"startsWith": "b"}}}"#), [2]);
        assert_eq!(w(r#"{"tag": {"in": ["a", "c"]}}"#), [1, 3]);
        assert_eq!(w(r#"{"tag": {"in": "a,b"}}"#), [1, 2]);
        assert_eq!(w(r#"{"tag": "b"}"#), [2]); // a plain value means equality
        assert_eq!(w(r#"{"views": {"gt": 15, "bogus": 1}}"#), [2, 3]); // unknown operators are ignored
        assert_eq!(w(r#"{"views": {"bogus": 1}}"#), Vec::<u64>::new()); // no operator: the nested field views.bogus
        // `_where` adds to the other filters
        let both = ids_of(
            &items,
            &[
                ("views:gt", "15"),
                (
                    "_where",
                    r#"{"or": [{"tag": {"eq": "a"}}, {"tag": {"eq": "c"}}]}"#,
                ),
            ],
        );
        assert_eq!(both, [3]);
        for bad in ["not json", "[1]", r#"{"or": 5}"#, r#"{"or": [1]}"#] {
            let q = params(&[("_where", bad)]);
            assert!(Parsed::new(&q).bad, "{bad}");
        }
    }

    fn enc(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn where_over_http() {
        let app = test_app(json!({"posts": [{"id": 1, "t": "a"}, {"id": 2, "t": "b"}]}));
        let uri = format!("/posts?_where={}", enc(r#"{"t": {"eq": "b"}}"#));
        assert_eq!(
            call(&app, "GET", &uri, None).await.1,
            json!([{"id": 2, "t": "b"}])
        );
        let bad = format!("/posts?_where={}", enc("{oops"));
        assert_eq!(
            call(&app, "GET", &bad, None).await.0,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn delete_unlinks_and_cascades() {
        let app = test_app(json!({
            "posts": [{"id": 1}, {"id": 2}],
            "comments": [{"id": 1, "postId": 1}, {"id": 2, "postId": 1}, {"id": 3, "postId": 2}],
            "likes": [{"id": 1, "postId": "1"}]
        }));
        let count = |uri: &'static str| {
            let app = app.clone();
            async move { call(&app, "GET", uri, None).await.2 }
        };
        assert_eq!(count("/comments?postId=1").await.as_deref(), Some("2")); // builds an index

        let (status, gone, _) = call(&app, "DELETE", "/posts/1", None).await;
        assert_eq!((status, gone), (StatusCode::OK, json!({"id": 1})));
        assert_eq!(count("/comments?postId=1").await.as_deref(), Some("0"));
        assert_eq!(
            call(&app, "GET", "/comments/2", None).await.1,
            json!({"id": 2, "postId": null})
        );
        assert_eq!(
            call(&app, "GET", "/likes/1", None).await.1["postId"],
            Value::Null
        ); // "1" matched 1

        call(&app, "DELETE", "/posts/2?_dependent=comments,likes", None).await;
        assert_eq!(
            call(&app, "GET", "/comments/3", None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(count("/comments").await.as_deref(), Some("2")); // unlinked earlier, so kept
        assert_eq!(
            call(&app, "GET", "/comments/2", None).await.0,
            StatusCode::OK
        ); // id index rebuilt
        assert_eq!(count("/comments?postId=null").await.as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn home_page_and_db() {
        let app = test_app(json!({"posts": [{"id": 1}], "<x>": {}}));
        let req = Request::builder()
            .uri("/")
            .header("accept", "text/html,application/xhtml+xml")
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8_lossy(&bytes);
        assert!(
            html.contains("href=\"/posts\"") && html.contains("1 items"),
            "{html}"
        );
        assert!(
            html.contains("&lt;x&gt;")
                && html.contains("href=\"/%3Cx%3E\"")
                && !html.contains("<x>")
        );
        let whole = json!({"posts": [{"id": 1}], "<x>": {}});
        assert_eq!(call(&app, "GET", "/", None).await.1, whole);
        assert_eq!(call(&app, "GET", "/db", None).await.1, whole);
        // a collection named db wins over the /db shortcut
        let app = test_app(json!({"db": [{"id": 1}]}));
        assert_eq!(call(&app, "GET", "/db", None).await.1, json!([{"id": 1}]));
    }

    #[tokio::test]
    async fn route_rewrites() {
        let rules: Vec<(String, String)> = [
            ("/api/*", "/$1"),
            ("/blog/:id", "/posts/:id"),
            ("/:resource/:id/show", "/:resource/:id"),
            ("/by/:cat", "/posts?tag=:cat"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        assert_eq!(
            rewrite(&rules, "/api/posts/1", None).as_deref(),
            Some("/posts/1")
        );
        assert_eq!(
            rewrite(&rules, "/api/posts", Some("a=1")).as_deref(),
            Some("/posts?a=1")
        );
        assert_eq!(
            rewrite(&rules, "/blog/5", None).as_deref(),
            Some("/posts/5")
        );
        assert_eq!(
            rewrite(&rules, "/posts/3/show", None).as_deref(),
            Some("/posts/3")
        );
        assert_eq!(
            rewrite(&rules, "/by/news", Some("x=1")).as_deref(),
            Some("/posts?tag=news&x=1")
        );
        assert_eq!(rewrite(&rules, "/posts/3", None), None);
        assert_eq!(rewrite(&rules, "/blog/", None), None); // :id needs a value

        let data = json!({"posts": [{"id": 1, "tag": "news"}, {"id": 2, "tag": "x"}]});
        let svc = with_routes(test_app(data), rules);
        for (uri, want) in [
            ("/api/posts/1", json!({"id": 1, "tag": "news"})),
            ("/by/x", json!([{"id": 2, "tag": "x"}])),
        ] {
            let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let res = svc.clone().oneshot(req).await.unwrap();
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                want,
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn read_only_rejects_changes() {
        let data = json!({"posts": [{"id": 1}], "profile": {"name": "a"}});
        let state = load(
            data.as_object().unwrap().clone(),
            "unused.json".into(),
            Vec::new(),
        );
        let app = app(state, true, Duration::ZERO);
        for (method, uri) in [
            ("POST", "/posts"),
            ("PUT", "/posts/1"),
            ("PATCH", "/posts/1"),
            ("DELETE", "/posts/1"),
            ("POST", "/posts/1/comments"),
            ("PUT", "/profile"),
            ("PATCH", "/profile"),
        ] {
            let (status, ..) = call(&app, method, uri, Some(json!({"x": 1}))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
        assert_eq!(call(&app, "HEAD", "/posts", None).await.0, StatusCode::OK);
        assert_eq!(call(&app, "GET", "/db", None).await.1, data);

        // a browser on another origin can read the refusal
        let req = Request::builder()
            .method("DELETE")
            .uri("/posts/1")
            .header("origin", "http://localhost:5173")
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.headers()["access-control-allow-origin"], "*");
    }

    #[tokio::test]
    async fn delay_holds_back_responses() {
        let data = json!({"posts": [{"id": 1}]});
        let state = load(
            data.as_object().unwrap().clone(),
            "unused.json".into(),
            Vec::new(),
        );
        let app = app(state, false, Duration::from_millis(80));
        for uri in ["/posts", "/missing/path/that/is/long"] {
            let start = std::time::Instant::now();
            raw(&app, uri).await;
            assert!(start.elapsed() >= Duration::from_millis(80), "{uri}");
        }
    }
}
