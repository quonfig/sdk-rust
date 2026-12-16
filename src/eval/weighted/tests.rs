//! Ports of `sdk-go/evalcore/weighted_test.go`,
//! `weighted_numeric_hash_test.go` and `weighted_missing_hash_test.go`,
//! plus hash vectors captured from sdk-go (spaolacci/murmur3 v1.1.0).

use super::*;
use crate::config::{ValueData, ValueType, WeightedValue};

fn string_variants(hash_by: &str, variants: &[(i64, &str)]) -> WeightedValuesData {
    WeightedValuesData {
        weighted_values: variants
            .iter()
            .map(|(w, s)| WeightedValue {
                weight: *w,
                value: StoredValue {
                    value_type: ValueType::String,
                    data: Some(ValueData::String((*s).to_owned())),
                    confidential: false,
                },
            })
            .collect(),
        hash_by_property_name: hash_by.to_owned(),
    }
}

fn int_variants(hash_by: &str, variants: &[(i64, i64)]) -> WeightedValuesData {
    WeightedValuesData {
        weighted_values: variants
            .iter()
            .map(|(w, i)| WeightedValue {
                weight: *w,
                value: StoredValue {
                    value_type: ValueType::Int,
                    data: Some(ValueData::Int(*i)),
                    confidential: false,
                },
            })
            .collect(),
        hash_by_property_name: hash_by.to_owned(),
    }
}

fn str_of(v: &StoredValue) -> &str {
    match &v.data {
        Some(ValueData::String(s)) => s,
        other => panic!("not a string: {other:?}"),
    }
}

fn user<V: Into<ContextValue>>(prop: &'static str, v: V) -> Contexts {
    Contexts::new().with("user", [(prop, v)])
}

/// `murmur3.New32()` sums and `HashZeroToOne` fractions printed by sdk-go
/// (`%.17g`, so the literals carry more digits than an f64 needs).
#[test]
#[allow(clippy::excessive_precision)]
fn murmur3_matches_go() {
    let vectors: &[(&str, u32, f64)] = &[
        ("", 0, 0.0),
        ("a", 1_009_084_850, 0.234_945_875_181_571_09),
        ("ab", 2_613_040_991, 0.608_396_015_970_128_6),
        ("abc", 3_017_643_002, 0.702_599_762_636_842_1),
        ("abcd", 1_139_631_978, 0.265_341_247_028_052_17),
        ("abcde", 3_902_511_862, 0.908_624_348_907_876_8),
        ("test-key-123", 1_694_296_592, 0.394_484_166_147_765_77),
        ("my-flag1234567", 3_737_438_733, 0.870_190_266_023_899_93),
        ("héllo", 3_164_577_896, 0.736_810_708_590_040_61),
        ("日本語", 2_779_017_879, 0.647_040_521_643_832_41),
        ("🎉x", 2_866_746_179, 0.667_466_358_204_247_93),
    ];
    for (s, sum, fraction) in vectors {
        assert_eq!(murmur3_32(s.as_bytes()), *sum, "{s:?}");
        assert_eq!(hash_zero_to_one(s.as_bytes()), *fraction, "{s:?}");
    }
}

/// ITD `tests/eval/telemetry.yaml`: murmur3("feature-flag.weighted" +
/// "3e9459d6") / MaxUint32 = 0.0051.
#[test]
#[allow(clippy::excessive_precision)]
fn itd_murmur3_vector() {
    let f = hash_zero_to_one(b"feature-flag.weighted3e9459d6");
    assert_eq!(f, 0.005_101_144_547_830_602_2);
    assert_eq!(format!("{f:.4}"), "0.0051");
}

#[test]
fn deterministic() {
    let wv = string_variants("user.key", &[(50, "control"), (50, "treatment")]);
    let ctx = user("key", "user-abc");
    let a = resolve(&wv, "my-flag", &[&ctx]).unwrap();
    let b = resolve(&wv, "my-flag", &[&ctx]).unwrap();
    assert_eq!(str_of(a.value), str_of(b.value));
    assert_eq!(a.index, b.index);
    assert!(!a.hash_property_missing);
}

