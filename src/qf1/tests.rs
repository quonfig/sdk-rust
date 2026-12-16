//! Ported from `sdk-go/internal/qf1/qf1_test.go`. The known-answer vectors
//! are ITD's `tests/secrets/qf1-vectors.json` (TEST KEYS ONLY, every key
//! derived from a public label); nothing key-shaped is committed here.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use serde_json::Value;
use x25519_dalek::{PublicKey, StaticSecret};

use super::*;
use crate::testitd::itd_path;
use crate::testlog;

fn vectors() -> &'static Value {
    static V: OnceLock<Value> = OnceLock::new();
    V.get_or_init(|| {
        let path = itd_path(&["tests", "secrets", "qf1-vectors.json"]);
        let text = std::fs::read_to_string(&path).expect("read qf1 vectors");
        serde_json::from_str(&text).expect("parse qf1 vectors")
    })
}

fn arr(v: &Value, k: &str) -> Vec<Value> {
    v[k].as_array().cloned().unwrap_or_default()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "odd hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn arr32(b: &[u8]) -> [u8; 32] {
    b.try_into().expect("32 bytes")
}

fn env_map(v: &Value) -> HashMap<String, String> {
    v.as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
        .collect()
}

fn map_lookup(env: HashMap<String, String>) -> EnvLookup {
    Arc::new(move |name| env.get(name).cloned())
}

/// A lookup that records every variable name it is asked for.
fn recording_lookup(env: HashMap<String, String>) -> (EnvLookup, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let a = Arc::clone(&asked);
    let f: EnvLookup = Arc::new(move |name: &str| {
        lock(&a).push(name.to_owned());
        env.get(name).cloned()
    });
    (f, asked)
}

/// Every 12-character window of a private entry body (and the body).
fn entry_windows(body: &str) -> Vec<String> {
    let mut out = vec![body.to_owned()];
    for i in 0..body.len().saturating_sub(11) {
        if let Some(w) = body.get(i..i + 12) {
            out.push(w.to_owned());
        }
    }
    out
}

/// Every window of 4 to 6 bytes of `b` in hex (both cases), base64 (all
/// four forms) and Rust's `{:?}` decimal form.
fn byte_windows(b: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for n in 4..=6 {
        for i in 0..b.len().saturating_sub(n - 1) {
            let w = &b[i..i + n];
            let h = hex(w);
            out.push(h.to_uppercase());
            out.push(h);
            out.push(STANDARD.encode(w));
            out.push(STANDARD_NO_PAD.encode(w));
            out.push(URL_SAFE.encode(w));
            out.push(URL_SAFE_NO_PAD.encode(w));
            out.push(format!("{w:?}").trim_matches(['[', ']']).to_owned());
        }
    }
    out
}

fn encodings(b: &[u8]) -> Vec<String> {
    if b.is_empty() {
        return Vec::new();
    }
    vec![
        String::from_utf8_lossy(b).into_owned(),
        hex(b),
        hex(b).to_uppercase(),
        STANDARD.encode(b),
        STANDARD_NO_PAD.encode(b),
        URL_SAFE.encode(b),
        URL_SAFE_NO_PAD.encode(b),
        format!("{b:?}"),
    ]
}

/// Every string an error must never contain for `env`.
fn secret_fragments(env: &HashMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    for val in env.values() {
        for piece in val.split(',') {
            if let Some(body) = env_trim(piece).strip_prefix("qf1-priv-") {
                if body.len() >= 12 {
                    out.extend(entry_windows(body));
                }
            }
        }
    }
    for ks in arr(vectors(), "keysets") {
        for k in arr(&ks, "keys") {
            out.extend(entry_windows(
                s(&k, "privateKeyEntry").trim_start_matches("qf1-priv-"),
            ));
            out.extend(byte_windows(&unhex(s(&k, "privateKeyHex"))));
        }
    }
    out
}

fn assert_no_leak(err: &Qf1Error, forbidden: &[String]) {
    let texts = [err.to_string(), format!("{err:?}"), format!("{err:#?}")];
    for text in &texts {
        for f in forbidden {
            assert!(
                f.is_empty() || !text.contains(f.as_str()),
                "error text leaks {f:?}: {text}"
            );
        }
    }
}

#[test]
fn rfc7748_x25519() {
    let r = &vectors()["rfcChecks"]["rfc7748_6_1"];
    let alice = StaticSecret::from(arr32(&unhex(s(r, "alicePrivateHex"))));
    assert_eq!(
        hex(PublicKey::from(&alice).as_bytes()),
        s(r, "alicePublicHex")
    );
    let bob = PublicKey::from(arr32(&unhex(s(r, "bobPublicHex"))));
    assert_eq!(
        hex(alice.diffie_hellman(&bob).as_bytes()),
        s(r, "sharedSecretHex")
    );
}

#[test]
fn rfc5869_hkdf() {
    let r = &vectors()["rfcChecks"]["rfc5869_A_1"];
    let prk = hkdf_extract(&unhex(s(r, "saltHex")), &unhex(s(r, "ikmHex")));
    assert_eq!(hex(&prk), s(r, "prkHex"));
    let hk = Hkdf::<Sha256>::new(Some(&unhex(s(r, "saltHex"))), &unhex(s(r, "ikmHex")));
    let mut okm = vec![0u8; usize::try_from(r["length"].as_u64().unwrap()).unwrap()];
    hk.expand(&unhex(s(r, "infoHex")), &mut okm).unwrap();
    assert_eq!(hex(&okm), s(r, "okmHex"));
}

