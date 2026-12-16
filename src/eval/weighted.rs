//! Weighted values (plan section 6.7), ported from
//! `sdk-go/evalcore/weighted.go` and `sdk-go/evalcore/hashing.go`.
//!
//! With a `hashByPropertyName` the variant is picked deterministically:
//! MurmurHash3 x86_32 (seed 0) of `config_key + hash_input`, divided by
//! `u32::MAX`, walks the running sum of the weights. A missing or null
//! hash property hashes as `""`, so all such callers share one bucket per
//! flag, and the match reports it. With no hash property every evaluation
//! draws a fresh random fraction.

use crate::config::{StoredValue, WeightedValuesData};
use crate::context::{ContextValue, Contexts, lookup, split_property};
use crate::gofmt::{go_fmt_float, write_go_v_context};

/// A resolved weighted value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Resolved<'a> {
    pub(crate) value: &'a StoredValue,
    /// The 0-based index of the chosen variant.
    pub(crate) index: usize,
    /// The hash property was set but missing (or null) in the context, so
    /// `""` was hashed.
    pub(crate) hash_property_missing: bool,
}

/// Go `WeightedValueResolver.resolve`. `None` only for an empty list.
pub(crate) fn resolve<'a>(
    wv: &'a WeightedValuesData,
    config_key: &str,
    tiers: &[&Contexts],
) -> Option<Resolved<'a>> {
    let (fraction, hash_property_missing) = user_fraction(wv, config_key, tiers);
    let total: i64 = wv.weighted_values.iter().map(|e| e.weight).sum();
    let threshold = fraction * total as f64;
    let mut running = 0i64;
    for (index, entry) in wv.weighted_values.iter().enumerate() {
        running += entry.weight;
        if running as f64 >= threshold {
            return Some(Resolved {
                value: &entry.value,
                index,
                hash_property_missing,
            });
        }
    }
    // Go's fallback: the first value (not normally reached).
    wv.weighted_values.first().map(|e| Resolved {
        value: &e.value,
        index: 0,
        hash_property_missing,
    })
}

/// Go `getUserFraction`: where the caller falls in `[0, 1]`, and whether
/// the hash property was missing.
fn user_fraction(wv: &WeightedValuesData, config_key: &str, tiers: &[&Contexts]) -> (f64, bool) {
    if wv.hash_by_property_name.is_empty() {
        return (fastrand::f64(), false);
    }
    let (context, key) = split_property(&wv.hash_by_property_name);
    let value = lookup(tiers, context, key).filter(|v| !matches!(v, ContextValue::Null));
    let mut input = String::from(config_key);
    if let Some(v) = value {
        write_hash_input(&mut input, v);
    }
    (hash_zero_to_one(input.as_bytes()), value.is_none())
}

/// Go `hashInputString`: a whole float below 1e21 in magnitude renders as
/// plain decimal digits (`1234567`, not `%v`'s `1.234567e+06`); negative
/// zero is `0`; everything else is Go's `%v`.
pub(crate) fn write_hash_input(out: &mut String, v: &ContextValue) {
    match v {
        ContextValue::Double(f) if f.trunc() == *f && f.abs() < 1e21 => {
            if *f == 0.0 {
                out.push('0');
            } else {
                // Rust's shortest round-trip digits, never in exponent form,
                // are Go's FormatFloat(f, 'f', -1, 64).
                out.push_str(&f.to_string());
            }
        }
        ContextValue::Double(f) => out.push_str(&go_fmt_float(*f)),
        other => write_go_v_context(out, other),
    }
}

/// Go `HashZeroToOne`: the MurmurHash3 of `bytes` over `u32::MAX`.
pub(crate) fn hash_zero_to_one(bytes: &[u8]) -> f64 {
    f64::from(murmur3_32(bytes)) / f64::from(u32::MAX)
}

/// MurmurHash3 x86_32 with seed 0 (`github.com/spaolacci/murmur3`
/// `New32`).
pub(crate) fn murmur3_32(bytes: &[u8]) -> u32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    let mut h: u32 = 0;
    let mut blocks = bytes.chunks_exact(4);
    for block in &mut blocks {
        let mut k = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
        k = k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h ^= k;
        h = h.rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    let tail = blocks.remainder();
    if !tail.is_empty() {
        let mut k: u32 = 0;
        for (i, b) in tail.iter().enumerate() {
            k |= u32::from(*b) << (8 * i);
        }
        k = k.wrapping_mul(C1).rotate_left(15).wrapping_mul(C2);
        h ^= k;
    }
    // `bytes.len()` is truncated to 32 bits, as Go's uint32(length).
    h ^= bytes.len() as u32;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

#[cfg(test)]
mod tests;