#[test]
fn different_keys_see_both_variants() {
    let wv = string_variants("user.key", &[(50, "A"), (50, "B")]);
    let mut seen = std::collections::HashSet::new();
    for i in 0..100 {
        let ctx = user("key", ContextValue::Int(i));
        seen.insert(str_of(resolve(&wv, "test-flag", &[&ctx]).unwrap().value).to_owned());
    }
    assert!(seen.contains("A") && seen.contains("B"), "{seen:?}");
}

#[test]
fn uneven_weights() {
    let wv = string_variants("user.key", &[(90, "heavy"), (10, "light")]);
    let mut heavy = 0;
    for i in 0..1000 {
        let ctx = user("key", ContextValue::Int(i));
        if str_of(resolve(&wv, "test-flag", &[&ctx]).unwrap().value) == "heavy" {
            heavy += 1;
        }
    }
    assert!(heavy >= 800, "heavy {heavy}");
    assert!(1000 - heavy <= 200, "light {}", 1000 - heavy);
}

/// No hash property: a fresh random draw on every evaluation (Go seeds
/// its source; Rust uses the thread-local `fastrand`, so this asserts
/// that both variants are drawn rather than replaying a seed).
#[test]
fn no_hash_property_uses_random() {
    let wv = string_variants("", &[(50, "A"), (50, "B")]);
    let ctx = user("key", "same-user");
    let mut seen = std::collections::HashSet::new();
    for _ in 0..200 {
        let r = resolve(&wv, "my-flag", &[&ctx]).unwrap();
        assert!(!r.hash_property_missing);
        seen.insert(str_of(r.value).to_owned());
    }
    assert_eq!(seen.len(), 2, "{seen:?}");
}

#[test]
fn single_value() {
    let wv = string_variants("user.key", &[(100, "only")]);
    let ctx = user("key", "anyone");
    let r = resolve(&wv, "test", &[&ctx]).unwrap();
    assert_eq!((str_of(r.value), r.index), ("only", 0));
}

#[test]
fn empty_list_resolves_to_nothing() {
    let wv = string_variants("user.key", &[]);
    assert!(resolve(&wv, "test", &[]).is_none());
}

#[test]
fn hash_property_not_in_context() {
    let wv = string_variants("user.key", &[(50, "A"), (50, "B")]);
    let ctx = user("email", "test@example.com");
    let r = resolve(&wv, "test", &[&ctx]).unwrap();
    assert!(matches!(str_of(r.value), "A" | "B"));
    assert!(r.hash_property_missing);
}

#[test]
fn hash_zero_to_one_distribution() {
    let mut buckets = [0usize; 10];
    for i in 0..10_000 {
        let f = hash_zero_to_one(i.to_string().as_bytes());
        assert!((0.0..1.0).contains(&f), "{f}");
        buckets[((f * 10.0) as usize).min(9)] += 1;
    }
    for (i, n) in buckets.iter().enumerate() {
        assert!((700..=1300).contains(n), "bucket {i}: {n}");
    }
}

