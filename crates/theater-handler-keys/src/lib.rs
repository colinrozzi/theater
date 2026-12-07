//! Keys the host holds, for actors that sign, seal and open without ever seeing
//! a key: `theater:simple/keys` (see `keys.pact`).
//!
//! WHY A HANDLER: a key read as a file would be on the actor's chain, since
//! every host call's input and output is recorded there (the filesystem
//! handler's `read-file` included). Here the key stays in the host: an actor
//! names it and gets back signatures, sealed boxes, opened plaintexts and public
//! keys, all of which may be recorded. Secret randomness (a new key, seal's and
//! webpush-encrypt's ephemeral keys and salt) is drawn in the host too, since
//! randomness an actor draws is recorded and so could rebuild them.
//!
//! STORAGE: one host directory, `KeysHandlerConfig::dir`, never named by an
//! actor. `<name>.key` is an ed25519 seed as hex, `<name>.p256` a P-256 key as a
//! PKCS#8 PEM, `<name>.x25519` an X25519 secret as hex (the formats wisp's
//! `wisp-crypto` used, so its key directories work unchanged), and
//! `<name>.totp` a TOTP secret as base32, written by an admin. Files are mode
//! 600 in a 700 directory; each call reads the file it needs, so nothing is
//! cached. Keep the directory outside every actor's filesystem root, by path
//! text as well as after resolving: that is the deploy's rule, since this
//! handler can't see other handlers' grants.
//!
//! GRANTS: a `[[handler]] type = "keys"` block holds only `keys = [...]`, each
//! a key name or a prefix ending in `*` (`*` alone is every key). A spawned
//! child's list must be covered by its spawner's. An actor with no block has
//! no keys, whether the host started it or another actor spawned it: unlike
//! other handlers, a left-out block is not inherited.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::future::Future;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use aes_gcm::Aes128Gcm;
use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::ChaCha20Poly1305;
use ed25519_dalek::{Signer, SigningKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tracing::info;

use theater::actor::handle::ActorHandle;
use theater::config::actor_manifest::HandlerConfig;
use theater::config::permissions::HandlerPermission;
use theater::handler::{Handler, HandlerContext, SharedActorInstance};
use theater::pack_bridge::{
    pact_result_host_fn, parse_pact, HostImports, InterfaceImpl, TypeHash, Value,
};
use theater::shutdown::ShutdownReceiver;

const KEYS_PACT: &str = include_str!("../keys.pact");
const INTERFACE: &str = "theater:simple/keys";

/// The host's side: where the keys live. Set by the embedder, never by a
/// manifest. With no directory the key verbs return an error.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct KeysHandlerConfig {
    #[serde(default)]
    pub dir: Option<PathBuf>,
}

/// A manifest's `[[handler]] type = "keys"` block: only `keys`, so an actor
/// can't name a directory.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyGrant {
    keys: Vec<String>,
}

/// A set of keys: every key, or the names and prefixes listed.
#[derive(Debug, Clone, PartialEq)]
enum Grant {
    /// Every key. Only ever what the host's template may delegate, never what
    /// an instance may use.
    Root,
    /// Exact names and `prefix*` entries.
    Some(Vec<String>),
}

impl Grant {
    fn allows(&self, asked: &str) -> bool {
        match self {
            Grant::Root => true,
            Grant::Some(held) => held.iter().any(|entry| covers(entry, asked)),
        }
    }
}

/// The key handler. Registered once by the host as a template with
/// [`KeysHandler::new`]; each actor gets an instance with its own grant.
///
/// What an instance may use and what it may grant a child are kept apart, so
/// the grant fails closed (lux, PR 277): the host's template may grant every
/// key but use none, and every copy of it is the same, so an instance that
/// reaches an actor by any path but a block can sign nothing.
#[derive(Clone)]
pub struct KeysHandler {
    dir: Option<PathBuf>,
    /// The keys this instance's verbs may use.
    uses: Grant,
    /// The keys a child's block may name.
    delegates: Grant,
    /// Whether this instance came from a `[[handler]]` block. An instance made
    /// without one is a plain copy (the registry copies an actor's handlers to
    /// run it and to give its children theirs) until `set_permissions` says it
    /// is an actor's, which only `clone_with_configs` calls: then it keeps no
    /// keys.
    from_block: bool,
}