#[test]
fn constants() {
    let c = &vectors()["constants"];
    assert_eq!(HKDF_INFO, s(c, "hkdfInfoAscii").as_bytes());
    assert_eq!(hex(HKDF_INFO), s(c, "hkdfInfoHex"));
    assert_eq!(OKM_LENGTH as u64, c["okmLength"].as_u64().unwrap());
}

/// Every keyset's envValue parses to the vectors' public keys and
/// fingerprints.
#[test]
fn vector_keysets() {
    let keysets = arr(vectors(), "keysets");
    assert!(!keysets.is_empty());
    for ks in keysets {
        let name = s(&ks, "name");
        let parsed = parse_keyset(name, Some(s(&ks, "envValue"))).expect(name);
        let mut want = Vec::new();
        for k in arr(&ks, "keys") {
            let fp = s(&k, "fingerprint").to_owned();
            let held = parsed.keys.get(&fp).expect("fingerprint derived");
            assert_eq!(hex(&held.public), s(&k, "publicKeyHex"));
            let raw = parse_private_key_entry(s(&k, "privateKeyEntry")).expect("entry");
            assert_eq!(hex(&raw[..]), s(&k, "privateKeyHex"));
            want.push(fp);
        }
        want.sort();
        assert_eq!(parsed.fingerprints(), want, "{name}");
    }
}

/// Every intermediate of every positive case.
#[test]
fn positive_derivation() {
    for c in arr(vectors(), "positive") {
        let name = s(&c, "name");
        let eph = unhex(s(&c, "ephemeralPublicKeyHex"));
        let pub_r = unhex(s(&c, "recipientPublicKeyHex"));
        let eph_priv = StaticSecret::from(arr32(&unhex(s(&c, "ephemeralPrivateKeyHex"))));
        let shared = eph_priv.diffie_hellman(&PublicKey::from(arr32(&pub_r)));
        assert_eq!(hex(shared.as_bytes()), s(&c, "sharedSecretHex"), "{name}");
        assert_eq!(hex(&hkdf_salt(&eph, &pub_r)), s(&c, "hkdfSaltHex"));
        assert_eq!(hex(HKDF_INFO), s(&c, "hkdfInfoHex"));
        let prk = hkdf_extract(&hkdf_salt(&eph, &pub_r), shared.as_bytes());
        assert_eq!(hex(&prk), s(&c, "prkHex"), "{name}");
        let okm = derive_okm(shared.as_bytes(), &eph, &pub_r);
        assert_eq!(hex(&okm[..]), s(&c, "okmHex"), "{name}");
        assert_eq!(hex(&okm[..32]), s(&c, "aesKeyHex"));
        assert_eq!(hex(&okm[32..]), s(&c, "nonceHex"));
        let ct = parse(s(&c, "ciphertext")).expect(name);
        assert_eq!(ct.keyset, s(&c, "keyset"));
        assert_eq!(ct.fingerprint, s(&c, "fingerprint"));
        assert_eq!(ct.aad, s(&c, "aadAscii"));
        assert_eq!(hex(ct.aad.as_bytes()), s(&c, "aadHex"));
        assert_eq!(ct.ephemeral.to_vec(), eph);
        assert_eq!(hex(&ct.sealed), s(&c, "ciphertextAndTagHex"));
        let mut blob = ct.ephemeral.to_vec();
        blob.extend_from_slice(&ct.sealed);
        assert_eq!(hex(&blob), s(&c, "blobHex"));
    }
}

#[test]
fn positive_decrypt() {
    let v = vectors();
    let positive = arr(v, "positive");
    assert!(!positive.is_empty());
    let r = Reader::new(map_lookup(env_map(&v["positiveEnv"])));
    for c in positive {
        let got = r
            .decrypt(s(&c, "ciphertext"))
            .unwrap_or_else(|e| panic!("{}: {e}", s(&c, "name")));
        assert_eq!(got, s(&c, "plaintext"));
        assert_eq!(hex(got.as_bytes()), s(&c, "plaintextHex"));
    }
}

/// Spec 5.6's `short-ascii` vector is among the positives.
#[test]
fn spec_short_ascii_vector_is_present() {
    assert!(
        arr(vectors(), "positive")
            .iter()
            .any(|c| s(c, "name") == "short-ascii")
    );
}

#[test]
fn decrypt_only() {
    let cases = arr(vectors(), "decryptOnly");
    assert!(!cases.is_empty());
    for c in cases {
        let got = Reader::new(map_lookup(env_map(&c["env"])))
            .decrypt(s(&c, "ciphertext"))
            .unwrap_or_else(|e| panic!("{}: {e}", s(&c, "name")));
        assert_eq!(got, s(&c, "plaintext"), "{}", s(&c, "name"));
        assert_eq!(hex(got.as_bytes()), s(&c, "plaintextHex"));
    }
}

