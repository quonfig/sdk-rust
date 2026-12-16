//! Evaluation contexts (plan section 5.5), ported from `sdk-go/context.go`.
//!
//! A [`Contexts`] holds named contexts (`user`, `team`, `device`, ...), each
//! a map of property names to [`ContextValue`]s. Rules name a property as
//! `context.key`, split at the first dot; a name with no dot reads the
//! unnamed `""` context.
//!
//! Merging replaces whole named contexts: a newer tier that names `user`
//! drops every `user` property of the older tier, and names the newer tier
//! does not mention survive. Evaluation reads the tiers through a layered
//! lookup and never builds the merged set on the read path (Go's
//! `layeredContext`).

use std::collections::HashMap;
use std::sync::Arc;

/// A context property value.
///
/// `Null` is a present property whose value is null: `IS_PRESENT` is false
/// for it, the string operators read it as `""` and `PROP_IS_ONE_OF` never
/// matches it. A `List` may mix element types, like a JSON array.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum ContextValue {
    /// A null value.
    Null,
    /// A string.
    String(String),
    /// A 64-bit integer.
    Int(i64),
    /// A 64-bit float.
    Double(f64),
    /// A boolean.
    Bool(bool),
    /// A list of values.
    List(Vec<ContextValue>),
}

impl From<&str> for ContextValue {
    fn from(v: &str) -> Self {
        Self::String(v.to_owned())
    }
}

