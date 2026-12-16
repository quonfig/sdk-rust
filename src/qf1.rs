//! The read side of the qf1 secret format (plan section 7), ported from
//! `sdk-go/internal/qf1/qf1.go`.
//!
//! A stored value `qf1:<KEYSET>:<FINGERPRINT>:<PAYLOAD>` is parsed, the
//! private key is found by (keyset name, fingerprint) in the environment
//! variable the keyset names, and the payload is opened with X25519,
//! HKDF-SHA256 and AES-256-GCM. Spec: `project/plans/secrets-qf1-spec.md`;
//! section numbers in comments refer to it. There is no writer: SDKs only
//! read.
//!
//! Error texts are `qf1 <class>: <detail>` and never contain key material,
//! any part of a keyset variable's value, the payload or the plaintext
//! (spec 9.2).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use arc_swap::ArcSwap;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::resolve::EnvLookup;
use crate::sync::lock;

/// Why a qf1 secret could not be read (spec 9.1), as
/// [`crate::EvalError::UnableToDecrypt`] reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Qf1ErrorClass {
    /// The value is not a well-formed qf1 string.
    Malformed,
    /// The value uses a later qf format version than this SDK reads.
    UnsupportedVersion,
    /// The value's keyset field is not a keyset name; no variable was read.
    InvalidKeysetName,
    /// The keyset's environment variable is unset or holds no keys.
    KeysetMissing,
    /// The keyset's environment variable holds an entry that is not a key.
    KeysetInvalid,
    /// The keyset holds no key with the value's fingerprint.
    KeyNotHeld,
    /// The value's ephemeral key gives an all-zero shared secret.
    InvalidEphemeralKey,
    /// Authentication failed, or the plaintext is not UTF-8.
    DecryptFailed,
}

impl Qf1ErrorClass {
    /// The spec's name for the class, such as `key_not_held`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::UnsupportedVersion => "unsupported_version",
            Self::InvalidKeysetName => "invalid_keyset_name",
            Self::KeysetMissing => "keyset_missing",
            Self::KeysetInvalid => "keyset_invalid",
            Self::KeyNotHeld => "key_not_held",
            Self::InvalidEphemeralKey => "invalid_ephemeral_key",
            Self::DecryptFailed => "decrypt_failed",
        }
    }
}

impl fmt::Display for Qf1ErrorClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A qf1 failure: `qf1 <class>: <detail>` (spec 9.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Qf1Error {
    pub(crate) class: Qf1ErrorClass,
    detail: String,
}

impl fmt::Display for Qf1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "qf1 {}: {}", self.class, self.detail)
    }
}

fn fail(class: Qf1ErrorClass, detail: String) -> Qf1Error {
    Qf1Error { class, detail }
}

const VERSION_PREFIX: &str = "qf1:";
const PRIVATE_KEY_PREFIX: &str = "qf1-priv-";
const KEY_LENGTH: usize = 32;
const TAG_LENGTH: usize = 16;
const MIN_PAYLOAD_LENGTH: usize = KEY_LENGTH + TAG_LENGTH;
pub(crate) const OKM_LENGTH: usize = 44;
const KEYSET_NAME_PATTERN: &str = "^QUONFIG_KEYSET(_[A-Z0-9]+)*$";
const KEYSET_NAME_PREFIX: &str = "QUONFIG_KEYSET";
pub(crate) const HKDF_INFO: &[u8] = b"quonfig.com/qf1/X25519";

/// Spec 6.2 trims ONLY these, never a general trim.
fn env_trim(s: &str) -> &str {
    s.trim_matches([' ', '\t', '\r', '\n'])
}

/// `\AQUONFIG_KEYSET(?:_[A-Z0-9]+)*\z` (spec 2).
pub(crate) fn valid_keyset_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(KEYSET_NAME_PREFIX) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(rest) = rest.strip_prefix('_') else {
        return false;
    };
    rest.split('_').all(|seg| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    })
}

