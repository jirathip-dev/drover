use super::*;
use aes_gcm::aead::Aead;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::VerifyingKey;
use std::sync::Mutex;

// RFC 8291 Appendix A.
const PLAIN: &str = "When I grow up, I want to be a watermelon";
const AS_PRIVATE: &str = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
pub(crate) const UA_PRIVATE: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
const UA_PUBLIC: &str = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const SALT: &str = "DGv6ra1nlYgDCS1FRnbzlw";
pub(crate) const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";
const BODY: &str = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";

/// The user agent's side of RFC 8291, to read back what `encrypt` produced.
pub(crate) fn decrypt(body: &[u8], ua: &SecretKey, auth: &[u8]) -> Result<Vec<u8>> {
    let salt = body.get(..16).ok_or_else(|| anyhow!("short body"))?;
    let id_len = usize::from(*body.get(20).ok_or_else(|| anyhow!("short body"))?);
    let as_pub_raw = body.get(21..21 + id_len).ok_or_else(|| anyhow!("short body"))?;
    let ct = body.get(21 + id_len..).ok_or_else(|| anyhow!("short body"))?;
    let as_pub = PublicKey::from_sec1_bytes(as_pub_raw).map_err(|_| anyhow!("bad key id"))?;
    let shared = p256::ecdh::diffie_hellman(ua.to_nonzero_scalar(), as_pub.as_affine());
    let info = [b"WebPush: info\0".as_slice(), &public_bytes(ua), as_pub_raw].concat();
    let (mut ikm, mut cek, mut nonce) = ([0u8; 32], [0u8; 16], [0u8; 12]);
    hkdf(auth, shared.raw_secret_bytes().as_slice(), &info, &mut ikm)?;
    hkdf(salt, &ikm, b"Content-Encoding: aes128gcm\0", &mut cek)?;
    hkdf(salt, &ikm, b"Content-Encoding: nonce\0", &mut nonce)?;
    let mut pt = Aes128Gcm::new(&cek.into())
        .decrypt(&nonce.into(), ct)
        .map_err(|_| anyhow!("decrypt"))?;
    if pt.pop() != Some(2) {
        bail!("missing last-record delimiter");
    }
    Ok(pt)
}

#[test]
fn base64url_round_trips_and_accepts_standard_alphabet() -> Result<()> {
    for len in 0..40usize {
        let data: Vec<u8> = (0..len).map(|i| u8::try_from(i * 37 % 256).unwrap_or(0)).collect();
        let enc = b64url_encode(&data);
        assert!(!enc.contains('=') && !enc.contains('+') && !enc.contains('/'));
        assert_eq!(b64url_decode(&enc)?, data);
    }
    assert_eq!(b64url_encode(b"\xfb\xff"), "-_8");
    assert_eq!(b64url_decode("+/8=")?, b"\xfb\xff");
    assert!(b64url_decode("a").is_err());
    assert!(b64url_decode("ab$d").is_err());
    Ok(())
}

#[test]
fn rfc8291_vector_encrypts_and_decrypts_back() -> Result<()> {
    let eph = key_from_b64(AS_PRIVATE)?;
    let ua = key_from_b64(UA_PRIVATE)?;
    assert_eq!(public_bytes(&ua), b64url_decode(UA_PUBLIC)?);
    let salt: [u8; 16] = b64url_decode(SALT)?.try_into().map_err(|_| anyhow!("salt"))?;
    let auth = b64url_decode(AUTH)?;
    let body = encrypt(&b64url_decode(UA_PUBLIC)?, &auth, PLAIN.as_bytes(), &eph, &salt)?;
    assert_eq!(b64url_encode(&body), BODY, "RFC 8291 Appendix A");
    assert_eq!(decrypt(&body, &ua, &auth)?, PLAIN.as_bytes());
    assert!(
        decrypt(&body, &ua, &[0; 16]).is_err(),
        "a wrong auth secret does not decrypt"
    );
    Ok(())
}

#[test]
fn vapid_jwt_verifies_with_the_public_key() -> Result<()> {
    let k = generate_key()?;
    assert_eq!(key_from_b64(&key_to_b64(&k))?.to_bytes(), k.to_bytes());
    let token = jwt(
        &k,
        "https://web.push.apple.com/QGuQyavXutnMH",
        "mailto:owner@example.com",
        1_000,
    );
    let (msg, sig) = token.rsplit_once('.').ok_or_else(|| anyhow!("no signature"))?;
    let vk = VerifyingKey::from_sec1_bytes(&public_bytes(&k)).map_err(|_| anyhow!("vk"))?;
    let sig = Signature::from_slice(&b64url_decode(sig)?).map_err(|_| anyhow!("sig"))?;
    assert!(vk.verify(msg.as_bytes(), &sig).is_ok(), "ES256 signature verifies");
    let (h, c) = msg.split_once('.').ok_or_else(|| anyhow!("no claims"))?;
    let head: serde_json::Value = serde_json::from_slice(&b64url_decode(h)?)?;
    let claims: serde_json::Value = serde_json::from_slice(&b64url_decode(c)?)?;
    assert_eq!(head.get("alg").and_then(serde_json::Value::as_str), Some("ES256"));
    assert_eq!(
        claims,
        serde_json::json!({"aud": "https://web.push.apple.com", "exp": 1_000 + 12 * 3600, "sub": "mailto:owner@example.com"})
    );
    Ok(())
}