impl From<String> for ContextValue {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

impl From<&String> for ContextValue {
    fn from(v: &String) -> Self {
        Self::String(v.clone())
    }
}

impl From<i64> for ContextValue {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<i32> for ContextValue {
    fn from(v: i32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<f64> for ContextValue {
    fn from(v: f64) -> Self {
        Self::Double(v)
    }
}

impl From<bool> for ContextValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<Vec<String>> for ContextValue {
    fn from(v: Vec<String>) -> Self {
        Self::List(v.into_iter().map(Self::String).collect())
    }
}

impl From<Vec<&str>> for ContextValue {
    fn from(v: Vec<&str>) -> Self {
        Self::List(v.into_iter().map(Self::from).collect())
    }
}

impl From<Vec<ContextValue>> for ContextValue {
    fn from(v: Vec<ContextValue>) -> Self {
        Self::List(v)
    }
}

/// `None` is [`ContextValue::Null`].
impl<T: Into<ContextValue>> From<Option<T>> for ContextValue {
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}

/// The properties of one named context.
pub(crate) type Properties = HashMap<String, ContextValue>;

/// A set of named evaluation contexts.
///
/// ```
/// use quonfig::{ContextValue, Contexts};
///
/// let ctx = Contexts::new()
///     .with("user", [("key", "u1"), ("email", "a@b.c")])
///     .with("team", [("key", ContextValue::from(7))]);
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Contexts {
    // Each named context sits behind an Arc, so merging copies pointers,
    // not properties.
    named: HashMap<String, Arc<Properties>>,
}

impl Contexts {
    /// An empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds the named context `name` with `props`, replacing any context of
    /// that name already in the set.
    pub fn with<K, V>(
        mut self,
        name: impl Into<String>,
        props: impl IntoIterator<Item = (K, V)>,
    ) -> Self
    where
        K: Into<String>,
        V: Into<ContextValue>,
    {
        let props: Properties = props
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self.named.insert(name.into(), Arc::new(props));
        self
    }

    /// This set with `newer` merged over it: each named context in `newer`
    /// replaces the whole context of that name here; the others are kept.
    pub fn merge(&self, newer: &Contexts) -> Contexts {
        let mut merged = self.clone();
        for (name, props) in &newer.named {
            merged.named.insert(name.clone(), Arc::clone(props));
        }
        merged
    }

    /// Whether the set holds no named contexts.
    pub fn is_empty(&self) -> bool {
        self.named.is_empty()
    }

    /// Every named context in the set, in no particular order.
    pub(crate) fn iter_named(&self) -> impl Iterator<Item = (&String, &Arc<Properties>)> {
        self.named.iter()
    }

    /// Whether the set has a named context `name`.
    pub(crate) fn has_named(&self, name: &str) -> bool {
        self.named.contains_key(name)
    }

    /// The properties of the named context `name`, if the set has it.
    pub(crate) fn named(&self, name: &str) -> Option<&Properties> {
        self.named.get(name).map(|p| &**p)
    }
}

/// Looks up `context.key` across `tiers`, oldest first, exactly as the
/// merge of all tiers would answer it: the newest tier that has the named
/// context decides, even when that context lacks the key (Go
/// `layeredContext.GetContextValue`). `None` means the property is absent;
/// a present null is `Some(&ContextValue::Null)`.
pub(crate) fn lookup<'a>(
    tiers: &[&'a Contexts],
    context: &str,
    key: &str,
) -> Option<&'a ContextValue> {
    tiers
        .iter()
        .rev()
        .find_map(|t| t.named(context))
        .and_then(|props| props.get(key))
}

/// Splits a property name at its first dot into (context, key); a name with
/// no dot is in the unnamed `""` context (Go `splitAtFirstDot`).
pub(crate) fn split_property(name: &str) -> (&str, &str) {
    match name.find('.') {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => ("", name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn property_names_split_at_the_first_dot() {
        assert_eq!(split_property("user.email"), ("user", "email"));
        assert_eq!(split_property("a.b.c"), ("a", "b.c"));
        assert_eq!(split_property("plain"), ("", "plain"));
        assert_eq!(split_property(".x"), ("", "x"));
        assert_eq!(split_property("x."), ("x", ""));
    }

    /// Port of `context_merge_rule_test.go`: a newer named context replaces
    /// the older one whole; names it does not mention survive.
    #[test]
    fn merge_replaces_whole_named_contexts() {
        let global = Contexts::new()
            .with("user", [("email", "a@b.c"), ("plan", "free")])
            .with("org", [("key", "acme")]);
        let local = Contexts::new().with("user", [("plan", "pro")]);
        let merged = global.merge(&local);

        let props = merged.named("user").unwrap();
        assert_eq!(props.get("plan"), Some(&"pro".into()));
        assert_eq!(
            props.get("email"),
            None,
            "the older user context is dropped"
        );
        assert_eq!(
            merged.named("org").unwrap().get("key"),
            Some(&"acme".into())
        );
        // The inputs are unchanged.
        assert_eq!(
            global.named("user").unwrap().get("plan"),
            Some(&"free".into())
        );
    }

    #[test]
    fn layered_lookup_equals_the_merged_lookup() {
        let global = Contexts::new()
            .with("user", [("email", "a@b.c"), ("plan", "free")])
            .with("org", [("key", "acme")]);
        let block = Contexts::new().with("device", [("os", "ios")]);
        let local = Contexts::new().with("user", [("plan", "pro")]);
        let tiers = [&global, &block, &local];
        let merged = global.merge(&block).merge(&local);

        for (ctx, key) in [
            ("user", "email"),
            ("user", "plan"),
            ("org", "key"),
            ("device", "os"),
            ("device", "missing"),
            ("nope", "x"),
        ] {
            assert_eq!(
                lookup(&tiers, ctx, key),
                lookup(&[&merged], ctx, key),
                "{ctx}.{key}"
            );
        }
        assert_eq!(lookup(&tiers, "user", "email"), None);
        assert_eq!(lookup(&[], "user", "email"), None);
    }

    #[test]
    fn a_null_property_is_present_and_null() {
        let ctx = Contexts::new().with("user", [("id", ContextValue::Null)]);
        assert_eq!(lookup(&[&ctx], "user", "id"), Some(&ContextValue::Null));
        assert_eq!(lookup(&[&ctx], "user", "other"), None);
    }

    #[test]
    fn from_impls() {
        assert_eq!(ContextValue::from(7i32), ContextValue::Int(7));
        assert_eq!(ContextValue::from(None::<&str>), ContextValue::Null);
        assert_eq!(ContextValue::from(Some(1.5)), ContextValue::Double(1.5));
        assert_eq!(
            ContextValue::from(vec!["a", "b"]),
            ContextValue::List(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            ContextValue::from(vec!["a".to_owned()]),
            ContextValue::List(vec!["a".into()])
        );
    }
}
