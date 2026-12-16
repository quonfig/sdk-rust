//! The evaluator core (plan section 6.7), ported from
//! `sdk-go/evalcore/evaluator.go` and `sdk-go/runtime_eval.go`.
//!
//! A [`Compiled`] config is built once per install, outside any lock. It
//! keeps the environment's rules (selected once) and the default rules,
//! each criterion with its property name pre-split and its match value
//! prepared. [`Compiled::evaluate`] walks the rules top to bottom against
//! the caller's context tiers; the first rule whose criteria all match
//! wins.
//!
//! `IN_SEG` / `NOT_IN_SEG` evaluate the referenced segment's default rules
//! against the same context, through a [`ConfigSource`] (the snapshot's
//! config map). The keys being evaluated above a segment form a path on the
//! stack; a reference back into it is a cycle and reads as a missing
//! segment (Go `evaluateConfig`'s `segPath`, qfg-9dxb.4). Unlike Go, a
//! path longer than [`MAX_SEGMENT_DEPTH`] also reads as missing, so a long
//! acyclic chain cannot overflow a fixed-size thread stack. A matched
//! `weighted_values` value is resolved to one variant ([`weighted`]).

pub(crate) mod operators;
pub(crate) mod regex_go;
pub(crate) mod rfc3339;
pub(crate) mod semver;
pub(crate) mod weighted;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{ConfigResponse, ConfigType, Rule, StoredValue, ValueData, ValueType};
use crate::context::{ContextValue, Contexts, lookup, split_property};
use operators::Matcher;

/// The magic properties that read the current time (Go
/// `evaluateSingleCriterion`).
const CURRENT_TIME_PROPERTIES: [&str; 3] = [
    "prefab.current-time",
    "quonfig.current-time",
    "reforge.current-time",
];

/// Why a value was chosen (Go `EvalReason`, without the getter-level
/// `ERROR`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvalReason {
    /// The config has no targeting rules: its first rule always applies.
    Static,
    /// A rule's criteria matched the context.
    TargetingMatch,
    /// A weighted value picked a variant.
    Split,
}

impl EvalReason {
    /// The OpenFeature reason string.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Static => "STATIC",
            Self::TargetingMatch => "TARGETING_MATCH",
            Self::Split => "SPLIT",
        }
    }
}

/// A matched rule (Go `EvalMatch` with `IsMatch` true).
#[derive(Clone, Copy, Debug)]
pub(crate) struct EvalMatch<'a> {
    pub(crate) value: &'a StoredValue,
    /// The index of the rule within its rule list (environment or default).
    pub(crate) rule_index: usize,
    /// Whether the rule is in the environment's list (else the default
    /// list). Telemetry finds the stored value again through it.
    pub(crate) in_env: bool,
    pub(crate) reason: EvalReason,
    /// The chosen variant when the rule's value was weighted (Go
    /// `IsWeighted` and `WeightedValueIndex`).
    pub(crate) weighted_index: Option<usize>,
    /// The weighted value's `hashByPropertyName` when that property was
    /// missing (or null) in the context, so `""` was hashed (Go
    /// `MissingHashProperty`).
    pub(crate) missing_hash_property: Option<&'a str>,
}

/// Where segment references are looked up (Go `ConfigStoreGetter`).
pub(crate) trait ConfigSource {
    /// The compiled config stored under `key`.
    fn config(&self, key: &str) -> Option<&Compiled>;
}

impl ConfigSource for HashMap<Box<str>, Arc<Compiled>> {
    fn config(&self, key: &str) -> Option<&Compiled> {
        self.get(key).map(|c| &**c)
    }
}

/// No configs: every segment reads as missing.
#[cfg(test)]
pub(crate) struct NoConfigs;

#[cfg(test)]
impl ConfigSource for NoConfigs {
    fn config(&self, _key: &str) -> Option<&Compiled> {
        None
    }
}

/// How many `IN_SEG` / `NOT_IN_SEG` links one evaluation follows. A
/// reference past it reads as a missing segment, the same as a cycle.
/// Go's goroutine stacks grow, so sdk-go has no cap; a Rust thread's stack
/// is fixed (2 MiB for spawned and tokio worker threads) and overflowing it
/// aborts the process, so an unbounded acyclic chain must stop somewhere.
/// Real workspaces nest segments a few levels deep.
pub(crate) const MAX_SEGMENT_DEPTH: usize = 64;

/// The keys of the configs being evaluated above the current one through
/// `IN_SEG` / `NOT_IN_SEG`, innermost first. Lives on the stack, so a
/// config that never references a segment pays nothing for it.
#[derive(Clone, Copy)]
struct SegPath<'p> {
    key: &'p str,
    /// Links from the top config down to this one (the first is 1).
    depth: usize,
    parent: Option<&'p SegPath<'p>>,
}