/// `\A[0-9a-f]{8}\z`.
fn valid_fingerprint(fp: &str) -> bool {
    fp.len() == 8 && fp.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `\Aqf[1-9][0-9]*:` (a value of some qf version).
fn other_version(v: &str) -> bool {
    let Some(rest) = v.strip_prefix("qf") else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && !rest.starts_with('0') && rest.as_bytes().get(digits) == Some(&b':')
}

/// `\A(qf(?:[2-9]|[1-9][0-9]+))-priv-[A-Za-z0-9_-]+\z` (spec 6.2 step 4):
/// the entry's version prefix when it is a later-format private key.
fn future_entry_version(entry: &str) -> Option<&str> {
    let rest = entry.strip_prefix("qf")?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let num = &rest[..digits];
    let later = match num.len() {
        1 => num.as_bytes()[0] >= b'2',
        n => n > 1 && !num.starts_with('0'),
    };
    if !later {
        return None;
    }
    let body = rest[digits..].strip_prefix("-priv-")?;
    (!body.is_empty() && body.bytes().all(is_base64url_byte)).then(|| &entry[..2 + digits])
}

fn is_base64url_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// The strict canonical unpadded base64url decoder of spec 3.4.
fn decode_base64url(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.bytes().all(is_base64url_byte) || s.len() % 4 == 1 {
        return None;
    }
    let b = URL_SAFE_NO_PAD.decode(s).ok()?;
    // Non-zero unused trailing bits are not canonical.
    (URL_SAFE_NO_PAD.encode(&b) == s).then_some(b)
}

/// Renders a VALID keyset name for an error: the 64-character cap of spec
/// 9.2. An invalid keyset field is never echoed at all.
pub(crate) fn display_keyset_name(name: &str) -> String {
    if name.len() > 64 {
        format!("{}...", &name[..64])
    } else {
        name.to_owned()
    }
}

/// A parsed qf1 value (spec 3.5).
#[derive(Debug)]
pub(crate) struct Ciphertext {
    pub(crate) keyset: String,
    pub(crate) fingerprint: String,
    /// `qf1:<KEYSET>:<FINGERPRINT>:` (spec 5.4).
    pub(crate) aad: String,
    /// E, 32 bytes as transmitted.
    pub(crate) ephemeral: [u8; KEY_LENGTH],
    /// C || T.
    pub(crate) sealed: Vec<u8>,
}

/// Spec 3.5 in order; the first failing step decides the class. Reads no
/// environment.
pub(crate) fn parse(v: &str) -> Result<Ciphertext, Qf1Error> {
    use Qf1ErrorClass::{InvalidKeysetName, Malformed, UnsupportedVersion};
    if !v.starts_with(VERSION_PREFIX) {
        if other_version(v) {
            return Err(fail(
                UnsupportedVersion,
                "value uses an unsupported qf version; this SDK reads qf1 only".into(),
            ));
        }
        return Err(fail(Malformed, "value is not a qf1 string".into()));
    }
    // Keeps empty fields, trailing ones too.
    let fields: Vec<&str> = v.split(':').collect();
    if fields.len() != 4 {
        return Err(fail(
            Malformed,
            format!("value has {} colon-separated fields, want 4", fields.len()),
        ));
    }
    let (keyset, fp, payload_text) = (fields[1], fields[2], fields[3]);
    if !valid_keyset_name(keyset) {
        // Never echo the field: it is writer-controlled and could hold a
        // pasted private key or plaintext. Its length is enough to debug.
        return Err(fail(
            InvalidKeysetName,
            format!(
                "keyset field is not a valid keyset name ({} bytes; names match {KEYSET_NAME_PATTERN})",
                keyset.len()
            ),
        ));
    }
    if !valid_fingerprint(fp) {
        return Err(fail(
            Malformed,
            "fingerprint field is not 8 lowercase hex characters".into(),
        ));
    }
    let Some(payload) = decode_base64url(payload_text) else {
        return Err(fail(
            Malformed,
            "payload is not canonical unpadded base64url".into(),
        ));
    };
    if payload.len() < MIN_PAYLOAD_LENGTH {
        return Err(fail(
            Malformed,
            format!(
                "payload is {} bytes, want at least {MIN_PAYLOAD_LENGTH}",
                payload.len()
            ),
        ));
    }
    if payload[KEY_LENGTH - 1] & 0x80 != 0 {
        return Err(fail(Malformed, "ephemeral key has its top bit set".into()));
    }
    let mut ephemeral = [0u8; KEY_LENGTH];
    ephemeral.copy_from_slice(&payload[..KEY_LENGTH]);
    Ok(Ciphertext {
        aad: format!("qf1:{keyset}:{fp}:"),
        keyset: keyset.to_owned(),
        fingerprint: fp.to_owned(),
        ephemeral,
        sealed: payload[KEY_LENGTH..].to_vec(),
    })
}

/// Parses `qf1-priv-` + 43 canonical base64url characters into the raw
/// (unclamped) 32-byte X25519 scalar (spec 6.1). `None` is Go's
/// `invalid_key_entry`.
pub(crate) fn parse_private_key_entry(s: &str) -> Option<Zeroizing<[u8; KEY_LENGTH]>> {
    let body = s.strip_prefix(PRIVATE_KEY_PREFIX)?;
    if body.len() != 43 {
        return None;
    }
    let b = Zeroizing::new(decode_base64url(body)?);
    let mut out = Zeroizing::new([0u8; KEY_LENGTH]);
    if b.len() != KEY_LENGTH {
        return None;
    }
    out.copy_from_slice(&b);
    Some(out)
}

/// One held private key. Its bytes are wiped on drop (`StaticSecret`).
pub(crate) struct HeldKey {
    pub(crate) private: StaticSecret,
    pub(crate) public: [u8; KEY_LENGTH],
}

impl fmt::Debug for HeldKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HeldKey { .. }")
    }
}