pub(crate) fn ua_subscription(ua: &SecretKey, endpoint: &str) -> PushSubscription {
    PushSubscription {
        endpoint: endpoint.into(),
        p256dh: b64url_encode(&public_bytes(ua)),
        auth: AUTH.into(),
        label: None,
        created_at: 0,
    }
}

#[test]
fn validate_rejects_bad_subscriptions() -> Result<()> {
    let ua = key_from_b64(UA_PRIVATE)?;
    assert!(validate(&ua_subscription(&ua, "https://push.example/ep")).is_ok());
    assert!(validate(&ua_subscription(&ua, "http://push.example/ep")).is_err());
    assert!(validate(&ua_subscription(&ua, "https://push.example/e p")).is_err());
    let mut bad_key = ua_subscription(&ua, "https://push.example/ep");
    bad_key.p256dh = b64url_encode(&[4u8; 65]);
    assert!(validate(&bad_key).is_err());
    let mut bad_auth = ua_subscription(&ua, "https://push.example/ep");
    bad_auth.auth = b64url_encode(&[1u8; 8]);
    assert!(validate(&bad_auth).is_err());
    Ok(())
}

#[test]
fn endpoint_targets_must_be_public() {
    for ok in [
        "https://fcm.googleapis.com/fcm/send/abc",
        "https://web.push.apple.com/QGx",
        "https://updates.push.services.mozilla.com/wpush/v2/x",
        "https://push.example:8443/x",
        "https://8.8.8.8/x",
        "https://[2606:4700::1111]/x",
    ] {
        assert!(Target::parse(ok).is_ok(), "{ok} refused");
    }
    for bad in [
        "http://push.example/x",
        "https://localhost/x",
        "https://LOCALHOST./x",
        "https://push.example./x",
        "https://rebind.attacker.example./x",
        "https://8.8.8.8./x",
        "https://printer.local/x",
        "https://metadata.google.internal/x",
        "https://intranet/x",
        "https://127.0.0.1/x",
        "https://127.1/x",
        "https://0x7f.1/x",
        "https://2130706433/x",
        "https://0.0.0.0/x",
        "https://10.1.2.3/x",
        "https://172.16.0.1/x",
        "https://192.168.1.1/x",
        "https://169.254.169.254/latest/meta-data/",
        "https://100.64.0.1/x",
        "https://[::1]/x",
        "https://[::ffff:127.0.0.1]/x",
        "https://[fd00::1]/x",
        "https://[fe80::1]/x",
        "https://user:pw@push.example/x",
        "https://push.example@127.0.0.1/x",
        "https://push%2eexample/x",
        "https://push.example:0/x",
        "https://push.example:99999/x",
        "https:///x",
    ] {
        assert!(Target::parse(bad).is_err(), "{bad} accepted");
    }
}

#[test]
fn pinned_host_is_the_name_curl_reads() -> Result<()> {
    // The pinned host must be the name curl reads from the URL, or curl skips `--resolve` and looks it up
    // again (a DNS-rebinding bypass). Only ASCII case may differ; curl matches `--resolve` case-insensitively.
    for url in [
        "https://Push.Example/x",
        "https://push.example:8443/x?y",
        "https://web.push.apple.com/QGx",
    ] {
        let t = Target::parse(url)?;
        let authority = url
            .trim_start_matches("https://")
            .split(['/', '?', '#'])
            .next()
            .unwrap_or_default();
        let url_host = authority.split(':').next().unwrap_or_default();
        assert!(
            t.host.eq_ignore_ascii_case(url_host),
            "{url}: pinned {} but curl sees {url_host}",
            t.host
        );
    }
    let t = Target::parse("https://[2606:4700::1111]:444/x?y")?;
    assert_eq!((t.host.as_str(), t.port), ("2606:4700::1111", 444));
    Ok(())
}

#[test]
fn resolve_refuses_non_public_addresses() -> Result<()> {
    // IP literals resolve without DNS, so this exercises the post-resolution check offline.
    let private = Target {
        host: "127.0.0.1".into(),
        port: 443,
    };
    assert!(private.resolve().is_err());
    let public = Target {
        host: "8.8.8.8".into(),
        port: 443,
    };
    assert_eq!(public.resolve()?, "8.8.8.8".parse::<std::net::IpAddr>()?);
    Ok(())
}