impl KeysHandler {
    pub fn new(config: KeysHandlerConfig) -> Self {
        Self {
            dir: config.dir,
            uses: Grant::Some(Vec::new()),
            delegates: Grant::Root,
            from_block: false,
        }
    }

    pub fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![keys_interface()]
    }

    /// A block's keys, checked: each entry well formed and covered by what
    /// this instance may delegate (the spawner's keys, or every key for the
    /// host's template). The error names the first entry that isn't.
    fn block_grant(&self, config: &HandlerConfig) -> Result<Vec<String>, String> {
        let KeyGrant { keys } = config.parse().map_err(|error| format!("{error}"))?;
        for entry in &keys {
            if !valid_entry(entry) {
                return Err(format!(
                    "keys: bad entry '{entry}': a key name (1-64 of A-Z a-z 0-9 . _ -, not \
                     starting with .), optionally ending in *"
                ));
            }
            if !self.delegates.allows(entry) {
                return Err(format!("keys: '{entry}' is not in the spawner's keys"));
            }
        }
        Ok(keys)
    }
}

fn keys_interface() -> InterfaceImpl {
    let pact = parse_pact(KEYS_PACT).expect("embedded keys.pact should be valid");
    InterfaceImpl::from_pact(&pact)
}

// ── names and grants ─────────────────────────────────────────────────────────

/// 1-64 of `A-Z a-z 0-9 . _ -`, not starting with `.`: a file name with no
/// path in it, and no hidden or `.`/`..` one.
fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// A grant entry: a key name, or a prefix of one followed by `*` (`*` alone is
/// every key).
fn valid_entry(entry: &str) -> bool {
    match entry.strip_suffix('*') {
        Some("") => true,
        Some(prefix) => valid_name(prefix),
        None => valid_name(entry),
    }
}

/// Whether grant entry `held` covers `asked`, an entry or a key name: an exact
/// name only itself, a prefix every name and prefix that starts with it. So
/// `a*` covers `ab*` and `abc`, but `ab*` doesn't cover `a*`.
fn covers(held: &str, asked: &str) -> bool {
    match held.strip_suffix('*') {
        Some(prefix) => asked.starts_with(prefix),
        None => held == asked,
    }
}

// ── encodings ────────────────────────────────────────────────────────────────

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let mut out = [0; N];
    for (byte, pair) in out.iter_mut().zip(digits.chunks(2)) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        *byte = (high * 16 + low) as u8;
    }
    Some(out)
}

/// base64url as Web Push uses it: written without padding, read with or without.
const BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut out = [0; N];
    getrandom::getrandom(&mut out).map_err(|error| format!("no randomness: {error}"))?;
    Ok(out)
}

/// A random 32 bytes is a valid scalar but for about 1 in 2^32 tries.
fn p256_random() -> Result<p256::SecretKey, String> {
    loop {
        if let Ok(key) = p256::SecretKey::from_slice(&random::<32>()?) {
            return Ok(key);
        }
    }
}

fn hkdf<const N: usize>(salt: &[u8], secret: &[u8], info: &[u8]) -> [u8; N] {
    let mut out = [0; N];
    Hkdf::<Sha256>::new(Some(salt), secret)
        .expand(info, &mut out)
        .expect("an HKDF-SHA256 output this short");
    out
}

fn ed25519_public(key: &SigningKey) -> String {
    to_hex(key.verifying_key().as_bytes())
}

fn p256_public(key: &p256::SecretKey) -> String {
    BASE64URL.encode(key.public_key().to_encoded_point(false).as_bytes())
}

fn x25519_public(secret: &x25519_dalek::StaticSecret) -> String {
    to_hex(x25519_dalek::PublicKey::from(secret).as_bytes())
}