/// A later-format private key entry (such as `qf2-priv-...`) a keyset parse
/// skipped: its 1-based position and version prefix, never its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkippedEntry {
    pub(crate) position: usize,
    pub(crate) version: String,
}

/// A parsed keyset variable: fingerprint to key (spec 6.2).
#[derive(Debug)]
pub(crate) struct Keyset {
    name: String,
    pub(crate) keys: HashMap<String, HeldKey>,
    skipped: Vec<SkippedEntry>,
}

/// `SHA-256(pub)[0:4]` as lowercase hex.
pub(crate) fn fingerprint(public: &[u8]) -> String {
    let sum = Sha256::digest(public);
    hex_lower(&sum[..4])
}

/// Lowercase hex of `b`.
pub(crate) fn hex_lower(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(char::from(DIGITS[usize::from(x >> 4)]));
        s.push(char::from(DIGITS[usize::from(x & 0x0f)]));
    }
    s
}

/// Parses the value of the variable named `name` (spec 6.2); `None` when
/// the variable is unset.
pub(crate) fn parse_keyset(name: &str, value: Option<&str>) -> Result<Keyset, Qf1Error> {
    use Qf1ErrorClass::{KeysetInvalid, KeysetMissing};
    let shown = display_keyset_name(name);
    let Some(value) = value else {
        return Err(fail(KeysetMissing, format!("this runtime has no {shown}")));
    };
    let entries: Vec<&str> = value
        .split(',')
        .map(env_trim)
        .filter(|e| !e.is_empty())
        .collect();
    if entries.is_empty() {
        return Err(fail(
            KeysetMissing,
            format!("{shown} is set but holds no keys"),
        ));
    }
    // Every entry's format is checked before any key is derived. A
    // later-format entry is skipped, not an error; if every entry is
    // skipped the keyset holds no qf1 key (key_not_held for a qf1 value).
    let mut raws = Vec::with_capacity(entries.len());
    let mut skipped = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        if let Some(version) = future_entry_version(entry) {
            skipped.push(SkippedEntry {
                position: i + 1,
                version: version.to_owned(),
            });
            continue;
        }
        let Some(raw) = parse_private_key_entry(entry) else {
            return Err(fail(
                KeysetInvalid,
                format!("{shown} entry {} is not a qf1 private key", i + 1),
            ));
        };
        raws.push(raw);
    }
    let mut keys: HashMap<String, HeldKey> = HashMap::with_capacity(raws.len());
    for raw in raws {
        let private = StaticSecret::from(*raw);
        let public = PublicKey::from(&private).to_bytes();
        let fp = fingerprint(&public);
        if let Some(existing) = keys.get(&fp) {
            if existing.public == public {
                continue; // the same key twice, or a clamp-equivalent encoding
            }
            return Err(fail(
                KeysetInvalid,
                format!("{shown} holds two different keys with fingerprint {fp}"),
            ));
        }
        keys.insert(fp, HeldKey { private, public });
    }
    Ok(Keyset {
        name: name.to_owned(),
        keys,
        skipped,
    })
}