/// The exact error class for every negative vector under the spec's reader
/// order. The mustReject ones are authentic except for the rule they test,
/// so a reader missing that rule decrypts them.
#[test]
fn negative() {
    let cases = arr(vectors(), "negative");
    assert!(!cases.is_empty());
    for c in cases {
        let name = s(&c, "name");
        let want = s(&c, "expectedError");
        let env = env_map(&c["env"]);
        let (lookup, asked) = recording_lookup(env.clone());
        let err = match Reader::new(lookup).decrypt(s(&c, "ciphertext")) {
            Ok(_) => panic!(
                "{name}: decrypted, want {want} (mustReject={})",
                c["mustReject"]
            ),
            Err(e) => e,
        };
        assert_eq!(err.class.as_str(), want, "{name}: {err}");
        assert!(
            err.to_string().starts_with(&format!("qf1 {want}: ")),
            "{name}: {err}"
        );
        let asked = lock(&asked).clone();
        match err.class {
            Qf1ErrorClass::Malformed
            | Qf1ErrorClass::UnsupportedVersion
            | Qf1ErrorClass::InvalidKeysetName => {
                assert!(asked.is_empty(), "{name}: read env {asked:?}");
            }
            _ => {
                let ct = parse(s(&c, "ciphertext")).expect(name);
                assert!(
                    asked.iter().all(|n| *n == ct.keyset),
                    "{name}: read env {asked:?}, only {} allowed",
                    ct.keyset
                );
            }
        }
        let mut forbidden = secret_fragments(&env);
        let text = s(&c, "ciphertext");
        if let Some(idx) = text.rfind(':') {
            if let Some(tail) = text.get(idx + 1..idx + 21) {
                forbidden.push(tail.to_owned());
            }
        }
        assert_no_leak(&err, &forbidden);
    }
}

/// Guards against a vectors file (or loader) that silently drops the
/// accepting negative cases.
#[test]
fn must_reject_count() {
    let n = arr(vectors(), "negative")
        .iter()
        .filter(|c| c["mustReject"] == true)
        .count();
    assert!(n >= 30, "only {n} mustReject vectors");
}

#[test]
fn key_entry_cases() {
    let mut ran = 0;
    for c in arr(vectors(), "keyEntryCases") {
        let name = s(&c, "name");
        let want_err = s(&c, "expectedError");
        match s(&c, "kind") {
            "privateKeyEntry" => {
                ran += 1;
                let got = parse_private_key_entry(s(&c, "input"));
                if !want_err.is_empty() {
                    assert_eq!(want_err, "invalid_key_entry", "{name}");
                    assert!(got.is_none(), "{name}: accepted, want {want_err}");
                    continue;
                }
                let got = got.unwrap_or_else(|| panic!("{name}: refused"));
                assert_eq!(Some(hex(&got[..]).as_str()), c["expectedHex"].as_str());
            }
            "envValue" => {
                ran += 1;
                let keyset = s(&c, "keyset");
                let got = parse_keyset(keyset, Some(s(&c, "input")));
                if !want_err.is_empty() {
                    let err = got.err().unwrap_or_else(|| panic!("{name}: accepted"));
                    assert_eq!(err.class.as_str(), want_err, "{name}: {err}");
                    assert!(err.to_string().contains(keyset), "{name}: {err}");
                    let env = HashMap::from([(keyset.to_owned(), s(&c, "input").to_owned())]);
                    assert_no_leak(&err, &secret_fragments(&env));
                    continue;
                }
                let ks = got.unwrap_or_else(|e| panic!("{name}: {e}"));
                let mut want: Vec<String> = arr(&c, "expectedFingerprints")
                    .iter()
                    .map(|f| f.as_str().unwrap().to_owned())
                    .collect();
                want.sort();
                assert_eq!(ks.fingerprints(), want, "{name}");
                let want_skipped: Vec<SkippedEntry> = arr(&c, "expectedSkipped")
                    .iter()
                    .map(|e| SkippedEntry {
                        position: usize::try_from(e["position"].as_u64().unwrap()).unwrap(),
                        version: s(e, "version").to_owned(),
                    })
                    .collect();
                assert_eq!(ks.skipped(), want_skipped.as_slice(), "{name}");
            }
            // A reader never parses public key entries; writers own these.
            "publicKeyEntry" => {}
            other => panic!("unknown keyEntryCases kind {other:?}"),
        }
    }
    assert!(ran >= 15, "only {ran} reader key-entry cases ran");
}

/// Spec 6.2 step 1 (unset), which the envValue cases cannot express.
#[test]
fn unset_keyset_is_missing() {
    let err = parse_keyset("QUONFIG_KEYSET_X", None).unwrap_err();
    assert_eq!(err.class, Qf1ErrorClass::KeysetMissing);
    assert!(err.to_string().contains("QUONFIG_KEYSET_X"));
}

/// A set variable that holds no non-empty entries is keyset_missing.
#[test]
fn empty_keyset_is_missing() {
    for value in ["", " ", ",", " , \t,\r\n"] {
        let err = parse_keyset("QUONFIG_KEYSET_X", Some(value)).unwrap_err();
        assert_eq!(err.class, Qf1ErrorClass::KeysetMissing, "{value:?}");
        assert_eq!(
            err.to_string(),
            "qf1 keyset_missing: QUONFIG_KEYSET_X is set but holds no keys"
        );
    }
}