fn path_contains(mut path: Option<&SegPath<'_>>, key: &str) -> bool {
    while let Some(p) = path {
        if p.key == key {
            return true;
        }
        path = p.parent;
    }
    false
}

/// Where a criterion reads its context value.
#[derive(Debug)]
enum Property {
    /// `prefab.` / `quonfig.` / `reforge.current-time`: the clock, never
    /// the context.
    CurrentTime,
    /// `context.key`, split at the first dot.
    Path { context: Box<str>, key: Box<str> },
}

#[derive(Debug)]
struct CompiledCriterion {
    property: Property,
    matcher: Matcher,
}

#[derive(Debug)]
struct CompiledRule {
    criteria: Box<[CompiledCriterion]>,
    value: StoredValue,
}

/// A config prepared for evaluation in one environment.
#[derive(Debug)]
pub(crate) struct Compiled {
    pub(crate) id: Box<str>,
    pub(crate) key: Box<str>,
    pub(crate) config_type: ConfigType,
    pub(crate) value_type: ValueType,
    pub(crate) send_to_client_sdk: bool,
    /// The rules of the environment being evaluated; empty when the config
    /// has no block for it.
    env_rules: Box<[CompiledRule]>,
    default_rules: Box<[CompiledRule]>,
    /// Some rule has a criterion other than `ALWAYS_TRUE` (Go
    /// `hasTargetingRules`).
    pub(crate) has_targeting_rules: bool,
}

impl Compiled {
    /// Prepares `cfg` for evaluation in environment `env_id` (the envelope's
    /// `meta.environment`). The environment block applies only when its id
    /// equals `env_id`, as Go's `FindEnvironment` decides.
    pub(crate) fn new(cfg: ConfigResponse, env_id: &str) -> Self {
        let has_targeting_rules = has_targeting(&cfg.default.rules)
            || cfg
                .environment
                .as_ref()
                .is_some_and(|e| has_targeting(&e.rules));
        let env_rules = match cfg.environment {
            Some(env) if !env_id.is_empty() && env.id == env_id => compile_rules(env.rules),
            _ => Box::default(),
        };
        Self {
            id: cfg.id.into(),
            key: cfg.key.into(),
            config_type: cfg.config_type,
            value_type: cfg.value_type,
            send_to_client_sdk: cfg.send_to_client_sdk,
            env_rules,
            default_rules: compile_rules(cfg.default.rules),
            has_targeting_rules,
        }
    }

