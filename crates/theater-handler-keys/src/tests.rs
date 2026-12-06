use super::*;

use std::os::unix::fs::PermissionsExt;

use theater::handler::HandlerRegistry;

fn hex(text: &str) -> Vec<u8> {
    from_hex::<32>(text).unwrap().to_vec()
}

fn b64(text: &str) -> Vec<u8> {
    BASE64URL.decode(text).unwrap()
}

fn data(bytes: &[u8]) -> Value {
    Value::Bytes(bytes.to_vec())
}

fn tuple(values: Vec<Value>) -> Value {
    Value::Tuple(values)
}

fn name(n: &str) -> Value {
    Value::String(n.to_string())
}

/// A host template over a fresh key directory.
fn template() -> (tempfile::TempDir, KeysHandler) {
    let dir = tempfile::tempdir().unwrap();
    let keys = KeysHandler::new(KeysHandlerConfig {
        dir: Some(dir.path().join("keys")),
    });
    (dir, keys)
}

/// An actor granted every key (`keys = ["*"]`) over a fresh key directory.
fn host() -> (tempfile::TempDir, KeysHandler) {
    let (dir, template) = template();
    let every = Grant::Some(vec!["*".to_string()]);
    let keys = KeysHandler {
        uses: every.clone(),
        delegates: every,
        from_block: true,
        ..template
    };
    (dir, keys)
}

fn block(keys: &[&str]) -> HandlerConfig {
    #[derive(Serialize)]
    struct Block {
        keys: Vec<String>,
    }
    HandlerConfig::new(
        "keys",
        Block {
            keys: keys.iter().map(|k| k.to_string()).collect(),
        },
    )
}

fn ok_string(value: Result<Value, Value>) -> String {
    match value {
        Ok(Value::String(s)) => s,
        other => panic!("expected an ok string, got {other:?}"),
    }
}

fn err_string(value: Result<Value, Value>) -> String {
    match value {
        Err(Value::String(s)) => s,
        other => panic!("expected an err string, got {other:?}"),
    }
}

// ── names and grants ─────────────────────────────────────────────────────────

#[test]
fn names_refuse_empty_dotted_and_path_like() {
    for good in ["a", "id.colin", "server3-node", "x_1", &"k".repeat(64)] {
        assert!(valid_name(good), "{good} should be valid");
    }
    for bad in [
        "",
        ".",
        "..",
        ".hidden",
        "a/b",
        "../a",
        "a b",
        "a\0",
        &"k".repeat(65),
    ] {
        assert!(!valid_name(bad), "{bad:?} should be refused");
    }
    assert!(valid_entry("*") && valid_entry("id.*") && valid_entry("a"));
    assert!(!valid_entry("*a") && !valid_entry(".*") && !valid_entry(""));
}

#[test]
fn prefix_coverage_is_exact() {
    // lux's cases: "ab*" within "a*", "a*" not within "ab*", "*" covers all.
    assert!(covers("a*", "ab*"));
    assert!(!covers("ab*", "a*"));
    assert!(covers("*", "ab*") && covers("*", "*") && covers("*", "anything"));
    assert!(covers("a*", "a") && covers("a*", "abc"));
    assert!(covers("a", "a") && !covers("a", "ab") && !covers("a", "a*"));
    assert!(!covers("id.*", "login") && !covers("id.t", "id.transit"));

    let spawner = |grant: &[&str]| KeysHandler {
        dir: None,
        uses: Grant::Some(grant.iter().map(|g| g.to_string()).collect()),
        delegates: Grant::Some(grant.iter().map(|g| g.to_string()).collect()),
        from_block: true,
    };
    assert!(spawner(&["a*"])
        .check_child_config(&block(&["ab*"]))
        .is_ok());
    assert_eq!(
        spawner(&["ab*"])
            .check_child_config(&block(&["a*"]))
            .unwrap_err(),
        "keys: 'a*' is not in the spawner's keys"
    );
    assert!(spawner(&["*"]).check_child_config(&block(&["*"])).is_ok());
    assert!(spawner(&["a"]).check_child_config(&block(&["*"])).is_err());
    assert!(spawner(&[]).check_child_config(&block(&[])).is_ok());
    assert!(spawner(&["*"])
        .check_child_config(&block(&[".x"]))
        .unwrap_err()
        .contains("bad entry '.x'"));
    // Only `keys`: a block can't name a directory.
    let with_dir = HandlerConfig::new(
        "keys",
        KeysHandlerConfig {
            dir: Some("/tmp".into()),
        },
    );
    assert!(spawner(&["*"]).check_child_config(&with_dir).is_err());
}