// ── key files ────────────────────────────────────────────────────────────────

/// What a key file holds, which gives its suffix and how errors name it.
#[derive(Clone, Copy)]
enum Kind {
    Ed25519,
    P256,
    X25519,
    Totp,
}

impl Kind {
    fn suffix(self) -> &'static str {
        match self {
            Kind::Ed25519 => "key",
            Kind::P256 => "p256",
            Kind::X25519 => "x25519",
            Kind::Totp => "totp",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Kind::Ed25519 => "key",
            Kind::P256 => "p256 key",
            Kind::X25519 => "x25519 key",
            Kind::Totp => "totp secret",
        }
    }
}

impl KeysHandler {
    fn dir(&self) -> Result<&Path, String> {
        self.dir
            .as_deref()
            .ok_or_else(|| "no key directory configured".to_string())
    }

    fn path(&self, kind: Kind, name: &str) -> Result<PathBuf, String> {
        let dir = self.dir()?;
        if !valid_name(name) {
            return Err(format!(
                "bad key name '{name}': use 1-64 of A-Z a-z 0-9 . _ -, not starting with ."
            ));
        }
        if !self.uses.allows(name) {
            return Err(format!("key '{name}' is not granted to this actor"));
        }
        Ok(dir.join(format!("{name}.{}", kind.suffix())))
    }

    fn read(&self, kind: Kind, name: &str) -> Result<String, String> {
        let noun = kind.noun();
        fs::read_to_string(self.path(kind, name)?).map_err(|error| match error.kind() {
            ErrorKind::NotFound => format!("no {noun} named '{name}'"),
            _ => format!("reading {noun} '{name}': {error}"),
        })
    }

    fn load_ed25519(&self, name: &str) -> Result<SigningKey, String> {
        let seed = from_hex(self.read(Kind::Ed25519, name)?.trim())
            .ok_or_else(|| format!("key file for '{name}' is not a 32-byte hex seed"))?;
        Ok(SigningKey::from_bytes(&seed))
    }

    fn load_p256(&self, name: &str) -> Result<p256::SecretKey, String> {
        p256::SecretKey::from_pkcs8_pem(&self.read(Kind::P256, name)?)
            .map_err(|_| format!("key file for '{name}' is not a PKCS#8 PEM P-256 key"))
    }

    fn load_x25519(&self, name: &str) -> Result<x25519_dalek::StaticSecret, String> {
        let secret = from_hex::<32>(self.read(Kind::X25519, name)?.trim())
            .ok_or_else(|| format!("key file for '{name}' is not a 32-byte hex secret"))?;
        Ok(x25519_dalek::StaticSecret::from(secret))
    }

    fn load_totp(&self, name: &str) -> Result<Vec<u8>, String> {
        base32_decode(&self.read(Kind::Totp, name)?)
            .filter(|secret| !secret.is_empty())
            .ok_or_else(|| format!("totp secret for '{name}' is not base32"))
    }

    /// Whole or not at all, and never over an existing key: the key is written
    /// under a temporary name, then hard-linked to its real one, and the link
    /// refuses a name that exists. So a crash can't leave a key file without a
    /// key, and no actor can replace a key's identity. Returns `public`.
    fn store(
        &self,
        kind: Kind,
        name: &str,
        contents: &str,
        public: String,
    ) -> Result<String, String> {
        let path = self.path(kind, name)?;
        let dir = self.dir()?;
        let noun = kind.noun();
        let exists = || format!("{noun} '{name}' exists");
        if path.exists() {
            return Err(exists());
        }
        let failed = |error: std::io::Error| format!("creating {noun} '{name}': {error}");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(failed)?;
        // Unique per key, so a crash's leftover never blocks a later create. It
        // doesn't end in a key suffix, so it isn't listed.
        let temporary = dir.join(format!("{public}.tmp"));
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| {
                file.write_all(contents.as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| fs::hard_link(&temporary, &path));
        let _ = fs::remove_file(&temporary);
        match written {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => return Err(exists()),
            Err(error) => return Err(failed(error)),
        }
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(failed)?;
        Ok(public)
    }

    /// The granted ed25519 key names, sorted. A directory not made yet has none.
    fn list(&self) -> Result<Vec<String>, String> {
        let entries = match fs::read_dir(self.dir()?) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("listing keys: {error}")),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| format!("listing keys: {error}"))?;
            if let Some(name) = entry
                .file_name()
                .to_str()
                .and_then(|file| file.strip_suffix(".key"))
            {
                if valid_name(name) && self.uses.allows(name) {
                    names.push(name.to_string());
                }
            }
        }
        names.sort();
        Ok(names)
    }
}