#[test]
fn deliver_skips_a_stored_internal_endpoint() -> Result<()> {
    let ua = key_from_b64(UA_PRIVATE)?;
    let vapid = generate_key()?;
    let transport = FakeTransport::default();
    let msg = PushMessage {
        title: "t".into(),
        body: "b".into(),
        url: "/".into(),
        tag: "x".into(),
    };
    let subs = [ua_subscription(&ua, "https://169.254.169.254/latest")];
    let report = deliver(&subs, &vapid, "mailto:a@example.com", 60, &msg, 0, &transport);
    assert_eq!((report.sent, report.errors.len()), (0, 1));
    assert!(transport.calls.lock().map_err(|_| anyhow!("poisoned"))?.is_empty());
    Ok(())
}

/// One recorded post: endpoint, headers, encrypted body.
pub(crate) type Call = (String, Vec<(String, String)>, Vec<u8>);

/// Records each post; answers with a status per endpoint.
#[derive(Default)]
pub(crate) struct FakeTransport {
    pub(crate) calls: Mutex<Vec<Call>>,
    pub(crate) status: Mutex<std::collections::HashMap<String, u16>>,
}

impl PushTransport for FakeTransport {
    fn post(&self, endpoint: &str, headers: &[(String, String)], body: &[u8]) -> Result<u16> {
        self.calls.lock().map_err(|_| anyhow!("poisoned"))?.push((
            endpoint.to_string(),
            headers.to_vec(),
            body.to_vec(),
        ));
        let status = self.status.lock().map_err(|_| anyhow!("poisoned"))?;
        Ok(status.get(endpoint).copied().unwrap_or(201))
    }
}

#[test]
fn deliver_encrypts_per_device_and_reports_gone_endpoints() -> Result<()> {
    let ua = key_from_b64(UA_PRIVATE)?;
    let vapid = generate_key()?;
    let subs = vec![
        ua_subscription(&ua, "https://push.example/live"),
        ua_subscription(&ua, "https://push.example/gone"),
        ua_subscription(&ua, "https://push.example/broken"),
    ];
    let fake = FakeTransport::default();
    {
        let mut st = fake.status.lock().map_err(|_| anyhow!("poisoned"))?;
        st.insert("https://push.example/gone".into(), 410);
        st.insert("https://push.example/broken".into(), 500);
    }
    let msg = PushMessage::for_escalation("demo", Escalation::RateLimit, "1 lane rate-limited");
    let report = deliver(&subs, &vapid, "mailto:o@example.com", 600, &msg, 1_000, &fake);
    assert_eq!(report.sent, 1);
    assert_eq!(report.gone, vec!["https://push.example/gone".to_string()]);
    assert_eq!(report.errors.len(), 1);

    let calls = fake.calls.lock().map_err(|_| anyhow!("poisoned"))?;
    let (endpoint, headers, body) = calls.first().ok_or_else(|| anyhow!("no call"))?;
    assert_eq!(endpoint, "https://push.example/live");
    let header = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    assert_eq!(header("Content-Encoding"), Some("aes128gcm"));
    assert_eq!(header("TTL"), Some("600"));
    assert!(header("Authorization").is_some_and(
        |v| v.starts_with("vapid t=") && v.ends_with(&format!("k={}", b64url_encode(&public_bytes(&vapid))))
    ));
    let plain = decrypt(body, &ua, &b64url_decode(AUTH)?)?;
    let got: PushMessage = serde_json::from_slice(&plain)?;
    assert_eq!(got, msg);
    assert_eq!(got.title, "demo is rate-limited");
    assert_eq!(got.url, "/#lanes");
    Ok(())
}

#[test]
fn ask_message_names_repo_and_issue() {
    let ask = AskRecord {
        id: "q7".into(),
        repo: "demo".into(),
        issue: Some(4),
        kind: "escalate".into(),
        question: "Merge anyway?".into(),
        options: vec![],
        status: "open".into(),
        answer: None,
        answered_by: None,
        created_at: 0,
        answered_at: None,
        images: vec![],
    };
    let m = PushMessage::for_ask(&ask);
    assert_eq!(m.title, "demo#4 needs you");
    assert_eq!(m.body, "Merge anyway?");
    assert_eq!(m.tag, "ask-q7");
    let fleet = PushMessage::for_ask(&AskRecord { issue: None, ..ask });
    assert_eq!(fleet.title, "demo needs you");
}