    /// Evaluates against the context `tiers`, oldest first (each newer tier
    /// replaces whole named contexts of the older ones), looking segments up
    /// in `configs`. `None` when no rule matched.
    pub(crate) fn evaluate_in<'a>(
        &'a self,
        tiers: &[&Contexts],
        configs: &dyn ConfigSource,
    ) -> Option<EvalMatch<'a>> {
        self.evaluate_path(tiers, configs, None, true)
    }

    /// [`Self::evaluate_in`] with no other configs: segments read as
    /// missing.
    #[cfg(test)]
    pub(crate) fn evaluate<'a>(&'a self, tiers: &[&Contexts]) -> Option<EvalMatch<'a>> {
        self.evaluate_in(tiers, &NoConfigs)
    }

    /// Go `evaluateConfig`. A segment is evaluated with no environment, so
    /// only its default rules apply (`use_env` false).
    fn evaluate_path<'a>(
        &'a self,
        tiers: &[&Contexts],
        configs: &dyn ConfigSource,
        path: Option<&SegPath<'_>>,
        use_env: bool,
    ) -> Option<EvalMatch<'a>> {
        if use_env {
            if let Some(m) = self.evaluate_rules(&self.env_rules, true, tiers, configs, path) {
                return Some(m);
            }
        }
        self.evaluate_rules(&self.default_rules, false, tiers, configs, path)
    }

    /// The value of the first environment rule, else the first default
    /// rule.
    #[cfg(test)]
    pub(crate) fn first_rule_value(&self) -> Option<&StoredValue> {
        self.env_rules
            .first()
            .or_else(|| self.default_rules.first())
            .map(|r| &r.value)
    }

    /// The value an [`EvalMatch`] selected, found again by its position:
    /// the rule, and the variant when the rule's value is weighted.
    pub(crate) fn value_at(
        &self,
        in_env: bool,
        rule_index: usize,
        weighted_index: Option<usize>,
    ) -> Option<&StoredValue> {
        let rules = if in_env {
            &self.env_rules
        } else {
            &self.default_rules
        };
        let value = &rules.get(rule_index)?.value;
        match (weighted_index, &value.data) {
            (None, _) => Some(value),
            (Some(i), Some(ValueData::WeightedValues(wv))) => {
                wv.weighted_values.get(i).map(|w| &w.value)
            }
            (Some(_), _) => None,
        }
    }

    fn evaluate_rules<'a>(
        &'a self,
        rules: &'a [CompiledRule],
        in_env: bool,
        tiers: &[&Contexts],
        configs: &dyn ConfigSource,
        path: Option<&SegPath<'_>>,
    ) -> Option<EvalMatch<'a>> {
        let (rule_index, rule) = rules.iter().enumerate().find(|(_, rule)| {
            rule.criteria
                .iter()
                .all(|c| self.criterion_matches(c, tiers, configs, path))
        })?;
        if rule.value.value_type == ValueType::WeightedValues {
            if let Some(ValueData::WeightedValues(wv)) = &rule.value.data {
                if let Some(r) = weighted::resolve(wv, &self.key, tiers) {
                    return Some(EvalMatch {
                        value: r.value,
                        rule_index,
                        in_env,
                        reason: EvalReason::Split,
                        weighted_index: Some(r.index),
                        missing_hash_property: r
                            .hash_property_missing
                            .then_some(wv.hash_by_property_name.as_str()),
                    });
                }
            }
        }
        let reason = if rule.value.value_type != ValueType::default()
            && rule_index == 0
            && !self.has_targeting_rules
        {
            EvalReason::Static
        } else {
            EvalReason::TargetingMatch
        };
        Some(EvalMatch {
            value: &rule.value,
            rule_index,
            in_env,
            reason,
            weighted_index: None,
            missing_hash_property: None,
        })
    }

    fn criterion_matches(
        &self,
        c: &CompiledCriterion,
        tiers: &[&Contexts],
        configs: &dyn ConfigSource,
        path: Option<&SegPath<'_>>,
    ) -> bool {
        let now;
        let cv = match &c.property {
            Property::CurrentTime => {
                now = ContextValue::Int(now_millis());
                Some(&now)
            }
            Property::Path { context, key } => lookup(tiers, context, key),
        };
        c.matcher
            .matches(cv, |segment| self.segment(segment, tiers, configs, path))
    }

    /// Go's segment resolver: `Some(member)` for a segment that matched a
    /// rule, `None` for a missing segment, one with no matching rule, or a
    /// reference back into the current path (a cycle), or a reference past
    /// [`MAX_SEGMENT_DEPTH`] links.
    fn segment(
        &self,
        segment_key: &str,
        tiers: &[&Contexts],
        configs: &dyn ConfigSource,
        path: Option<&SegPath<'_>>,
    ) -> Option<bool> {
        if segment_key == &*self.key || path_contains(path, segment_key) {
            return None;
        }
        let depth = path.map_or(0, |p| p.depth) + 1;
        if depth > MAX_SEGMENT_DEPTH {
            return None;
        }
        let segment = configs.config(segment_key)?;
        let child = SegPath {
            key: &self.key,
            depth,
            parent: path,
        };
        let m = segment.evaluate_path(tiers, configs, Some(&child), false)?;
        Some(go_bool_value(m.value))
    }
}

/// Go `Value.BoolValue`: true only for a decoded boolean `true` (a `bool`
/// value, or a `json` or unknown-type value that is the JSON `true`).
fn go_bool_value(v: &StoredValue) -> bool {
    match &v.data {
        Some(ValueData::Bool(b)) => *b,
        Some(
            ValueData::Json(serde_json::Value::Bool(b))
            | ValueData::Other(serde_json::Value::Bool(b)),
        ) => *b,
        _ => false,
    }
}

/// Go `time.Now().UTC().UnixMilli()`.
fn now_millis() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => -i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

fn compile_rules(rules: Vec<Rule>) -> Box<[CompiledRule]> {
    rules
        .into_iter()
        .map(|rule| CompiledRule {
            criteria: rule
                .criteria
                .into_iter()
                .map(|c| CompiledCriterion {
                    matcher: Matcher::new(&c.operator, c.value_to_match.as_ref()),
                    property: compile_property(&c.property_name),
                })
                .collect(),
            value: rule.value,
        })
        .collect()
}

fn compile_property(name: &str) -> Property {
    if CURRENT_TIME_PROPERTIES.contains(&name) {
        return Property::CurrentTime;
    }
    let (context, key) = split_property(name);
    Property::Path {
        context: context.into(),
        key: key.into(),
    }
}

/// Go `hasTargetingRules`: some criterion is not `ALWAYS_TRUE`.
fn has_targeting(rules: &[Rule]) -> bool {
    rules
        .iter()
        .any(|r| r.criteria.iter().any(|c| c.operator != "ALWAYS_TRUE"))
}

#[cfg(test)]
mod tests;