// ── grants through the real registry ─────────────────────────────────────────

/// The keys handler among `registry`'s handlers, as an actor's setup gets them
/// (`get_handlers`, a copy of each), with its host functions registered.
async fn call_through(registry: &HandlerRegistry, verb: &str, input: Value) -> Value {
    let mut handlers = registry.get_handlers();
    let keys = handlers
        .iter_mut()
        .find(|h| h.name() == "keys")
        .expect("a keys handler");
    let mut imports = HostImports::new();
    keys.register_host_functions(&mut imports, &mut HandlerContext::new())
        .unwrap();
    let import = imports
        .imports()
        .iter()
        .find(|i| i.function == verb)
        .expect("the verb is registered");
    (import.func)(input).await.unwrap()
}

fn granted(result: &Value) -> bool {
    match result {
        Value::Result { value: Ok(_), .. } => true,
        Value::Result {
            value: Err(error), ..
        } => {
            assert_eq!(
                **error,
                Value::String("key 'a' is not granted to this actor".into()),
                "a refusal for another reason"
            );
            false
        }
        other => panic!("not a result: {other:?}"),
    }
}

#[tokio::test]
async fn no_block_no_keys_for_host_started_and_spawned_actors() {
    let (dir, template) = template();
    let maker = KeysHandler::new(KeysHandlerConfig {
        dir: Some(dir.path().join("keys")),
    });
    let maker = KeysHandler {
        uses: Grant::Some(vec!["a".into()]),
        ..maker
    };
    ok_string(call(&maker, "key-new", &name("a")));
    let mut host = HandlerRegistry::new();
    host.register(template);

    // Fail closed: the host's own copies (get_handlers, as an actor's setup
    // calls it, with no clone_with_configs and so no set_permissions) can
    // sign nothing and make nothing (lux, PR 277).
    let sign = tuple(vec![name("a"), data(b"m")]);
    assert!(!granted(&call_through(&host, "sign", sign.clone()).await));
    assert!(!granted(&call_through(&host, "public", name("a")).await));
    let made = call_through(&host, "key-new", name("b")).await;
    assert!(
        matches!(&made, Value::Result { value: Err(e), .. } if **e == name("key 'b' is not granted to this actor")),
        "{made:?}"
    );

    // Host-started: with a block, the key; without one, nothing (wisp-crypto
    // gave every key here).
    let with = host.clone_with_configs(&[block(&["a*"])], None);
    assert!(granted(&call_through(&with, "public", name("a")).await));
    let without = host.clone_with_configs(&[], None);
    assert!(!granted(&call_through(&without, "public", name("a")).await));

    // Spawned (narrow_with_configs, from the spawner's own handlers): a block
    // within the spawner's gets its keys; no block gets none, rather than the
    // spawner's as other handlers inherit.
    let child = with.narrow_with_configs(&[block(&["a"])], None).unwrap();
    assert!(granted(&call_through(&child, "public", name("a")).await));
    let bare_child = with.narrow_with_configs(&[], None).unwrap();
    assert!(!granted(
        &call_through(&bare_child, "public", name("a")).await
    ));

    // A grandchild from the copies the runtime keeps for an actor's children
    // (`registry.clone()`): the same.
    let copies = child.clone();
    assert!(granted(&call_through(&copies, "public", name("a")).await));
    let grandchild = copies.narrow_with_configs(&[], None).unwrap();
    assert!(!granted(
        &call_through(&grandchild, "public", name("a")).await
    ));

    // Widening is refused at spawn, naming the entry.
    let narrow = host.clone_with_configs(&[block(&["b"])], None);
    let Err(refused) = narrow.narrow_with_configs(&[block(&["a"])], None) else {
        panic!("a widening block was admitted");
    };
    assert!(
        refused.contains("keys: 'a' is not in the spawner's keys"),
        "{refused}"
    );
}