/// A keyset whose every entry is a later format holds no qf1 key: a qf1
/// value gets key_not_held, not keyset_invalid.
#[test]
fn all_future_keyset_is_key_not_held() {
    let v = vectors();
    let c = &arr(v, "positive")[0];
    let keyset = s(c, "keyset");
    let env = HashMap::from([(
        keyset.to_owned(),
        "qf2-priv-AAAA, qf10-priv-BBBB_-".to_owned(),
    )]);
    let ks = parse_keyset(keyset, Some(&env[keyset])).expect("parses");
    assert!(ks.fingerprints().is_empty());
    assert_eq!(ks.skipped().len(), 2);
    let err = Reader::new(map_lookup(env))
        .decrypt(s(c, "ciphertext"))
        .unwrap_err();
    assert_eq!(err.class, Qf1ErrorClass::KeyNotHeld, "{err}");
}

/// The key_not_held text names the needed fingerprint and the held ones.
#[test]
fn key_not_held_names_fingerprints() {
    for c in arr(vectors(), "negative") {
        if s(&c, "expectedError") != "key_not_held" {
            continue;
        }
        let env = env_map(&c["env"]);
        let ct = parse(s(&c, "ciphertext")).unwrap();
        let err = Reader::new(map_lookup(env.clone()))
            .decrypt(s(&c, "ciphertext"))
            .unwrap_err();
        let ks = parse_keyset(&ct.keyset, env.get(&ct.keyset).map(String::as_str)).unwrap();
        let msg = err.to_string();
        assert!(
            msg.contains(&ct.keyset) && msg.contains(&ct.fingerprint),
            "{msg}"
        );
        for fp in ks.fingerprints() {
            assert!(msg.contains(&fp), "{msg} does not name {fp}");
        }
    }
}

/// A cached keyset is reused while the value is unchanged and re-parsed
/// when it changes (or appears).
#[test]
fn reader_cache_follows_env_value() {
    let v = vectors();
    let c = &arr(v, "positive")[0];
    let keyset = s(c, "keyset").to_owned();
    let env: Arc<Mutex<HashMap<String, String>>> = Arc::default();
    let e2 = Arc::clone(&env);
    let r = Reader::new(Arc::new(move |name: &str| lock(&e2).get(name).cloned()));
    let text = s(c, "ciphertext");
    assert_eq!(
        r.decrypt(text).unwrap_err().class,
        Qf1ErrorClass::KeysetMissing
    );
    lock(&env).insert(keyset.clone(), "not-a-key".into());
    assert_eq!(
        r.decrypt(text).unwrap_err().class,
        Qf1ErrorClass::KeysetInvalid
    );
    lock(&env).insert(keyset.clone(), s(&v["positiveEnv"], &keyset).to_owned());
    assert_eq!(r.decrypt(text).unwrap(), s(c, "plaintext"));
}

/// Every positive vector from many threads at once on a cold cache.
#[test]
fn reader_concurrent_cold_cache() {
    let v = vectors();
    let r = Arc::new(Reader::new(map_lookup(env_map(&v["positiveEnv"]))));
    let positive = arr(v, "positive");
    std::thread::scope(|scope| {
        for _ in 0..16 {
            for c in &positive {
                let r = Arc::clone(&r);
                scope.spawn(move || {
                    assert_eq!(r.decrypt(s(c, "ciphertext")).unwrap(), s(c, "plaintext"));
                });
            }
        }
    });
}

/// Recomputes, outside the reader, every secret intermediate a reader
/// holds while it builds an authentication or UTF-8 error.
fn derived_secrets(value: &str, env: &HashMap<String, String>) -> (Vec<Vec<u8>>, Vec<u8>) {
    let ct = parse(value).unwrap();
    let ks = parse_keyset(&ct.keyset, env.get(&ct.keyset).map(String::as_str)).unwrap();
    let held = ks.keys.get(&ct.fingerprint).expect("fingerprint held");
    let shared = held.private.diffie_hellman(&PublicKey::from(ct.ephemeral));
    let prk = hkdf_extract(&hkdf_salt(&ct.ephemeral, &held.public), shared.as_bytes());
    let okm = derive_okm(shared.as_bytes(), &ct.ephemeral, &held.public);
    let plain = Aes256Gcm::new_from_slice(&okm[..32])
        .unwrap()
        .decrypt(
            Nonce::from_slice(&okm[32..]),
            Payload {
                msg: &ct.sealed,
                aad: ct.aad.as_bytes(),
            },
        )
        .unwrap_or_default();
    let secrets = vec![
        shared.as_bytes().to_vec(),
        prk,
        okm.to_vec(),
        okm[..32].to_vec(),
        okm[32..].to_vec(),
        held.private.to_bytes().to_vec(),
    ];
    (secrets, plain)
}

fn forbidden_from(secrets: &[Vec<u8>], plaintext: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for sec in secrets {
        out.extend(encodings(sec));
        out.extend(byte_windows(sec));
    }
    out.extend(encodings(plaintext));
    out.extend(byte_windows(plaintext));
    for i in 0..plaintext.len().saturating_sub(4) {
        out.push(String::from_utf8_lossy(&plaintext[i..i + 5]).into_owned());
    }
    out
}