/// `TestWeightedValueResolver_NumericHashInputIsPlainDigits`, plus the
/// edges printed by sdk-go's `hashInputString`.
#[test]
fn numeric_hash_input_is_plain_digits() {
    let cases: &[(ContextValue, &str)] = &[
        (ContextValue::Double(1_234_567.0), "1234567"),
        (ContextValue::Double(2_515_151.0), "2515151"),
        (ContextValue::Double(1e6), "1000000"),
        (ContextValue::Double(1e15), "1000000000000000"),
        (ContextValue::Double(-2_000_000.0), "-2000000"),
        (ContextValue::Double(-0.0), "0"),
        (ContextValue::Double(2_097_152.0), "2097152"),
        (ContextValue::Int(1_234_567), "1234567"),
        (ContextValue::Double(42.0), "42"),
        (ContextValue::Double(1.5), "1.5"),
        (ContextValue::String("1234567".into()), "1234567"),
        (ContextValue::Bool(true), "true"),
        // sdk-go hashInputString outputs.
        (ContextValue::Double(2f64.powi(60)), "1152921504606847000"),
        (ContextValue::Double(1e20), "100000000000000000000"),
        (
            ContextValue::Double(9.999_999_999_999_999e20),
            "999999999999999900000",
        ),
        (ContextValue::Double(1e21), "1e+21"),
        (
            ContextValue::Double(1.234_567_890_123_456_9e23),
            "1.2345678901234569e+23",
        ),
        (ContextValue::Double(0.1), "0.1"),
        (ContextValue::Double(1e-7), "1e-07"),
        (ContextValue::Double(f64::INFINITY), "+Inf"),
        (ContextValue::Double(f64::NAN), "NaN"),
    ];
    let wv = string_variants("user.id", &[(50, "A"), (50, "B")]);
    for (v, want) in cases {
        let mut got = String::new();
        write_hash_input(&mut got, v);
        assert_eq!(got, *want, "{v:?}");
        let ctx = user("id", v.clone());
        let (fraction, missing) = user_fraction(&wv, "my-flag", &[&ctx]);
        assert_eq!(
            fraction,
            hash_zero_to_one(format!("my-flag{want}").as_bytes()),
            "{v:?}"
        );
        assert!(!missing);
    }
}

/// The ITD `feature-flag.weighted` fixture: variants 1 (1%), 3 (2%) and
/// 2 (97%) hashed on `user.tracking_id`.
fn fixture_weighted() -> WeightedValuesData {
    int_variants("user.tracking_id", &[(1000, 1), (2000, 3), (97000, 2)])
}

/// The contexts in which `user.tracking_id` is missing: no context, the
/// named context absent, the property absent, or the value null.
fn missing_shapes() -> Vec<(&'static str, Vec<Contexts>)> {
    vec![
        ("no context", vec![]),
        ("empty context set", vec![Contexts::new()]),
        (
            "named context missing",
            vec![Contexts::new().with("device", [("tracking_id", "d-1")])],
        ),
        ("property missing", vec![user("email", "a@b.test")]),
        ("value null", vec![user("tracking_id", ContextValue::Null)]),
    ]
}

/// `TestWeightedValueResolver_MissingHashesLikeEmpty` (qfg-9dxb.8).
#[test]
fn missing_hashes_like_empty() {
    let wv = fixture_weighted();
    let present = user("tracking_id", "");
    let r = resolve(&wv, "feature-flag.weighted", &[&present]).unwrap();
    assert_eq!(r.index, 2);
    assert_eq!(r.value.data, Some(ValueData::Int(2)));
    assert!(!r.hash_property_missing);
    for (name, tiers) in missing_shapes() {
        let refs: Vec<&Contexts> = tiers.iter().collect();
        for _ in 0..50 {
            let r = resolve(&wv, "feature-flag.weighted", &refs).unwrap();
            assert_eq!(r.index, 2, "{name}");
            assert_eq!(r.value.data, Some(ValueData::Int(2)), "{name}");
            assert!(r.hash_property_missing, "{name}");
        }
    }
}

/// `TestWeightedValueResolver_MissingNeverServesZeroWeightFirstVariant`.
#[test]
fn missing_never_serves_zero_weight_first_variant() {
    let wv = string_variants("user.id", &[(0, "zero"), (50, "a"), (50, "b")]);
    for k in 0..200 {
        let key = format!("zero-weight.{k}");
        for (name, tiers) in missing_shapes() {
            let refs: Vec<&Contexts> = tiers.iter().collect();
            let r = resolve(&wv, &key, &refs).unwrap();
            assert!(
                r.index != 0 && str_of(r.value) != "zero",
                "{key} / {name}: served the zero-weight variant"
            );
        }
    }
}

/// `weighted_concurrency_test.go`: the resolver is shared by every thread;
/// concurrent no-hash draws never panic and stay in range.
#[test]
fn concurrent_random_draws() {
    let wv = std::sync::Arc::new(string_variants("", &[(50, "A"), (50, "B")]));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let wv = std::sync::Arc::clone(&wv);
            std::thread::spawn(move || {
                for _ in 0..1000 {
                    let r = resolve(&wv, "k", &[]).unwrap();
                    assert!(r.index < 2);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}