// ── sealed boxes and Web Push ────────────────────────────────────────────────

/// HKDF's info for a sealed box's key.
const SEAL_INFO: &[u8] = b"wisp sealed box v1";

/// The ChaCha20-Poly1305 key for one box. None when the peer's key is of low
/// order, so the shared secret is zero and anyone could compute it.
fn seal_key(
    secret: &x25519_dalek::StaticSecret,
    peer: &[u8; 32],
    ephemeral: &[u8; 32],
    recipient: &[u8; 32],
) -> Option<[u8; 32]> {
    let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(*peer));
    shared.was_contributory().then(|| {
        hkdf::<32>(
            &[*ephemeral, *recipient].concat(),
            shared.as_bytes(),
            SEAL_INFO,
        )
    })
}

/// ephemeral public (32) || ChaCha20-Poly1305(plaintext) with its 16-byte tag.
/// The nonce is zero: the key is used for this box only.
fn seal(
    recipient: &[u8; 32],
    plaintext: &[u8],
    ephemeral: &x25519_dalek::StaticSecret,
) -> Result<Vec<u8>, String> {
    let ephemeral_public = x25519_dalek::PublicKey::from(ephemeral).to_bytes();
    let key = seal_key(ephemeral, recipient, &ephemeral_public, recipient)
        .ok_or("recipient key is of low order")?;
    let sealed = ChaCha20Poly1305::new(&key.into())
        .encrypt(&[0; 12].into(), plaintext)
        .map_err(|_| "chacha20poly1305 failed")?;
    Ok([&ephemeral_public[..], &sealed].concat())
}

fn open(secret: &x25519_dalek::StaticSecret, sealed: &[u8]) -> Option<Vec<u8>> {
    let (ephemeral, sealed) = sealed.split_first_chunk::<32>()?;
    let recipient = x25519_dalek::PublicKey::from(secret).to_bytes();
    let key = seal_key(secret, ephemeral, ephemeral, &recipient)?;
    ChaCha20Poly1305::new(&key.into())
        .decrypt(&[0; 12].into(), sealed)
        .ok()
}

/// The largest payload one record carries within the 4096-byte body every push
/// service takes: 4096 - 86 header - 16 tag - 1 padding delimiter.
const WEBPUSH_MAX_PAYLOAD: usize = 3993;