/// For every decrypt_failed vector the error holds none of the shared
/// secret, PRK, OKM, AES key, nonce, private key or plaintext bytes.
#[test]
fn decrypt_failed_errors_do_not_leak_derived_secrets() {
    let mut n = 0;
    for c in arr(vectors(), "negative") {
        if s(&c, "expectedError") != "decrypt_failed" {
            continue;
        }
        n += 1;
        let env = env_map(&c["env"]);
        let (secrets, plain) = derived_secrets(s(&c, "ciphertext"), &env);
        let err = Reader::new(map_lookup(env))
            .decrypt(s(&c, "ciphertext"))
            .unwrap_err();
        assert_eq!(err.class, Qf1ErrorClass::DecryptFailed);
        assert_no_leak(&err, &forbidden_from(&secrets, &plain));
    }
    assert!(n >= 8, "only {n} decrypt_failed vectors");
}

/// Encrypts `plaintext` to the first key of a vector keyset as spec 7 does,
/// with no writer checks (test-only; the SDK ships no writer).
pub(crate) fn seal_for_test(ks: &Value, plaintext: &[u8]) -> String {
    let eph_priv = StaticSecret::from([0x42u8; 32]);
    let key = &arr(ks, "keys")[0];
    let pub_r = arr32(&unhex(s(key, "publicKeyHex")));
    let shared = eph_priv.diffie_hellman(&PublicKey::from(pub_r));
    let eph = PublicKey::from(&eph_priv).to_bytes();
    let okm = derive_okm(shared.as_bytes(), &eph, &pub_r);
    let header = format!("qf1:{}:{}:", s(ks, "name"), s(key, "fingerprint"));
    let sealed = Aes256Gcm::new_from_slice(&okm[..32])
        .unwrap()
        .encrypt(
            Nonce::from_slice(&okm[32..]),
            Payload {
                msg: plaintext,
                aad: header.as_bytes(),
            },
        )
        .unwrap();
    let mut blob = eph.to_vec();
    blob.extend_from_slice(&sealed);
    format!("{header}{}", URL_SAFE_NO_PAD.encode(blob))
}

/// A sentinel followed by invalid UTF-8: the decrypt_failed error carries
/// no part of it.
#[test]
fn non_utf8_plaintext_error_does_not_leak_plaintext() {
    let ks = &arr(vectors(), "keysets")[0];
    let env = HashMap::from([(s(ks, "name").to_owned(), s(ks, "envValue").to_owned())]);
    for tail in [&[0xffu8][..], &[0xed, 0xa0, 0x80], &[0xc0, 0x80]] {
        let mut plain = b"SENTINEL-PLAINTEXT-7c1d".to_vec();
        plain.extend_from_slice(tail);
        let value = seal_for_test(ks, &plain);
        let (secrets, got) = derived_secrets(&value, &env);
        assert_eq!(got, plain, "test sealer round trip");
        let err = Reader::new(map_lookup(env.clone()))
            .decrypt(&value)
            .unwrap_err();
        assert_eq!(err.class, Qf1ErrorClass::DecryptFailed, "{err}");
        let mut forbidden = forbidden_from(&secrets, &plain);
        forbidden.extend(["SENTINEL".to_owned(), "7c1d".to_owned()]);
        assert_no_leak(&err, &forbidden);
    }
}

/// A keyset field that is not a valid name is never echoed; the error
/// gives only its length.
#[test]
fn invalid_keyset_name_is_not_quoted() {
    let c = &arr(vectors(), "positive")[0];
    let text = s(c, "ciphertext");
    let payload = &text[text.rfind(':').unwrap() + 1..];
    let long = "S".repeat(100);
    for name in [
        "SENTINELsecretpastedhere",
        "QUONFIG_KEYSET_SENTINEL\n",
        "HOME",
        long.as_str(),
    ] {
        let err = Reader::new(map_lookup(HashMap::new()))
            .decrypt(&format!("qf1:{name}:b3f48931:{payload}"))
            .unwrap_err();
        assert_eq!(err.class, Qf1ErrorClass::InvalidKeysetName, "{name:?}");
        assert!(
            err.to_string().contains(&format!("{} bytes", name.len())),
            "{err}"
        );
        assert_no_leak(
            &err,
            &[
                "SENTINEL".into(),
                "HOME".into(),
                "SSSS".into(),
                name.trim().to_owned(),
            ],
        );
    }
}

/// A valid keyset name longer than 64 characters is echoed only as its
/// first 64 characters.
#[test]
fn valid_keyset_name_truncated_to_64() {
    let v = vectors();
    let c = &arr(v, "positive")[0];
    let long = format!("QUONFIG_KEYSET_{}_TAILMARKER", "A".repeat(49));
    assert!(valid_keyset_name(&long) && long.len() > 64);
    let value =
        s(c, "ciphertext").replacen(&format!(":{}:", s(c, "keyset")), &format!(":{long}:"), 1);
    let checks = [
        (Qf1ErrorClass::KeysetMissing, None),
        (Qf1ErrorClass::KeysetInvalid, Some("not-a-key".to_owned())),
        (
            Qf1ErrorClass::KeyNotHeld,
            Some(s(&v["positiveEnv"], "QUONFIG_KEYSET").to_owned()),
        ),
    ];
    for (want, val) in checks {
        let env: HashMap<String, String> = val.map(|v| (long.clone(), v)).into_iter().collect();
        let err = Reader::new(map_lookup(env)).decrypt(&value).unwrap_err();
        assert_eq!(err.class, want, "{err}");
        assert!(err.to_string().contains(&long[..64]), "{err}");
        assert_no_leak(&err, &["TAILMARKER".into(), long[..65].to_owned()]);
    }
}