// ── the verbs ────────────────────────────────────────────────────────────────

#[test]
fn key_new_never_overwrites_and_files_are_private() {
    let (_dir, keys) = host();
    let public = ok_string(call(&keys, "key-new", &name("a")));
    let again = err_string(call(&keys, "key-new", &name("a")));
    assert_eq!(again, "key 'a' exists");
    assert_eq!(ok_string(call(&keys, "public", &name("a"))), public);

    ok_string(call(&keys, "p256-key-new", &name("a")));
    assert_eq!(
        err_string(call(&keys, "p256-key-new", &name("a"))),
        "p256 key 'a' exists"
    );
    ok_string(call(&keys, "x25519-key-new", &name("a")));
    assert_eq!(
        err_string(call(&keys, "x25519-key-new", &name("a"))),
        "x25519 key 'a' exists"
    );

    let dir = keys.dir.clone().unwrap();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    for file in ["a.key", "a.p256", "a.x25519"] {
        assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
    }
    // No temporary file is left behind.
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
}

#[test]
fn sign_verifies_and_list_shows_granted_ed25519_names() {
    let (_dir, keys) = host();
    let public = ok_string(call(&keys, "key-new", &name("id.a")));
    ok_string(call(&keys, "key-new", &name("id.b")));
    ok_string(call(&keys, "key-new", &name("other")));
    let signature = ok_string(call(
        &keys,
        "sign",
        &tuple(vec![name("id.a"), data(b"msg")]),
    ));
    let verifying = ed25519_dalek::VerifyingKey::from_bytes(&from_hex(&public).unwrap()).unwrap();
    verifying
        .verify_strict(
            b"msg",
            &ed25519_dalek::Signature::from_bytes(&from_hex(&signature).unwrap()),
        )
        .unwrap();

    let narrowed = KeysHandler {
        uses: Grant::Some(vec!["id.*".into()]),
        delegates: Grant::Some(vec!["id.*".into()]),
        from_block: true,
        ..keys.clone()
    };
    assert_eq!(
        call(&narrowed, "list", &tuple(vec![])),
        Ok(Value::List {
            elem_type: theater::pack_bridge::ValueType::String,
            items: vec![name("id.a"), name("id.b")],
        })
    );
    assert!(err_string(call(
        &narrowed,
        "sign",
        &tuple(vec![name("other"), data(b"m")])
    ))
    .contains("not granted"));
}

#[test]
fn p256_sign_is_deterministic_es256() {
    use p256::ecdsa::signature::Verifier;
    let (_dir, keys) = host();
    let public = ok_string(call(&keys, "p256-key-new", &name("vapid")));
    let input = tuple(vec![name("vapid"), data(b"header.claims")]);
    let first = call(&keys, "p256-sign", &input).unwrap();
    let second = call(&keys, "p256-sign", &input).unwrap();
    // RFC 6979: the same key and message give the same nonce, so the same
    // signature; nothing from the actor goes into the nonce.
    assert_eq!(first, second);
    let raw = first.as_bytes().unwrap().into_owned();
    assert_eq!(raw.len(), 64);
    let point = p256::PublicKey::from_sec1_bytes(&b64(&public)).unwrap();
    p256::ecdsa::VerifyingKey::from(point)
        .verify(
            b"header.claims",
            &p256::ecdsa::Signature::from_slice(&raw).unwrap(),
        )
        .unwrap();
}

// RFC 7748 section 6.1.
const ALICE_PRIVATE: &str = "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a";
const ALICE_PUBLIC: &str = "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a";
const BOB_PRIVATE: &str = "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb";
const BOB_PUBLIC: &str = "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f";
const SHARED: &str = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";