/// RFC 5869 extract (HKDF-SHA256).
#[cfg(test)]
pub(crate) fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> Vec<u8> {
    let (prk, _) = Hkdf::<Sha256>::extract(Some(salt), ikm);
    prk.to_vec()
}

/// `E || pub_r`, the HKDF salt (spec 5.3).
pub(crate) fn hkdf_salt(ephemeral: &[u8], recipient_public: &[u8]) -> Vec<u8> {
    let mut salt = Vec::with_capacity(ephemeral.len() + recipient_public.len());
    salt.extend_from_slice(ephemeral);
    salt.extend_from_slice(recipient_public);
    salt
}

/// The 44-byte OKM: AES key `[0..32]`, nonce `[32..44]` (spec 5.3).
pub(crate) fn derive_okm(
    shared: &[u8],
    ephemeral: &[u8],
    recipient_public: &[u8],
) -> Zeroizing<[u8; OKM_LENGTH]> {
    let hk = Hkdf::<Sha256>::new(Some(&hkdf_salt(ephemeral, recipient_public)), shared);
    let mut okm = Zeroizing::new([0u8; OKM_LENGTH]);
    // 44 bytes is far under HKDF-SHA256's 8160-byte limit.
    hk.expand(HKDF_INFO, &mut okm[..])
        .unwrap_or_else(|_| unreachable!("44 is a valid HKDF-SHA256 length"));
    okm
}

impl Keyset {
    /// The held fingerprints, sorted.
    pub(crate) fn fingerprints(&self) -> Vec<String> {
        let mut out: Vec<String> = self.keys.keys().cloned().collect();
        out.sort();
        out
    }

    /// The later-format entries the parse skipped, in order.
    #[cfg(test)]
    pub(crate) fn skipped(&self) -> &[SkippedEntry] {
        &self.skipped
    }

    /// The one warning for a parse that skipped entries (spec 6.2 step 4,
    /// 9.2), or `None`. It names only the keyset and each skipped entry's
    /// position and version prefix.
    pub(crate) fn skipped_warning(&self) -> Option<String> {
        if self.skipped.is_empty() {
            return None;
        }
        let parts: Vec<String> = self
            .skipped
            .iter()
            .map(|s| format!("entry {} ({})", s.position, s.version))
            .collect();
        let verb = if parts.len() > 1 {
            "are a later key format"
        } else {
            "is a later key format"
        };
        Some(format!(
            "qf1: {} {} {verb}; skipped",
            display_keyset_name(&self.name),
            parts.join(", ")
        ))
    }

    /// Opens `ct` with the key held for its fingerprint (spec 8 steps 3 to
    /// 7). There is no trial decryption.
    pub(crate) fn open(&self, ct: &Ciphertext) -> Result<String, Qf1Error> {
        use Qf1ErrorClass::{DecryptFailed, InvalidEphemeralKey, KeyNotHeld};
        let shown = display_keyset_name(&ct.keyset);
        let fp = &ct.fingerprint;
        let Some(held) = self.keys.get(fp) else {
            return Err(fail(
                KeyNotHeld,
                format!(
                    "value is encrypted to {shown} fingerprint {fp}; this runtime holds {} fingerprints [{}]",
                    display_keyset_name(&self.name),
                    self.fingerprints().join(" ")
                ),
            ));
        };
        let shared = held.private.diffie_hellman(&PublicKey::from(ct.ephemeral));
        if !shared.was_contributory() {
            return Err(fail(
                InvalidEphemeralKey,
                format!("X25519 shared secret for {shown} fingerprint {fp} is all zero"),
            ));
        }
        let okm = derive_okm(shared.as_bytes(), &ct.ephemeral, &held.public);
        // aes-gcm's `zeroize` feature wipes the derived GHASH key on drop.
        // The expanded AES round keys are not wiped: that needs the `aes`
        // crate's own `zeroize` feature, a direct dependency the plan does
        // not list. sdk-go wipes neither.
        let cipher = Aes256Gcm::new_from_slice(&okm[..32]).map_err(|_| {
            fail(
                DecryptFailed,
                format!("AES setup failed for {shown} fingerprint {fp}"),
            )
        })?;
        let plain = cipher
            .decrypt(
                Nonce::from_slice(&okm[32..]),
                Payload {
                    msg: &ct.sealed,
                    aad: ct.aad.as_bytes(),
                },
            )
            .map_err(|_| {
                fail(
                    DecryptFailed,
                    format!("authentication failed for {shown} fingerprint {fp}"),
                )
            })?;
        String::from_utf8(plain).map_err(|e| {
            // Wipe the rejected plaintext before reporting.
            drop(Zeroizing::new(e.into_bytes()));
            fail(
                DecryptFailed,
                format!("plaintext for {shown} fingerprint {fp} is not valid UTF-8"),
            )
        })
    }
}