/// RFC 8291: `payload` as one aes128gcm record (RFC 8188) for the subscription
/// whose keys are `p256dh` (its uncompressed point) and `auth`, from `sender`'s
/// ephemeral key with `salt`.
fn webpush_encrypt(
    p256dh: &[u8],
    auth: &[u8],
    payload: &[u8],
    sender: &p256::SecretKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, String> {
    let receiver = p256::PublicKey::from_sec1_bytes(p256dh)
        .ok()
        .filter(|_| p256dh.len() == 65)
        .ok_or("p256dh is not an uncompressed P-256 point")?;
    if auth.len() != 16 {
        return Err("auth is not 16 bytes".into());
    }
    if payload.len() > WEBPUSH_MAX_PAYLOAD {
        return Err(format!(
            "payload is {} bytes; at most {WEBPUSH_MAX_PAYLOAD} fit",
            payload.len()
        ));
    }
    let shared = p256::ecdh::diffie_hellman(sender.to_nonzero_scalar(), receiver.as_affine());
    let sender_public = sender.public_key().to_encoded_point(false);
    let key_info = [b"WebPush: info\0", p256dh, sender_public.as_bytes()].concat();
    let ikm = hkdf::<32>(auth, shared.raw_secret_bytes(), &key_info);
    let cek = hkdf::<16>(salt, &ikm, b"Content-Encoding: aes128gcm\0");
    let nonce = hkdf::<12>(salt, &ikm, b"Content-Encoding: nonce\0");
    let record = [payload, &[2]].concat();
    let sealed = Aes128Gcm::new(&cek.into())
        .encrypt(&nonce.into(), record.as_slice())
        .map_err(|_| "aes128gcm failed")?;
    let mut out = Vec::with_capacity(86 + sealed.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&4096u32.to_be_bytes());
    out.push(65);
    out.extend_from_slice(sender_public.as_bytes());
    out.extend_from_slice(&sealed);
    Ok(out)
}

// ── TOTP ─────────────────────────────────────────────────────────────────────

/// RFC 4648 base32, as authenticator apps write secrets: case-insensitive,
/// spaces and `=` padding ignored. None for any other character.
fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut bits, mut nbits) = (0u32, 0u32);
    for c in text.chars().filter(|c| !c.is_whitespace() && *c != '=') {
        let v = match c.to_ascii_uppercase() {
            c @ 'A'..='Z' => c as u32 - 'A' as u32,
            c @ '2'..='7' => c as u32 - '2' as u32 + 26,
            _ => return None,
        };
        bits = (bits << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
            bits &= (1 << nbits) - 1;
        }
    }
    Some(out)
}

const TOTP_STEP_SECS: u64 = 30;

/// RFC 6238 / 4226: the 6-digit code for `secret` at time step `step`.
fn totp_code(secret: &[u8], step: u64) -> u32 {
    let mut mac = <Hmac<sha1::Sha1> as Mac>::new_from_slice(secret).expect("any key length");
    mac.update(&step.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = (hash[19] & 0x0f) as usize;
    let binary = u32::from_be_bytes([
        hash[offset],
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]) & 0x7fff_ffff;
    binary % 1_000_000
}

/// The step, of now and one either side, whose code is `code` (6 ASCII
/// digits), compared in constant time; None if none is.
fn totp_check_at(secret: &[u8], code: &str, now_secs: u64) -> Option<u64> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let step = now_secs / TOTP_STEP_SECS;
    let mut matched = None;
    for candidate in [step.saturating_sub(1), step, step + 1] {
        let want = format!("{:06}", totp_code(secret, candidate));
        let differs = want
            .bytes()
            .zip(code.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b));
        if differs == 0 && matched.is_none() {
            matched = Some(candidate);
        }
    }
    matched
}

// ── the verbs ────────────────────────────────────────────────────────────────

/// The arguments of a host call: one may come bare or as a 1-tuple, several
/// come as a tuple.
fn args(input: &Value) -> &[Value] {
    match input {
        Value::Tuple(args) => args,
        one => std::slice::from_ref(one),
    }
}

fn name_arg(input: &Value) -> Result<&str, String> {
    match args(input) {
        [Value::String(name)] => Ok(name),
        _ => Err("expected a key name".to_string()),
    }
}

/// A name and a list<u8>, as `sign`, `p256-sign` and `open` take.
fn name_and_bytes(input: &Value, verb: &str) -> Result<(String, Vec<u8>), String> {
    match args(input) {
        [Value::String(name), data] => data
            .as_bytes()
            .map(|data| (name.clone(), data.into_owned()))
            .ok_or_else(|| format!("{verb} expects a key name and bytes")),
        _ => Err(format!("{verb} expects a key name and bytes")),
    }
}

fn string(value: Result<String, String>) -> Result<Value, Value> {
    value.map(Value::String).map_err(Value::String)
}

fn bytes(value: Result<Vec<u8>, String>) -> Result<Value, Value> {
    // one buffer: the same list<u8> on the wire (packr Value::Bytes)
    value.map(Value::Bytes).map_err(Value::String)
}

