//! The telemetry aggregators and the wire payload, ported from
//! `sdk-go/internal/telemetry/{eval_summary,context_shape,example_context,
//! failover}_aggregator.go` and `types.go`.
//!
//! Every aggregator is bounded and drops the newest key when full (P6);
//! existing keys keep counting. They are owned by the telemetry task, so
//! none of them locks.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use md5::{Digest as _, Md5};
use serde::Serialize;
use serde_json::{Value as Json, json};

use crate::config::{StoredValue, ValueData};
use crate::context::{ContextValue, Properties};
use crate::gofmt::{write_go_float, write_go_v_context, write_go_v_json};

/// How long an example context's group key is remembered: each group is
/// sent at most once per hour.
pub(crate) const EXAMPLE_SEEN_TTL: Duration = Duration::from_secs(3600);

/// Unix milliseconds now.
pub(crate) fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Go `Value.StringValue()`: a string as-is, anything else as `%v`.
pub(crate) fn go_string_value(v: &StoredValue) -> String {
    let mut out = String::new();
    match &v.data {
        None => out.push_str("<nil>"),
        Some(ValueData::Bool(b)) => out.push_str(if *b { "true" } else { "false" }),
        Some(ValueData::Int(i)) => out.push_str(&i.to_string()),
        Some(ValueData::Double(f)) => write_go_float(&mut out, *f),
        Some(ValueData::String(s) | ValueData::Unparsed(s)) => out.push_str(s),
        Some(ValueData::StringList(l)) => {
            out.push('[');
            out.push_str(&l.join(" "));
            out.push(']');
        }
        Some(ValueData::Json(j) | ValueData::Other(j)) => write_go_v_json(&mut out, j),
        // Go holds these behind pointers, so %v prints `&{field field}`.
        Some(ValueData::Provided(p)) => {
            out.push_str(&format!("&{{{} {}}}", p.source, p.lookup));
        }
        Some(ValueData::Schema(s)) => {
            out.push_str(&format!("&{{{} {}}}", s.schema_type, s.schema));
        }
        Some(ValueData::WeightedValues(w)) => {
            out.push_str("&{[");
            for (i, wv) in w.weighted_values.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(&format!(
                    "{{{} {{{} {} {}}}}}",
                    wv.weight,
                    wv.value.value_type.as_str(),
                    go_string_value(&wv.value),
                    wv.value.confidential
                ));
            }
            out.push_str("] ");
            out.push_str(&w.hash_by_property_name);
            out.push('}');
        }
    }
    out
}

/// The redacted form of a confidential value (or any value of a secret):
/// `*****` and the first 5 hex digits of the MD5 of its stored string
/// form, never of a resolved or decrypted value (Go `reportableValueFor`).
pub(crate) fn redact(v: &StoredValue) -> String {
    let digest = Md5::digest(go_string_value(v).as_bytes());
    format!("*****{}", &hex(&digest[..3])[..5])
}

/// Go `marshalSelectedValue`: bool, int, double, string and string list
/// keep their type; everything else is `{"string": "%v"}` (plan D12 (a)).
fn selected_wire(v: &StoredValue) -> Json {
    match &v.data {
        Some(ValueData::Bool(b)) => json!({ "bool": b }),
        Some(ValueData::Int(i)) => json!({ "int": i }),
        Some(ValueData::Double(f)) => json!({ "double": f }),
        Some(ValueData::String(s) | ValueData::Unparsed(s)) => json!({ "string": s }),
        Some(ValueData::StringList(l)) => json!({ "stringList": l }),
        _ => json!({ "string": go_string_value(v) }),
    }
}

/// One matched evaluation, as the summary aggregator takes it.
pub(crate) struct EvalMatch<'a> {
    pub(crate) config_id: &'a str,
    pub(crate) config_key: &'a str,
    pub(crate) config_type: &'a str,
    pub(crate) rule_index: usize,
    pub(crate) weighted_index: usize,
    /// The value to report, when not redacted.
    pub(crate) value: &'a StoredValue,
    /// The redacted form, when the value is confidential.
    pub(crate) reportable: Option<String>,
    pub(crate) reason: u8,
}

struct Counter {
    config_id: String,
    config_key: String,
    config_type: String,
    rule_index: usize,
    weighted_index: usize,
    selected: Json,
    reason: u8,
    count: i64,
}

