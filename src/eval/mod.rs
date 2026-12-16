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
//! Not here yet (milestone 3b): segment resolution for `IN_SEG` /
//! `NOT_IN_SEG` (a segment reads as missing until then) and weighted
//! values (returned unresolved until then).

pub(crate) mod operators;
pub(crate) mod regex_go;
pub(crate) mod rfc3339;
pub(crate) mod semver;

use std::cell::Cell;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{ConfigResponse, ConfigType, Rule, StoredValue, ValueType};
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
    /// A weighted value picked a variant (milestone 3b).
    #[allow(dead_code)]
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
    pub(crate) reason: EvalReason,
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
    /// replaces whole named contexts of the older ones). `None` when no
    /// rule matched.
    pub(crate) fn evaluate<'a>(&'a self, tiers: &[&Contexts]) -> Option<EvalMatch<'a>> {
        self.evaluate_rules(&self.env_rules, tiers)
            .or_else(|| self.evaluate_rules(&self.default_rules, tiers))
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

    fn evaluate_rules<'a>(
        &'a self,
        rules: &'a [CompiledRule],
        tiers: &[&Contexts],
    ) -> Option<EvalMatch<'a>> {
        let (rule_index, rule) = rules
            .iter()
            .enumerate()
            .find(|(_, rule)| rule.criteria.iter().all(|c| criterion_matches(c, tiers)))?;
        // TODO(milestone 3b): resolve a weighted value here (SPLIT).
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
            reason,
        })
    }
}

fn criterion_matches(c: &CompiledCriterion, tiers: &[&Contexts]) -> bool {
    match &c.property {
        Property::CurrentTime => {
            let now = ContextValue::Int(now_millis());
            c.matcher.matches(Some(&now), missing_segment)
        }
        Property::Path { context, key } => c
            .matcher
            .matches(lookup(tiers, context, key), missing_segment),
    }
}

thread_local! {
    /// Set when an evaluation on this thread reached `IN_SEG` /
    /// `NOT_IN_SEG`, so the conformance seam can report the case as
    /// unsupported instead of passing it on the stub's answer.
    static SEGMENT_REACHED: Cell<bool> = const { Cell::new(false) };
}

/// Segments resolve in milestone 3b; until then a segment reads as missing
/// (`IN_SEG` false, `NOT_IN_SEG` true) and the reach is recorded.
fn missing_segment(_key: &str) -> Option<bool> {
    SEGMENT_REACHED.with(|r| r.set(true));
    None
}

/// Whether an evaluation on this thread reached a segment criterion since
/// the last call. Removed in milestone 3b.
pub(crate) fn take_segment_reached() -> bool {
    SEGMENT_REACHED.with(|r| r.replace(false))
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