fn x25519_key(text: &str) -> x25519_dalek::StaticSecret {
    x25519_dalek::StaticSecret::from(from_hex::<32>(text).unwrap())
}

#[test]
fn sealed_boxes_are_wisp_crypto_s_format() {
    // The same box wisp-crypto's test writes out by hand, so boxes already
    // sealed (to private's key, say) open here.
    let bob_public = from_hex::<32>(BOB_PUBLIC).unwrap();
    let sealed = seal(&bob_public, b"hello", &x25519_key(ALICE_PRIVATE)).unwrap();
    let salt = [hex(ALICE_PUBLIC), hex(BOB_PUBLIC)].concat();
    let key = hkdf::<32>(&salt, &hex(SHARED), b"wisp sealed box v1");
    let body = ChaCha20Poly1305::new(&key.into())
        .encrypt(&[0; 12].into(), &b"hello"[..])
        .unwrap();
    assert_eq!(sealed, [hex(ALICE_PUBLIC), body].concat());
    assert_eq!(open(&x25519_key(BOB_PRIVATE), &sealed).unwrap(), b"hello");
}

#[test]
fn seal_and_open_through_the_verbs() {
    let (_dir, keys) = host();
    let public = ok_string(call(&keys, "x25519-key-new", &name("inbox")));
    assert_eq!(
        ok_string(call(&keys, "x25519-public", &name("inbox"))),
        public
    );
    let sealed = call(&keys, "seal", &tuple(vec![name(&public), data(b"secret")])).unwrap();
    let opened = call(&keys, "open", &tuple(vec![name("inbox"), sealed.clone()])).unwrap();
    assert_eq!(opened.as_bytes().unwrap().as_ref(), b"secret");
    // A fresh ephemeral key every time.
    let again = call(&keys, "seal", &tuple(vec![name(&public), data(b"secret")])).unwrap();
    assert_ne!(sealed, again);
    // Tampered, or for another key: refused.
    let mut bad = sealed.as_bytes().unwrap().into_owned();
    *bad.last_mut().unwrap() ^= 1;
    assert_eq!(
        err_string(call(&keys, "open", &tuple(vec![name("inbox"), data(&bad)]))),
        "cannot open"
    );
    ok_string(call(&keys, "x25519-key-new", &name("other")));
    assert_eq!(
        err_string(call(&keys, "open", &tuple(vec![name("other"), sealed]))),
        "cannot open"
    );
}

// RFC 8291 section 5 and appendix A.
const UA_PUBLIC: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
const MESSAGE: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";
const PLAINTEXT: &[u8] = b"When I grow up, I want to be a watermelon";

#[test]
fn webpush_matches_rfc_8291() {
    let sender = p256::SecretKey::from_slice(&b64(AS_PRIVATE)).unwrap();
    let salt: [u8; 16] = b64(SALT).try_into().unwrap();
    let got = webpush_encrypt(&b64(UA_PUBLIC), &b64(AUTH), PLAINTEXT, &sender, &salt).unwrap();
    assert_eq!(BASE64URL.encode(&got), MESSAGE);
    // Through the verb: a fresh key and salt, the same shape.
    let (_dir, keys) = host();
    let input = tuple(vec![name(UA_PUBLIC), name(AUTH), data(PLAINTEXT)]);
    let message = call(&keys, "webpush-encrypt", &input).unwrap();
    assert_eq!(message.as_bytes().unwrap().len(), b64(MESSAGE).len());
}

// ── nothing secret on the chain ──────────────────────────────────────────────