/// Evaluation summaries: one counter per (config, rule, variant, value).
pub(crate) struct EvalSummaries {
    counters: HashMap<String, Counter>,
    start: i64,
    cap: usize,
}

impl EvalSummaries {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            counters: HashMap::new(),
            start: 0,
            cap,
        }
    }

    pub(crate) fn record(&mut self, m: EvalMatch<'_>) {
        // Go's grouping key: "%s-%d-%d-%v" over the reported value.
        let shown = match &m.reportable {
            Some(r) => r.clone(),
            None => go_string_value(m.value),
        };
        let key = format!(
            "{}-{}-{}-{}",
            m.config_id, m.rule_index, m.weighted_index, shown
        );
        if let Some(c) = self.counters.get_mut(&key) {
            c.count += 1;
            return;
        }
        if self.counters.len() >= self.cap {
            return; // drop newest (P6)
        }
        if self.start == 0 {
            self.start = now_millis();
        }
        let selected = match m.reportable {
            Some(r) => json!({ "string": r }),
            None => selected_wire(m.value),
        };
        self.counters.insert(
            key,
            Counter {
                config_id: m.config_id.to_owned(),
                config_key: m.config_key.to_owned(),
                config_type: m.config_type.to_owned(),
                rule_index: m.rule_index,
                weighted_index: m.weighted_index,
                selected,
                reason: m.reason,
                count: 1,
            },
        );
    }

    pub(crate) fn take(&mut self) -> Option<Event> {
        if self.counters.is_empty() {
            return None;
        }
        // Sorted, so one window always serializes the same way.
        let mut grouped: BTreeMap<(String, String), Vec<WireCounter>> = BTreeMap::new();
        let mut counters: Vec<(String, Counter)> = self.counters.drain().collect();
        counters.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, c) in counters {
            grouped
                .entry((c.config_key, c.config_type))
                .or_default()
                .push(WireCounter {
                    config_id: c.config_id,
                    conditional_value_index: c.rule_index,
                    config_row_index: 0,
                    weighted_value_index: c.weighted_index,
                    selected_value: c.selected,
                    count: c.count,
                    reason: c.reason,
                });
        }
        let summaries = grouped
            .into_iter()
            .map(|((key, ty), counters)| WireSummary { key, ty, counters })
            .collect();
        let start = std::mem::take(&mut self.start);
        Some(Event::Summaries(WireSummaries {
            start,
            end: now_millis(),
            summaries,
        }))
    }
}

/// The merged context set of one record: each named context's properties,
/// shared with the caller's (immutable) set.
pub(crate) type ContextSet = Vec<(String, Arc<Properties>)>;

/// Go `inferFieldType`: int 1, string 2 (and null), double 4, bool 5,
/// array 10.
fn field_type(v: &ContextValue) -> u8 {
    match v {
        ContextValue::Int(_) => 1,
        ContextValue::Null | ContextValue::String(_) => 2,
        ContextValue::Double(_) => 4,
        ContextValue::Bool(_) => 5,
        ContextValue::List(_) => 10,
    }
}

/// Context shapes: the field types of each context name.
pub(crate) struct Shapes {
    shapes: BTreeMap<String, BTreeMap<String, u8>>,
    fields: usize,
    cap: usize,
}

impl Shapes {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            shapes: BTreeMap::new(),
            fields: 0,
            cap,
        }
    }

    /// Returns whether recording `set` again would now change nothing
    /// (`complete`), and whether a known field changed type (`retyped`).
    pub(crate) fn record(&mut self, set: &ContextSet) -> (bool, bool) {
        let (mut complete, mut retyped) = (true, false);
        for (name, props) in set {
            if !self.shapes.contains_key(name) && self.fields < self.cap {
                self.shapes.insert(name.clone(), BTreeMap::new());
            }
            if !self.shapes.contains_key(name) && props.is_empty() {
                complete = false; // cap reached: the name itself was not stored
            }
            for (field, value) in props.iter() {
                let ty = field_type(value);
                let known = self.shapes.get(name).and_then(|f| f.get(field)).copied();
                match known {
                    Some(prev) => {
                        retyped |= prev != ty;
                    }
                    None if self.fields >= self.cap => {
                        complete = false; // drop the new field (P6)
                        continue;
                    }
                    None => self.fields += 1,
                }
                self.shapes
                    .entry(name.clone())
                    .or_default()
                    .insert(field.clone(), ty);
            }
        }
        (complete, retyped)
    }

    pub(crate) fn take(&mut self) -> Option<Event> {
        if self.shapes.is_empty() {
            return None;
        }
        self.fields = 0;
        let shapes = std::mem::take(&mut self.shapes)
            .into_iter()
            .map(|(name, field_types)| WireShape { name, field_types })
            .collect();
        Some(Event::ContextShapes(WireShapes { shapes }))
    }
}