/// One verb: what the host does for `input`, which is exactly what goes on the
/// chain beside it. Runs on the blocking pool (key files are read from disk).
fn call(keys: &KeysHandler, verb: &str, input: &Value) -> Result<Value, Value> {
    match verb {
        "key-new" => string(name_arg(input).and_then(|name| {
            let seed = random::<32>()?;
            let public = ed25519_public(&SigningKey::from_bytes(&seed));
            keys.store(Kind::Ed25519, name, &to_hex(&seed), public)
        })),
        "public" => string(
            name_arg(input)
                .and_then(|name| keys.load_ed25519(name))
                .map(|key| ed25519_public(&key)),
        ),
        "sign" => string(name_and_bytes(input, "sign").and_then(|(name, data)| {
            Ok(to_hex(&keys.load_ed25519(&name)?.sign(&data).to_bytes()))
        })),
        "list" => keys
            .list()
            .map(|names| Value::List {
                elem_type: theater::pack_bridge::ValueType::String,
                items: names.into_iter().map(Value::String).collect(),
            })
            .map_err(Value::String),
        "p256-key-new" => string(name_arg(input).and_then(|name| {
            let key = p256_random()?;
            let pem = key
                .to_pkcs8_pem(LineEnding::LF)
                .map_err(|error| format!("encoding p256 key '{name}': {error}"))?;
            keys.store(Kind::P256, name, &pem, p256_public(&key))
        })),
        "p256-public" => string(
            name_arg(input)
                .and_then(|name| keys.load_p256(name))
                .map(|key| p256_public(&key)),
        ),
        "p256-sign" => bytes(name_and_bytes(input, "p256-sign").and_then(|(name, data)| {
            // RFC 6979: the nonce comes from the key and the message, never
            // from the actor.
            let key = p256::ecdsa::SigningKey::from(keys.load_p256(&name)?);
            let signature: p256::ecdsa::Signature = key.sign(&data);
            Ok(signature.to_bytes().to_vec())
        })),
        "webpush-encrypt" => bytes(match args(input) {
            [Value::String(p256dh), Value::String(auth), payload] => (|| {
                let payload = payload.as_bytes().ok_or("webpush-encrypt expects bytes")?;
                let p256dh = BASE64URL
                    .decode(p256dh)
                    .map_err(|_| "p256dh is not base64url")?;
                let auth = BASE64URL
                    .decode(auth)
                    .map_err(|_| "auth is not base64url")?;
                webpush_encrypt(&p256dh, &auth, &payload, &p256_random()?, &random()?)
            })(),
            _ => Err("webpush-encrypt expects p256dh, auth and a payload".into()),
        }),
        "x25519-key-new" => string(name_arg(input).and_then(|name| {
            let secret = random::<32>()?;
            let public = x25519_public(&x25519_dalek::StaticSecret::from(secret));
            keys.store(Kind::X25519, name, &to_hex(&secret), public)
        })),
        "x25519-public" => string(
            name_arg(input)
                .and_then(|name| keys.load_x25519(name))
                .map(|secret| x25519_public(&secret)),
        ),
        "seal" => bytes(match args(input) {
            [Value::String(recipient), plaintext] => (|| {
                let plaintext = plaintext.as_bytes().ok_or("seal expects bytes")?;
                let recipient =
                    from_hex::<32>(recipient).ok_or("recipient is not a 32-byte hex public key")?;
                seal(
                    &recipient,
                    &plaintext,
                    &x25519_dalek::StaticSecret::from(random::<32>()?),
                )
            })(),
            _ => Err("seal expects a recipient public key and a plaintext".into()),
        }),
        "open" => bytes(name_and_bytes(input, "open").and_then(|(name, sealed)| {
            open(&keys.load_x25519(&name)?, &sealed).ok_or_else(|| "cannot open".to_string())
        })),
        "totp-check" => match args(input) {
            [Value::String(name), Value::String(code)] => keys
                .load_totp(name)
                .and_then(|secret| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_err(|_| "the clock is before 1970".to_string())?
                        .as_secs();
                    totp_check_at(&secret, code, now).ok_or_else(|| "wrong code".to_string())
                })
                .map(Value::U64)
                .map_err(Value::String),
            _ => Err(Value::String(
                "totp-check expects a secret name and a code".into(),
            )),
        },
        other => Err(Value::String(format!("keys has no verb '{other}'"))),
    }
}

