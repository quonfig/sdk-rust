//! Context fingerprints for the pre-queue context dedupe, ported from
//! `sdk-go/internal/telemetry/context_fingerprint.go`.
//!
//! Recording a context into the shape and example aggregators is a no-op
//! when they already hold everything it would add. A fingerprint captures
//! exactly what the aggregators read from a context: every context name,
//! every field name and its value kind, and (only when example contexts are
//! collected) the values of `key` and `trackingId`. Two contexts with the
//! same fingerprint change the aggregators the same way, so once one has
//! been recorded the other can be skipped until the next flush. The
//! fingerprint is order-independent (a sum over contexts and fields), as
//! the aggregators are.
//!
//! Two independent 64-bit hashes with random seeds make an accidental
//! collision negligible. Nothing here allocates: the getters compute a
//! fingerprint on every read with context telemetry on.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use crate::context::{ContextValue, Contexts};

/// What the aggregators would see of a context set. Never constructed for
/// a set that holds a kind the fingerprint does not cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Fingerprint(u64, u64);

const NULL: u64 = 1;
const STRING: u64 = 2;
const BOOL: u64 = 3;
const INT: u64 = 4;
const DOUBLE: u64 = 5;
const LIST: u64 = 6;

const MUL_TYPE: u64 = 0x9e37_79b9_7f4a_7c15;
const MUL_VALUE: u64 = 0xc2b2_ae3d_27d4_eb4f;
const MUL_COUNT: u64 = 0x1656_67b1_9e37_79f9;

/// splitmix64's finalizer.
fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

/// The two seeded hashers of one client.
#[derive(Debug, Default)]
pub(crate) struct Seeds {
    a: RandomState,
    b: RandomState,
}

impl Seeds {
    /// The fingerprint of `tiers` merged oldest to newest, read in place:
    /// a named context in a newer tier replaces the one of that name in an
    /// older tier. `None` when the merged set is empty (never recorded) or
    /// holds a kind the fingerprint does not cover (always recorded).
    pub(crate) fn fingerprint(
        &self,
        tiers: &[&Contexts],
        with_identity: bool,
    ) -> (Option<Fingerprint>, bool) {
        let (mut a, mut b) = (0u64, 0u64);
        let mut contexts = 0;
        for (i, tier) in tiers.iter().enumerate() {
            for (name, props) in tier.iter_named() {
                if tiers[i + 1..].iter().any(|newer| newer.has_named(name)) {
                    continue;
                }
                contexts += 1;
                let (mut fa, mut fb, mut fields) = (0u64, 0u64, 0u64);
                for (field, value) in props.iter() {
                    let identity = with_identity && (field == "key" || field == "trackingId");
                    let (code, va, vb) = match value {
                        ContextValue::Null => (NULL, 0, 0),
                        ContextValue::String(s) if identity => (
                            STRING,
                            self.a.hash_one(s.as_str()),
                            self.b.hash_one(s.as_str()),
                        ),
                        ContextValue::String(_) => (STRING, 0, 0),
                        ContextValue::Bool(v) => (BOOL, u64::from(*v), u64::from(*v)),
                        ContextValue::Int(v) => (INT, *v as u64, *v as u64),
                        ContextValue::Double(v) => (DOUBLE, v.to_bits(), v.to_bits()),
                        // A list's elements are not part of the shape, but a
                        // list identity value would be: not covered.
                        ContextValue::List(_) if identity => return (None, false),
                        ContextValue::List(_) => (LIST, 0, 0),
                    };
                    let (va, vb) = if identity { (va, vb) } else { (0, 0) };
                    let name_a = self.a.hash_one(field.as_str());
                    let name_b = self.b.hash_one(field.as_str());
                    fa = fa.wrapping_add(mix(name_a
                        .wrapping_add(code.wrapping_mul(MUL_TYPE))
                        .wrapping_add(mix(va).wrapping_mul(MUL_VALUE))));
                    fb = fb.wrapping_add(mix(name_b
                        .wrapping_add(code.wrapping_mul(MUL_TYPE))
                        .wrapping_add(mix(vb ^ MUL_COUNT).wrapping_mul(MUL_VALUE))));
                    fields += 1;
                }
                let count = (fields + 1).wrapping_mul(MUL_COUNT);
                a = a.wrapping_add(mix(self.a.hash_one(name.as_str())
                    ^ fa.rotate_left(31)
                    ^ count));
                b = b.wrapping_add(mix(self.b.hash_one(name.as_str())
                    ^ fb.rotate_left(29)
                    ^ count));
            }
        }
        if contexts == 0 {
            return (None, true);
        }
        (Some(Fingerprint(a, b)), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ContextValue as V;

    fn fp(seeds: &Seeds, tiers: &[&Contexts], identity: bool) -> Option<Fingerprint> {
        seeds.fingerprint(tiers, identity).0
    }

    #[test]
    fn the_fingerprint_of_the_layers_is_the_fingerprint_of_the_merge() {
        let seeds = Seeds::default();
        let global = Contexts::new()
            .with("user", [("key", V::from("g")), ("plan", "free".into())])
            .with("org", [("key", "acme")]);
        let bound = Contexts::new().with("device", [("os", "ios")]);
        let call = Contexts::new().with("user", [("key", V::from("c")), ("age", 3.into())]);
        let merged = global.merge(&bound).merge(&call);
        for identity in [false, true] {
            assert_eq!(
                fp(&seeds, &[&global, &bound, &call], identity),
                fp(&seeds, &[&merged], identity)
            );
        }
    }

    #[test]
    fn identity_values_count_only_with_examples() {
        let seeds = Seeds::default();
        let u1 = Contexts::new().with("user", [("key", "u1"), ("name", "a")]);
        let u2 = Contexts::new().with("user", [("key", "u2"), ("name", "b")]);
        assert_eq!(fp(&seeds, &[&u1], false), fp(&seeds, &[&u2], false));
        assert_ne!(fp(&seeds, &[&u1], true), fp(&seeds, &[&u2], true));
        // A non-identity value never counts, only its kind.
        let n1 = Contexts::new().with("user", [("key", "u1"), ("name", "zzz")]);
        assert_eq!(fp(&seeds, &[&u1], true), fp(&seeds, &[&n1], true));
        let retyped = Contexts::new().with("user", [("key", V::from("u1")), ("name", 1.into())]);
        assert_ne!(fp(&seeds, &[&u1], true), fp(&seeds, &[&retyped], true));
    }

    #[test]
    fn empty_and_uncovered_sets() {
        let seeds = Seeds::default();
        assert_eq!(seeds.fingerprint(&[], true), (None, true));
        assert_eq!(seeds.fingerprint(&[&Contexts::new()], true), (None, true));
        let list_key = Contexts::new().with("user", [("key", vec!["a", "b"])]);
        assert_eq!(seeds.fingerprint(&[&list_key], true), (None, false));
        assert!(fp(&seeds, &[&list_key], false).is_some());
        // A named context with no fields is still a context.
        let bare = Contexts::new().with("user", Vec::<(String, V)>::new());
        assert!(fp(&seeds, &[&bare], true).is_some());
    }
}