/// Go `hasIdentifyingKey`: some context has a non-empty `key` or
/// `trackingId`.
fn has_identity(set: &ContextSet) -> bool {
    set.iter().any(|(_, props)| {
        ["key", "trackingId"].iter().any(|f| match props.get(*f) {
            None | Some(ContextValue::Null) => false,
            Some(ContextValue::String(s)) => !s.is_empty(),
            Some(_) => true,
        })
    })
}

/// Go `contextGroupKey`: `name=<key or trackingId>` (or just the name)
/// per context, sorted, joined with `|`.
fn group_key(set: &ContextSet) -> String {
    let mut parts: Vec<String> = set
        .iter()
        .map(|(name, props)| {
            let id = match props.get("key") {
                None | Some(ContextValue::Null) => props.get("trackingId"),
                some => some,
            };
            match id {
                Some(v) if *v != ContextValue::Null => {
                    let mut s = format!("{name}=");
                    write_go_v_context(&mut s, v);
                    s
                }
                _ => name.clone(),
            }
        })
        .collect();
    parts.sort();
    parts.join("|")
}

fn context_json(v: &ContextValue) -> Json {
    match v {
        ContextValue::Null => Json::Null,
        ContextValue::String(s) => Json::from(s.as_str()),
        ContextValue::Int(i) => Json::from(*i),
        ContextValue::Double(f) => Json::from(*f),
        ContextValue::Bool(b) => Json::from(*b),
        ContextValue::List(l) => Json::Array(l.iter().map(context_json).collect()),
    }
}

/// The clock the example rate limit reads: the wall clock, or a test's.
pub(crate) type Now = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Example contexts: one per group key per window, and per hour.
pub(crate) struct Examples {
    examples: BTreeMap<String, WireExample>,
    cap: usize,
    seen: HashMap<String, Instant>,
    seen_cap: usize,
    pub(crate) now: Now,
}

impl Examples {
    pub(crate) fn new(cap: usize, seen_cap: usize, now: Now) -> Self {
        Self {
            examples: BTreeMap::new(),
            cap,
            seen: HashMap::new(),
            seen_cap,
            now,
        }
    }

    /// Returns until when recording `set` again stays a no-op (`None`: for
    /// good), and whether it is a no-op now at all (`settled`).
    pub(crate) fn record(&mut self, set: &ContextSet) -> (Option<Instant>, bool) {
        if !has_identity(set) {
            return (None, true); // not reportable
        }
        let key = group_key(set);
        let last = self.seen.get(&key).copied();
        if self.examples.contains_key(&key) {
            return (last.map(|t| t + EXAMPLE_SEEN_TTL), last.is_some());
        }
        let now = (self.now)();
        if let Some(t) = last {
            if now.duration_since(t) < EXAMPLE_SEEN_TTL {
                return (Some(t + EXAMPLE_SEEN_TTL), true);
            }
        }
        if self.examples.len() >= self.cap {
            return (None, false); // drop newest (P6), not marked seen
        }
        if last.is_none() && self.seen.len() >= self.seen_cap {
            return (None, false); // seen-map full: retried later
        }
        self.seen.insert(key.clone(), now);
        let contexts = set
            .iter()
            .map(|(name, props)| WireNamedContext {
                ty: name.clone(),
                values: props
                    .iter()
                    .map(|(k, v)| (k.clone(), context_json(v)))
                    .collect(),
            })
            .collect();
        self.examples.insert(
            key,
            WireExample {
                timestamp: now_millis(),
                context_set: WireContextSet { contexts },
            },
        );
        (Some(now + EXAMPLE_SEEN_TTL), true)
    }

    pub(crate) fn take(&mut self) -> Option<Event> {
        let now = (self.now)();
        self.seen
            .retain(|_, t| now.duration_since(*t) < EXAMPLE_SEEN_TTL);
        if self.examples.is_empty() {
            return None;
        }
        let examples = std::mem::take(&mut self.examples).into_values().collect();
        Some(Event::ExampleContexts(WireExamples { examples }))
    }
}