/// Every form a secret could take in a recorded value.
fn forms(secret: &[u8]) -> Vec<Vec<u8>> {
    let standard = base64::engine::general_purpose::STANDARD;
    vec![
        secret.to_vec(),
        to_hex(secret).into_bytes(),
        to_hex(secret).to_uppercase().into_bytes(),
        BASE64URL.encode(secret).into_bytes(),
        standard.encode(secret).into_bytes(),
    ]
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// What the chain records for one call: the HostFunctionCall event's bytes,
/// as the recording interceptor encodes them (interceptor.rs).
fn recorded(verb: &str, input: &Value, output: &Result<Value, Value>) -> Vec<u8> {
    let output = match output {
        Ok(v) => Value::Result {
            ok_type: v.infer_type(),
            err_type: theater::pack_bridge::ValueType::Tuple(vec![]),
            value: Ok(Box::new(v.clone())),
        },
        Err(v) => Value::Result {
            ok_type: theater::pack_bridge::ValueType::Tuple(vec![]),
            err_type: v.infer_type(),
            value: Err(Box::new(v.clone())),
        },
    };
    theater::events::encode_host_function_call(INTERFACE, verb, input, &output).unwrap()
}

fn assert_absent(event: &[u8], secret: &[u8], what: &str) {
    for form in forms(secret) {
        assert!(!contains(event, &form), "{what} is in a recorded event");
    }
}

#[test]
fn no_key_or_ephemeral_secret_is_ever_recorded() {
    let (_dir, keys) = host();
    let dir = keys.dir.clone().unwrap();
    let mut events = Vec::new();
    let mut run = |verb: &str, input: Value| {
        let output = call(&keys, verb, &input);
        events.push(recorded(verb, &input, &output));
        output
    };

    // Every verb, on keys made here.
    run("key-new", name("ed")).unwrap();
    run("public", name("ed")).unwrap();
    run("sign", tuple(vec![name("ed"), data(b"m")])).unwrap();
    run("list", tuple(vec![])).unwrap();
    run("p256-key-new", name("vapid")).unwrap();
    run("p256-public", name("vapid")).unwrap();
    run("p256-sign", tuple(vec![name("vapid"), data(b"m")])).unwrap();
    let ua = p256_random().unwrap();
    let ua_public = p256_public(&ua);
    run(
        "webpush-encrypt",
        tuple(vec![name(&ua_public), name(AUTH), data(b"push")]),
    )
    .unwrap();
    let x_public = ok_string(run("x25519-key-new", name("box")));
    run("x25519-public", name("box")).unwrap();
    let sealed = run("seal", tuple(vec![name(&x_public), data(b"m")])).unwrap();
    run("open", tuple(vec![name("box"), sealed])).unwrap();
    fs::write(dir.join("login.totp"), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let code = format!("{:06}", totp_code(b"12345678901234567890", now / 30));
    run("totp-check", tuple(vec![name("login"), name(&code)])).unwrap();
    assert_eq!(events.len(), VERBS.len());

    // The keys' secrets, read from their files: in no form, in no event.
    let ed_seed = from_hex::<32>(fs::read_to_string(dir.join("ed.key")).unwrap().trim()).unwrap();
    let pem = fs::read_to_string(dir.join("vapid.p256")).unwrap();
    let p256_scalar = p256::SecretKey::from_pkcs8_pem(&pem).unwrap().to_bytes();
    let pem_body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let x_secret =
        from_hex::<32>(fs::read_to_string(dir.join("box.x25519")).unwrap().trim()).unwrap();
    for event in &events {
        assert_absent(event, b"12345678901234567890", "the totp secret");
        assert!(
            !contains(event, b"GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"),
            "the totp secret as base32"
        );
        assert_absent(event, &ed_seed, "the ed25519 seed");
        assert_absent(event, &p256_scalar, "the p256 scalar");
        assert!(!contains(event, pem_body.as_bytes()), "the p256 PEM");
        assert_absent(event, &x_secret, "the x25519 secret");
    }

    // Seal's ephemeral key, drawn the way the verb draws it: what is recorded
    // (the box) holds its public half only.
    let ephemeral = random::<32>().unwrap();
    let recipient = from_hex::<32>(&x_public).unwrap();
    let boxed = seal(
        &recipient,
        b"m",
        &x25519_dalek::StaticSecret::from(ephemeral),
    )
    .unwrap();
    let input = tuple(vec![name(&x_public), data(b"m")]);
    let event = recorded("seal", &input, &Ok(Value::Bytes(boxed)));
    assert_absent(&event, &ephemeral, "seal's ephemeral secret");

    // webpush-encrypt's ephemeral key: likewise. Its salt is in the record's
    // header by RFC 8188 (the push service reads it), so it is public by design.
    let sender = p256_random().unwrap();
    let salt = random::<16>().unwrap();
    let message = webpush_encrypt(&b64(&ua_public), &b64(AUTH), b"push", &sender, &salt).unwrap();
    assert_eq!(&message[..16], &salt);
    let input = tuple(vec![name(&ua_public), name(AUTH), data(b"push")]);
    let event = recorded("webpush-encrypt", &input, &Ok(Value::Bytes(message)));
    assert_absent(&event, &sender.to_bytes(), "webpush's ephemeral secret");
}

// RFC 6238 appendix B, SHA-1: the ASCII secret "12345678901234567890"; the
// 8-digit codes there, taken to 6 digits (the last six).
#[test]
fn totp_matches_rfc_6238() {
    let secret = b"12345678901234567890";
    for (time, code) in [
        (59u64, 287082u32),
        (1111111109, 81804),
        (1111111111, 50471),
        (1234567890, 5924),
        (2000000000, 279037),
    ] {
        assert_eq!(totp_code(secret, time / 30), code, "at {time}");
    }
    // One step of drift either way, never two; the step matched is answered.
    let now = 1234567890;
    let step = now / 30;
    let at = |s: u64| format!("{:06}", totp_code(secret, s));
    assert_eq!(totp_check_at(secret, &at(step), now), Some(step));
    assert_eq!(totp_check_at(secret, &at(step - 1), now), Some(step - 1));
    assert_eq!(totp_check_at(secret, &at(step + 1), now), Some(step + 1));
    assert_eq!(totp_check_at(secret, &at(step - 2), now), None);
    assert_eq!(totp_check_at(secret, &at(step + 2), now), None);
    for bad in ["", "12345", "1234567", "12345a", " 05924"] {
        assert_eq!(totp_check_at(secret, bad, now), None, "{bad:?}");
    }
}

#[test]
fn base32_reads_authenticator_secrets() {
    // RFC 4648 section 10.
    assert_eq!(base32_decode("MZXW6YTBOI======").unwrap(), b"foobar");
    assert_eq!(base32_decode("mzxw 6ytb oi").unwrap(), b"foobar");
    assert_eq!(
        base32_decode("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap(),
        b"12345678901234567890"
    );
    assert!(base32_decode("MZXW6YTB0I").is_none()); // a zero is not base32
}

#[test]
fn totp_check_through_the_verb() {
    let (_dir, keys) = host();
    let dir = keys.dir.clone().unwrap();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("login.totp"), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ\n").unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let code = format!("{:06}", totp_code(b"12345678901234567890", now / 30));
    let got = call(
        &keys,
        "totp-check",
        &tuple(vec![name("login"), name(&code)]),
    )
    .unwrap();
    assert!(matches!(got, Value::U64(step) if step + 1 >= now / 30 && step <= now / 30 + 1));
    let wrong = format!("{:06}", (code.parse::<u32>().unwrap() + 1) % 1_000_000);
    assert_eq!(
        err_string(call(
            &keys,
            "totp-check",
            &tuple(vec![name("login"), name(&wrong)])
        )),
        "wrong code"
    );
    assert_eq!(
        err_string(call(
            &keys,
            "totp-check",
            &tuple(vec![name("none"), name(&code)])
        )),
        "no totp secret named 'none'"
    );
    let narrowed = KeysHandler {
        uses: Grant::Some(vec!["other".into()]),
        ..keys.clone()
    };
    assert!(err_string(call(
        &narrowed,
        "totp-check",
        &tuple(vec![name("login"), name(&code)])
    ))
    .contains("not granted"));
}

#[test]
fn verbs_match_the_pact() {
    let iface = keys_interface();
    assert_eq!(iface.name(), INTERFACE);
    let mut declared: Vec<&str> = iface.signatures().iter().map(|s| s.name.as_str()).collect();
    let mut ours = VERBS.to_vec();
    declared.sort();
    ours.sort();
    assert_eq!(declared, ours);
}