#[test]
fn display_keyset_name_caps_at_64() {
    assert_eq!(
        display_keyset_name("QUONFIG_KEYSET_PROD"),
        "QUONFIG_KEYSET_PROD"
    );
    let long = format!("QUONFIG_KEYSET_{}", "B".repeat(80));
    assert_eq!(display_keyset_name(&long), format!("{}...", &long[..64]));
}

/// The cache compares a digest of the variable's value, never a second
/// copy of the private entries.
#[test]
fn reader_cache_does_not_hold_raw_env_value() {
    let v = vectors();
    let c = &arr(v, "positive")[0];
    let env = env_map(&v["positiveEnv"]);
    let r = Reader::new(map_lookup(env.clone()));
    r.decrypt(s(c, "ciphertext")).unwrap();
    let cache = r.cache.load();
    assert!(!cache.is_empty());
    for (name, entry) in cache.iter() {
        let dump = format!("{entry:?}");
        for piece in env[name].split(',') {
            let piece = env_trim(piece);
            assert!(
                piece.is_empty() || !dump.contains(piece),
                "cache entry for {name} holds the raw env entry"
            );
            if let Some(body) = piece.strip_prefix("qf1-priv-") {
                for w in entry_windows(body) {
                    assert!(!dump.contains(&w), "cache Debug leaks key bytes");
                }
            }
        }
    }
}

/// A keyset variable that also holds a later-format entry decrypts with
/// its qf1 key and logs one WARN naming the keyset, position and prefix,
/// never the entry body; a cached parse does not warn again.
#[test]
fn future_entry_is_skipped_with_one_warning() {
    let v = vectors();
    let c = arr(v, "positive")
        .into_iter()
        .find(|c| s(c, "keyset") == "QUONFIG_KEYSET_TEST")
        .unwrap();
    let qf1_entry = s(&v["positiveEnv"], "QUONFIG_KEYSET_TEST");
    let future = "qf2-priv-FUTUREBODYxyzFUTUREBODYxyz";
    let env = HashMap::from([(
        "QUONFIG_KEYSET_TEST".to_owned(),
        format!("{qf1_entry},{future}"),
    )]);
    let r = Reader::new(map_lookup(env));
    let (got, lines) = testlog::capture(|| {
        let a = r.decrypt(s(&c, "ciphertext"));
        let b = r.decrypt(s(&c, "ciphertext"));
        (a, b)
    });
    assert_eq!(got.0.unwrap(), s(&c, "plaintext"));
    assert_eq!(got.1.unwrap(), s(&c, "plaintext"));
    let warns: Vec<_> = lines
        .iter()
        .filter(|l| l.level == log::Level::Warn)
        .collect();
    assert_eq!(warns.len(), 1, "{lines:?}");
    assert_eq!(
        warns[0].message,
        "qf1: QUONFIG_KEYSET_TEST entry 2 (qf2) is a later key format; skipped"
    );
    assert!(!warns[0].message.contains("FUTUREBODY"));
}

#[test]
fn hand_written_matchers_follow_the_spec_patterns() {
    for ok in ["QUONFIG_KEYSET", "QUONFIG_KEYSET_A", "QUONFIG_KEYSET_A1_B2"] {
        assert!(valid_keyset_name(ok), "{ok}");
    }
    for bad in [
        "QUONFIG_KEYSETX",
        "QUONFIG_KEYSET_",
        "QUONFIG_KEYSET__A",
        "QUONFIG_KEYSET_a",
        "QUONFIG_KEYSET_A\n",
        "quonfig_keyset",
        "",
    ] {
        assert!(!valid_keyset_name(bad), "{bad:?}");
    }
    assert!(other_version("qf2:x") && other_version("qf10:") && other_version("qf1:"));
    assert!(!other_version("qf0:") && !other_version("qf01:") && !other_version("qf:"));
    assert_eq!(future_entry_version("qf2-priv-a"), Some("qf2"));
    assert_eq!(future_entry_version("qf10-priv-a_-"), Some("qf10"));
    for bad in [
        "qf1-priv-a",
        "qf0-priv-a",
        "qf02-priv-a",
        "qf2-priv-",
        "qf2-priv-a=",
        "qf2-pub-a",
    ] {
        assert_eq!(future_entry_version(bad), None, "{bad}");
    }
    assert!(valid_fingerprint("b3f48931"));
    assert!(!valid_fingerprint("B3F48931") && !valid_fingerprint("b3f4893"));
}

// --- client-level behaviour (sdk-go secrets_qf1_test.go) ---------------------

mod client {
    use std::collections::HashMap;
    use std::sync::Arc;

    use serde_json::Value;

    use super::{arr, env_map, s, vectors};
    use crate::client::{Client, ClientBuilder, Shared};
    use crate::config::{StoredValue, ValueData, ValueType, decode_envelope};
    use crate::details::{ErrorCode, EvalError, Reason};
    use crate::env::BootstrapEnv;
    use crate::qf1::{Qf1ErrorClass, Reader};
    use crate::resolve::resolve_secret;
    use crate::testlog;
    use crate::workspace::tests::{TempDir, write_workspace};

    fn positive(name: &str) -> Value {
        arr(vectors(), "positive")
            .into_iter()
            .find(|c| s(c, "name") == name)
            .unwrap_or_else(|| panic!("no positive vector {name}"))
    }