/// Failover counters (Go `FailoverAggregator`). Sent only when one is
/// non-zero. Recorded by the delivery paths from any thread; taken by the
/// telemetry task at each flush. One lock, like Go's mutex: a take never
/// splits a record between windows. Recorded once per fetch cycle, so the
/// lock is not on the evaluation path.
#[derive(Debug, Default)]
pub(crate) struct Failover {
    counts: std::sync::Mutex<FailoverCounts>,
}

#[derive(Debug, Default)]
struct FailoverCounts {
    start: i64,
    hedge_fired: i64,
    guard_rejected: i64,
    resolved_from_primary: i64,
    resolved_from_secondary: i64,
}

impl Failover {
    fn record(&self, f: impl FnOnce(&mut FailoverCounts)) {
        let mut c = crate::sync::lock(&self.counts);
        if c.start == 0 {
            c.start = now_millis();
        }
        f(&mut c);
    }

    /// A fetch cycle fired more than one leg.
    pub(crate) fn hedge_fired(&self) {
        self.record(|c| c.hedge_fired += 1);
    }

    /// A 200 was dropped as strictly older than the held generation.
    pub(crate) fn guard_rejected(&self) {
        self.record(|c| c.guard_rejected += 1);
    }

    /// A config from leg `index` was installed.
    pub(crate) fn resolved_from(&self, index: usize) {
        self.record(|c| {
            if index == 0 {
                c.resolved_from_primary += 1;
            } else {
                c.resolved_from_secondary += 1;
            }
        });
    }

    /// The open window's counts without taking them: (hedgeFired,
    /// guardRejected, resolvedFromPrimary, resolvedFromSecondary).
    #[cfg(test)]
    pub(crate) fn peek(&self) -> (i64, i64, i64, i64) {
        let c = crate::sync::lock(&self.counts);
        (
            c.hedge_fired,
            c.guard_rejected,
            c.resolved_from_primary,
            c.resolved_from_secondary,
        )
    }

    pub(crate) fn take(&self) -> Option<Event> {
        let c = std::mem::take(&mut *crate::sync::lock(&self.counts));
        if c.hedge_fired == 0
            && c.guard_rejected == 0
            && c.resolved_from_primary == 0
            && c.resolved_from_secondary == 0
        {
            return None;
        }
        Some(Event::Failover(WireFailover {
            start: c.start,
            end: now_millis(),
            hedge_fired: c.hedge_fired,
            guard_rejected: c.guard_rejected,
            resolved_from_primary: c.resolved_from_primary,
            resolved_from_secondary: c.resolved_from_secondary,
            resolved_from_lkg: 0,
        }))
    }
}

// --- wire types (Go types.go) ----------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Payload {
    pub(crate) instance_hash: String,
    pub(crate) events: Vec<Event>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Event {
    Summaries(WireSummaries),
    ContextShapes(WireShapes),
    ExampleContexts(WireExamples),
    Failover(WireFailover),
}

#[derive(Serialize)]
pub(crate) struct WireSummaries {
    start: i64,
    end: i64,
    summaries: Vec<WireSummary>,
}

#[derive(Serialize)]
struct WireSummary {
    key: String,
    #[serde(rename = "type")]
    ty: String,
    counters: Vec<WireCounter>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCounter {
    config_id: String,
    conditional_value_index: usize,
    config_row_index: usize,
    #[serde(skip_serializing_if = "is_zero")]
    weighted_value_index: usize,
    selected_value: Json,
    count: i64,
    reason: u8,
}

#[derive(Serialize)]
pub(crate) struct WireShapes {
    shapes: Vec<WireShape>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireShape {
    name: String,
    field_types: BTreeMap<String, u8>,
}

#[derive(Serialize)]
pub(crate) struct WireExamples {
    examples: Vec<WireExample>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireExample {
    timestamp: i64,
    context_set: WireContextSet,
}

#[derive(Serialize)]
struct WireContextSet {
    contexts: Vec<WireNamedContext>,
}

#[derive(Serialize)]
struct WireNamedContext {
    #[serde(rename = "type")]
    ty: String,
    values: BTreeMap<String, Json>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WireFailover {
    start: i64,
    end: i64,
    hedge_fired: i64,
    guard_rejected: i64,
    resolved_from_primary: i64,
    resolved_from_secondary: i64,
    resolved_from_lkg: i64,
}

#[cfg(test)]
#[path = "aggregators_tests.rs"]
mod tests;