/// Every verb, as `keys.pact` declares them.
const VERBS: [&str; 13] = [
    "key-new",
    "public",
    "sign",
    "list",
    "p256-key-new",
    "p256-public",
    "p256-sign",
    "webpush-encrypt",
    "x25519-key-new",
    "x25519-public",
    "seal",
    "open",
    "totp-check",
];

impl Handler for KeysHandler {
    fn create_instance(&self, config: Option<&HandlerConfig>) -> Box<dyn Handler> {
        let instance = match config {
            // A block this instance doesn't cover (only a caller skipping
            // check_child_config could pass one) or a malformed one grants
            // nothing, never more.
            Some(config) => {
                let keys = Grant::Some(self.block_grant(config).unwrap_or_default());
                KeysHandler {
                    dir: self.dir.clone(),
                    uses: keys.clone(),
                    delegates: keys,
                    from_block: true,
                }
            }
            None => KeysHandler {
                from_block: false,
                ..self.clone()
            },
        };
        Box::new(instance)
    }

    /// Called once per actor, right after `create_instance`, by the registry's
    /// `clone_with_configs` (for an actor the host starts and, through
    /// `narrow_with_configs`, for one another actor spawns), and never for the
    /// copies the registry makes to run an actor. So here an instance without
    /// a block is an actor's with no block: it may use and grant no keys,
    /// rather than inherit its spawner's. A path that skipped this call would
    /// leave a spawned child its spawner's keys, never more, and a host-started
    /// actor none (the template uses none).
    fn set_permissions(&mut self, _permissions: Option<&HandlerPermission>) {
        if !self.from_block {
            self.uses = Grant::Some(Vec::new());
            self.delegates = Grant::Some(Vec::new());
        }
    }

    fn check_child_config(&self, config: &HandlerConfig) -> Result<(), String> {
        self.block_grant(config).map(|_| ())
    }

    fn name(&self) -> &str {
        "keys"
    }

    fn imports(&self) -> Option<Vec<String>> {
        Some(vec![INTERFACE.to_string()])
    }

    fn exports(&self) -> Option<Vec<String>> {
        None
    }

    fn interface_hashes(&self) -> Vec<(String, TypeHash)> {
        self.interfaces()
            .iter()
            .map(|i| (i.name().to_string(), i.hash()))
            .collect()
    }

    fn interfaces(&self) -> Vec<InterfaceImpl> {
        vec![keys_interface()]
    }

    fn setup(
        &mut self,
        _actor_handle: ActorHandle,
        _actor_instance: SharedActorInstance,
        shutdown_receiver: ShutdownReceiver,
        _event_rx: theater::handler::HandlerEventReceiver,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        Box::pin(async move {
            // Nothing to hold or release: park until shutdown.
            let _shutdown_signal = shutdown_receiver.wait_for_shutdown().await;
            Ok(())
        })
    }

    fn register_host_functions(
        &mut self,
        imports: &mut HostImports,
        ctx: &mut HandlerContext,
    ) -> anyhow::Result<()> {
        if ctx.is_satisfied(INTERFACE) {
            return Ok(());
        }
        info!("Setting up keys host functions");
        for verb in VERBS {
            let keys = self.clone();
            imports.define(
                INTERFACE,
                verb,
                pact_result_host_fn(move |input: Value| {
                    let keys = keys.clone();
                    async move {
                        tokio::task::spawn_blocking(move || call(&keys, verb, &input))
                            .await
                            .unwrap_or_else(|error| Err(Value::String(format!("keys: {error}"))))
                    }
                }),
            );
        }
        ctx.mark_satisfied(INTERFACE);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