    fn string_doc(key: &str, ty: &str, value: &str, confidential: bool) -> String {
        let conf = if confidential {
            r#","confidential":true"#
        } else {
            ""
        };
        format!(
            r#"{{"id":"id-{key}","key":"{key}","type":"{ty}","valueType":"string","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"{value}"{conf}}}}}]}}}}"#
        )
    }

    fn builder(env: HashMap<String, String>) -> ClientBuilder {
        Client::builder()
            .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
            .env_lookup(move |name| env.get(name).cloned())
    }

    fn datadir_client(files: &[(&str, &str)], env: HashMap<String, String>) -> (TempDir, Client) {
        let dir = write_workspace(files);
        let client = builder(env)
            .datadir(dir.path())
            .environment("Production")
            .build()
            .unwrap();
        (dir, client)
    }

    /// A secrets/ document shadows a same-key configs/ document, and the
    /// directory, not the file's type, makes it a secret.
    #[test]
    fn datadir_secrets_load_last_and_directory_decides_type() {
        let short = positive("short-ascii");
        let ct = s(&short, "ciphertext");
        let shadowed_cfg = string_doc("shadowed", "config", "deadbeef--0011", true);
        let shadowed_sec = string_doc("shadowed", "secret", ct, true);
        let mislabeled = string_doc("mislabeled", "config", ct, true);
        let plain = string_doc("plain", "config", "plain-value", false);
        let (_d, c) = datadir_client(
            &[
                ("configs/shadowed.json", &shadowed_cfg),
                ("secrets/shadowed.json", &shadowed_sec),
                ("secrets/mislabeled.json", &mislabeled),
                ("configs/plain.json", &plain),
            ],
            env_map(&vectors()["positiveEnv"]),
        );
        for key in ["shadowed", "mislabeled"] {
            assert_eq!(
                c.get_string(key, None),
                Ok(Some(s(&short, "plaintext").to_owned())),
                "{key}"
            );
            let d = c.evaluate_details(key, None);
            assert_eq!(d.flag_metadata()["configType"], "SECRET", "{key}");
        }
        assert_eq!(
            c.get_string("plain", None),
            Ok(Some("plain-value".to_owned()))
        );
    }

    /// No keyset variable at all: the client boots, serves every other
    /// key, and fails only the secret read (spec 9.3), WARNing once.
    #[test]
    fn no_keyset_env_boots_and_fails_only_the_secret() {
        let short = positive("short-ascii");
        let sec = string_doc("a.secret", "secret", s(&short, "ciphertext"), true);
        let plain = string_doc("plain", "config", "plain-value", false);
        let (_d, c) = datadir_client(
            &[
                ("secrets/a.secret.json", &sec),
                ("configs/plain.json", &plain),
            ],
            HashMap::new(),
        );
        assert_eq!(
            c.get_string("plain", None),
            Ok(Some("plain-value".to_owned()))
        );
        let (r, lines) = testlog::capture(|| {
            let r = c.get_string("a.secret", None);
            let _ = c.get_string("a.secret", None);
            r
        });
        let err = r.unwrap_err();
        let EvalError::UnableToDecrypt { key, class, .. } = &err else {
            panic!("want UnableToDecrypt, got {err:?}");
        };
        assert_eq!(key, "a.secret");
        assert_eq!(*class, Qf1ErrorClass::KeysetMissing);
        assert_eq!(err.error_code(), ErrorCode::General);
        let msg = err.to_string();
        assert!(
            msg.starts_with("unable_to_decrypt: config \"a.secret\": qf1 keyset_missing: "),
            "{msg}"
        );
        assert!(msg.contains(s(&short, "keyset")), "{msg}");
        let warns: Vec<_> = lines
            .iter()
            .filter(|l| l.level == log::Level::Warn)
            .collect();
        assert_eq!(warns.len(), 1, "{lines:?}");
        assert!(warns[0].message.contains("qf1 keyset_missing"));
        assert!(!warns[0].message.contains(s(&short, "ciphertext")));

        assert_eq!(c.get_string_or("a.secret", None, "dflt"), "dflt");
        assert!(!c.is_enabled("a.secret", None));
        let d = c.evaluate_details("a.secret", None);
        assert_eq!(d.reason(), Reason::Error);
        assert_eq!(d.error_code(), Some(ErrorCode::General));
        assert!(d.value().is_none());
        assert_eq!(
            c.get_string("plain", None),
            Ok(Some("plain-value".to_owned()))
        );
    }

    /// Delivery mode: a type "secret" entry in an installed envelope reads
    /// like a config and decrypts lazily on read.
    #[test]
    fn wire_secret_entry_decrypts() {
        let short = positive("short-ascii");
        let body = format!(
            r#"{{"configs":[{},{}],"meta":{{"version":"v1","environment":"production"}}}}"#,
            string_doc("wire.secret", "secret", s(&short, "ciphertext"), true),
            string_doc("wire.plain", "config", "p", false)
        );
        let env = env_map(&vectors()["positiveEnv"]);
        let shared = Shared::new(Arc::new(move |name: &str| env.get(name).cloned()));
        shared.install(decode_envelope(body.as_bytes()).unwrap());
        let c = Client::from_shared(shared);
        assert_eq!(
            c.get_string("wire.secret", None),
            Ok(Some(s(&short, "plaintext").to_owned()))
        );
        assert_eq!(c.get_string("wire.plain", None), Ok(Some("p".to_owned())));
    }