/// A parse result and a SHA-256 of the variable value it came from, so the
/// cache never keeps a second copy of the private entries.
#[derive(Debug)]
struct CachedKeyset {
    digest: [u8; 32],
    keyset: Result<Arc<Keyset>, Qf1Error>,
}

/// Decrypts qf1 values with keysets read lazily through the client's
/// `env_lookup`. A parsed keyset is cached per variable name and reused
/// while the variable's SHA-256 is unchanged. Reads of the cache take no
/// lock; a cache miss parses under one mutex, so a skipped-entry WARN is
/// logged once per parse.
pub(crate) struct Reader {
    lookup: EnvLookup,
    cache: ArcSwap<HashMap<String, Arc<CachedKeyset>>>,
    write: Mutex<()>,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader").finish_non_exhaustive()
    }
}

impl Reader {
    pub(crate) fn new(lookup: EnvLookup) -> Self {
        Self {
            lookup,
            cache: ArcSwap::from_pointee(HashMap::new()),
            write: Mutex::new(()),
        }
    }

    fn keyset(&self, name: &str) -> Result<Arc<Keyset>, Qf1Error> {
        let Some(value) = (self.lookup)(name) else {
            return parse_keyset(name, None).map(Arc::new);
        };
        // The variable holds private keys: wipe this copy when done.
        let value = Zeroizing::new(value);
        let digest: [u8; 32] = Sha256::digest(value.as_bytes()).into();
        if let Some(c) = self.cache.load().get(name) {
            if c.digest == digest {
                return c.keyset.clone();
            }
        }
        let _write = lock(&self.write);
        if let Some(c) = self.cache.load().get(name) {
            if c.digest == digest {
                return c.keyset.clone();
            }
        }
        let parsed = parse_keyset(name, Some(&value)).map(Arc::new);
        if let Ok(ks) = &parsed {
            if let Some(msg) = ks.skipped_warning() {
                log::warn!(target: "quonfig", "{msg}");
            }
        }
        // Cache a parsed keyset or a keyset_invalid verdict: both depend
        // only on the value.
        let cacheable = match &parsed {
            Ok(_) => true,
            Err(e) => e.class == Qf1ErrorClass::KeysetInvalid,
        };
        if cacheable {
            let mut next = HashMap::clone(&self.cache.load());
            next.insert(
                name.to_owned(),
                Arc::new(CachedKeyset {
                    digest,
                    keyset: parsed.clone(),
                }),
            );
            self.cache.store(Arc::new(next));
        }
        parsed
    }

    /// Reads one stored qf1 value (spec 8). Only the variable named by the
    /// value's keyset field is read, and only after that name passes spec 2.
    pub(crate) fn decrypt(&self, v: &str) -> Result<String, Qf1Error> {
        let ct = parse(v)?;
        let ks = self.keyset(&ct.keyset).map_err(|e| {
            if e.class == Qf1ErrorClass::KeysetMissing {
                fail(
                    Qf1ErrorClass::KeysetMissing,
                    format!(
                        "value is encrypted to {} fingerprint {}; {}",
                        display_keyset_name(&ct.keyset),
                        ct.fingerprint,
                        e.detail
                    ),
                )
            } else {
                e
            }
        })?;
        ks.open(&ct)
    }
}

#[cfg(test)]
mod tests;