#[test]
fn long_ask_is_truncated_to_fit_one_push_record() -> Result<()> {
    let ua = key_from_b64(UA_PRIVATE)?;
    let vapid = generate_key()?;
    let subs = vec![ua_subscription(&ua, "https://push.example/live")];
    let fake = FakeTransport::default();
    let msg = PushMessage {
        title: "demo#4 needs you".into(),
        body: "x".repeat(10 * 1024),
        url: "/#queue".into(),
        tag: "ask-q7".into(),
    };
    let report = deliver(&subs, &vapid, "mailto:o@example.com", 600, &msg, 1_000, &fake);
    assert_eq!(report.sent, 1, "errors: {:?}", report.errors);
    let calls = fake.calls.lock().map_err(|_| anyhow!("poisoned"))?;
    let (_, _, body) = calls.first().ok_or_else(|| anyhow!("no call"))?;
    assert!(body.len() <= 4096, "push body is {} bytes", body.len());
    let got: PushMessage = serde_json::from_slice(&decrypt(body, &ua, &b64url_decode(AUTH)?)?)?;
    assert!(got.body.ends_with('…'));
    assert!(got.body.len() < msg.body.len());
    assert_eq!((got.title, got.url, got.tag), (msg.title, msg.url, msg.tag));
    Ok(())
}

#[test]
fn payload_cut_respects_char_boundaries_and_json_escaping() -> Result<()> {
    for unit in ["é", "日本", "🦀", "\"", "\n", "\u{1}"] {
        let msg = PushMessage {
            title: "t".into(),
            body: unit.repeat(5000),
            url: "/".into(),
            tag: "x".into(),
        };
        let out = payload(&msg)?;
        assert!(out.len() <= MAX_PLAINTEXT, "{unit:?}: {} bytes", out.len());
        let got: PushMessage = serde_json::from_slice(&out)?;
        assert!(got.body.ends_with('…'), "{unit:?}");
        assert!(
            got.body.trim_end_matches('…').chars().all(|c| unit.contains(c)),
            "{unit:?}"
        );
    }
    let short = PushMessage::for_escalation("demo", Escalation::Recovery, "short");
    assert_eq!(payload(&short)?, serde_json::to_vec(&short)?);
    Ok(())
}

#[test]
fn encrypt_refuses_oversized_plaintext() -> Result<()> {
    let ua = key_from_b64(UA_PRIVATE)?;
    let p256dh = public_bytes(&ua);
    let auth = b64url_decode(AUTH)?;
    let eph = generate_key()?;
    let fits = encrypt(&p256dh, &auth, &[b'a'; MAX_PLAINTEXT], &eph, &[0; 16])?;
    assert_eq!(fits.len(), 4096);
    assert!(encrypt(&p256dh, &auth, &[b'a'; MAX_PLAINTEXT + 1], &eph, &[0; 16]).is_err());
    Ok(())
}

#[test]
fn curl_never_globs_and_pins_only_dns_names() -> Result<()> {
    let flag = |args: &[String], f: &str| args.iter().position(|a| a == f);
    let value = |args: &[String], f: &str| flag(args, f).and_then(|i| args.get(i + 1)).cloned();

    let glob = "https://push.example/[1-100000]";
    let ip: IpAddr = "203.0.113.9".parse()?;
    let args = curl_args(&Target::parse(glob)?, Some(ip), glob, &[]);
    assert!(
        flag(&args, "--globoff").is_some(),
        "a `[1-N]` endpoint must not fan out: {args:?}"
    );
    assert_eq!(args.last().map(String::as_str), Some(glob));
    assert_eq!(
        value(&args, "--resolve").as_deref(),
        Some("push.example:443:203.0.113.9")
    );

    let v6: IpAddr = "2606:4700::1111".parse()?;
    let args = curl_args(
        &Target::parse("https://push.example:8443/x")?,
        Some(v6),
        "https://push.example:8443/x",
        &[],
    );
    assert_eq!(
        value(&args, "--resolve").as_deref(),
        Some("push.example:8443:[2606:4700::1111]")
    );

    // An IP-literal host (already checked public) gets no `--resolve`, which curl can't parse for bare IPv6.
    let literal = "https://[2606:4700::1111]/x";
    let args = curl_args(&Target::parse(literal)?, None, literal, &[]);
    assert!(flag(&args, "--resolve").is_none(), "{args:?}");
    Ok(())
}

#[test]
fn validate_rejects_a_compressed_p256dh() -> Result<()> {
    let ua = key_from_b64(UA_PRIVATE)?;
    let mut sub = ua_subscription(&ua, "https://push.example/ep");
    sub.p256dh = b64url_encode(ua.public_key().to_sec1_point(true).as_bytes());
    assert!(validate(&sub).is_err(), "RFC 8291 needs the uncompressed 65-byte key");
    Ok(())
}