    /// Concurrent reads of every positive secret on a cold keyset cache,
    /// beside a missing-keyset secret.
    #[test]
    fn concurrent_secret_gets_cold_cache() {
        let v = vectors();
        let positive = arr(v, "positive");
        let mut docs: Vec<(String, String)> = positive
            .iter()
            .map(|p| {
                let name = s(p, "name");
                (
                    format!("secrets/{name}.json"),
                    string_doc(name, "secret", s(p, "ciphertext"), true),
                )
            })
            .collect();
        let missing = s(&positive[0], "ciphertext").replacen(
            &format!("{}:", s(&positive[0], "keyset")),
            "QUONFIG_KEYSET_NOT_SET:",
            1,
        );
        docs.push((
            "secrets/missing.json".into(),
            string_doc("missing", "secret", &missing, true),
        ));
        let files: Vec<(&str, &str)> = docs.iter().map(|(p, d)| (p.as_str(), d.as_str())).collect();
        let (_d, c) = datadir_client(&files, env_map(&v["positiveEnv"]));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                for p in &positive {
                    let c = c.clone();
                    scope.spawn(move || {
                        assert_eq!(
                            c.get_string(s(p, "name"), None),
                            Ok(Some(s(p, "plaintext").to_owned()))
                        );
                    });
                }
                let c = c.clone();
                scope.spawn(move || {
                    assert!(matches!(
                        c.get_string("missing", None),
                        Err(EvalError::UnableToDecrypt {
                            class: Qf1ErrorClass::KeysetMissing,
                            ..
                        })
                    ));
                });
            }
        });
    }

    /// Errors (Display, Debug and the evaluation details) never contain
    /// key bytes, the keyset value, the payload or the plaintext.
    #[test]
    fn secret_errors_do_not_leak() {
        let v = vectors();
        let short = positive("short-ascii");
        let env = env_map(&v["positiveEnv"]);
        let ct = s(&short, "ciphertext");
        // Tamper the last payload character so authentication fails.
        let mut tampered = ct.to_owned();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        let wrong_fp = ct.replacen(s(&short, "fingerprint"), "00000000", 1);
        let docs = [
            string_doc("tampered", "secret", &tampered, true),
            string_doc("wrong.fp", "secret", &wrong_fp, true),
        ];
        let (_d, c) = datadir_client(
            &[
                ("secrets/tampered.json", &docs[0]),
                ("secrets/wrong.fp.json", &docs[1]),
            ],
            env.clone(),
        );
        let payload = &ct[ct.rfind(':').unwrap() + 1..];
        let mut forbidden = super::secret_fragments(&env);
        forbidden.push(payload[..20].to_owned());
        forbidden.push(s(&short, "plaintext").to_owned());
        for (key, class) in [
            ("tampered", Qf1ErrorClass::DecryptFailed),
            ("wrong.fp", Qf1ErrorClass::KeyNotHeld),
        ] {
            let err = c.get_string(key, None).unwrap_err();
            assert!(
                matches!(&err, EvalError::UnableToDecrypt { class: c, .. } if *c == class),
                "{err:?}"
            );
            let d = c.evaluate_details(key, None);
            let texts = [
                err.to_string(),
                format!("{err:?}"),
                d.error_message().unwrap_or_default().to_owned(),
                format!("{d:?}"),
            ];
            for text in &texts {
                for f in &forbidden {
                    assert!(!text.contains(f.as_str()), "{key}: leaks {f:?}: {text}");
                }
            }
        }
    }

    /// The decrypted value stays confidential, also when the stored secret
    /// lacks the flag.
    #[test]
    fn decrypted_secret_stays_confidential() {
        let short = positive("short-ascii");
        let r = Reader::new(Arc::new(|name: &str| {
            env_map(&vectors()["positiveEnv"]).get(name).cloned()
        }));
        for confidential in [true, false] {
            let stored = StoredValue {
                value_type: ValueType::String,
                data: Some(ValueData::String(s(&short, "ciphertext").to_owned())),
                confidential,
            };
            let got = resolve_secret(&stored, "k", &r).unwrap();
            assert!(got.confidential);
            assert_eq!(got.value_type, ValueType::String);
            assert_eq!(
                got.data,
                Some(ValueData::String(s(&short, "plaintext").to_owned()))
            );
        }
    }

    /// A secret value whose type is not string is refused even when its
    /// value is a valid qf1 string (qf1 spec 10.2).
    #[test]
    fn secret_value_of_non_string_type_is_refused() {
        let short = positive("short-ascii");
        let ct = s(&short, "ciphertext");
        let doc = string_doc("s", "secret", ct, true).replacen(
            r#""type":"string""#,
            r#""type":"duration""#,
            1,
        );
        assert!(doc.contains(r#""type":"duration""#), "{doc}");
        let (_d, c) = datadir_client(
            &[("secrets/s.json", &doc)],
            env_map(&vectors()["positiveEnv"]),
        );
        let d = c.evaluate_details("s", None);
        assert_eq!(d.reason(), Reason::Error);
        assert!(d.value().is_none());
        let err = c.get_string("s", None).unwrap_err();
        assert!(
            matches!(
                &err,
                EvalError::UnableToDecrypt {
                    class: Qf1ErrorClass::Malformed,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "unable_to_decrypt: config \"s\": secret value is not a qf1 string"
        );
    }
}
