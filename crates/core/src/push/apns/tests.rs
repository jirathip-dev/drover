use super::*;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::VerifyingKey;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

const PKCS8: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg";
const ALERT: &str = "aa";

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub path: String,
    pub headers: HashMap<String, String>,
    pub raw: String,
    pub body: Value,
}

impl Request {
    pub(crate) fn text(&self, pointer: &str) -> &str {
        self.body.pointer(pointer).and_then(Value::as_str).unwrap_or_default()
    }

    pub(crate) fn event(&self) -> &str {
        self.text("/payload/aps/event")
    }
}

type Answers = Arc<Mutex<HashMap<String, (u16, &'static str)>>>;

pub(crate) struct FakeRelay {
    pub url: String,
    pub key_file: PathBuf,
    seen: Arc<Mutex<Vec<Request>>>,
    answers: Answers,
    dir: PathBuf,
}

impl Drop for FakeRelay {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

impl FakeRelay {
    pub(crate) fn start(name: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("drover-apns-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let key_file = dir.join("identity.pem");
        std::fs::write(&key_file, pem(&identity()?))?;
        std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/push", listener.local_addr()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let answers = Answers::default();
        let (log, replies) = (Arc::clone(&seen), Arc::clone(&answers));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                drop(serve(stream, &log, &replies));
            }
        });
        Ok(Self {
            url,
            key_file,
            seen,
            answers,
            dir,
        })
    }

    pub(crate) fn config(&self) -> ApnsConfig {
        ApnsConfig {
            enabled: true,
            relay_url: Some(self.url.clone()),
            bundle_id: Some("com.example.drover".into()),
            app_identity_key_file: Some(self.key_file.clone()),
        }
    }

    pub(crate) fn answer(&self, token: &str, status: u16, body: &'static str) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(token.to_string(), (status, body));
    }

    pub(crate) fn take(&self) -> Vec<Request> {
        std::mem::take(&mut *self.seen.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn serve(mut stream: TcpStream, seen: &Mutex<Vec<Request>>, answers: &Answers) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split(' ').nth(1).unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim().split_once(':') else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }
    let len = headers.get("content-length").map_or(Ok(0), |n| n.parse())?;
    let mut raw = vec![0; len];
    reader.read_exact(&mut raw)?;
    let raw = String::from_utf8(raw)?;
    let body: Value = serde_json::from_str(&raw)?;
    let token = body
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    seen.lock().unwrap_or_else(PoisonError::into_inner).push(Request {
        path,
        headers,
        raw,
        body,
    });
    let (status, said) = answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&token)
        .copied()
        .unwrap_or((200, ""));
    write!(
        stream,
        "HTTP/1.1 {status} Fake\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{said}",
        said.len()
    )?;
    Ok(())
}

fn identity() -> Result<SecretKey> {
    super::super::key_from_b64(super::super::tests::UA_PRIVATE)
}

fn pem(key: &SecretKey) -> String {
    let mut der = b64url_decode(PKCS8.lines().nth(1).unwrap_or_default()).unwrap_or_default();
    der.extend_from_slice(&key.to_bytes());
    der.extend_from_slice(&[0xa1, 0x44, 0x03, 0x42, 0x00]);
    der.extend_from_slice(&super::super::public_bytes(key));
    format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        b64url_encode(&der)
    )
}

pub(crate) fn token(kind: TokenKind, fill: &str, device: &str) -> ApnsToken {
    ApnsToken {
        token: fill.repeat(32),
        env: ApnsEnv::Production,
        kind,
        device_id: Some(device.to_string()),
        activity_id: (kind == TokenKind::Update).then(|| format!("activity-{fill}")),
        pinned: false,
    }
}

fn row(kind: TokenKind, sent: Option<&str>, sent_at: i64) -> TokenRow {
    TokenRow {
        token: token(kind, ALERT, "phone"),
        registered_at: 0,
        sent: sent.map(ToString::to_string),
        sent_at,
    }
}

#[test]
fn relay_requests_are_signed_and_follow_the_documented_envelope() -> Result<()> {
    let fake = FakeRelay::start("envelope")?;
    let relay = Relay::open(&fake.config())?.ok_or_else(|| anyhow!("relay off"))?;
    let mut to = token(TokenKind::Alert, ALERT, "phone");
    to.env = ApnsEnv::Sandbox;
    let push = Push::alert(&Alert::Ask("q7".into()), 60, 1_000);
    assert_eq!(relay.send(&to, &push, 1_234)?, Outcome::Sent);

    let seen = fake.take();
    let got = seen.first().ok_or_else(|| anyhow!("nothing sent"))?;
    assert_eq!(got.path, "/push");
    assert_eq!(
        got.body,
        json!({
            "token": ALERT.repeat(32),
            "env": "sandbox",
            "topic": "com.example.drover",
            "push_type": "alert",
            "priority": 10,
            "expiration": 1_060,
            "collapse_id": "ask-q7",
            "payload": {
                "aps": { "alert": { "title": "Drover", "body": "A question needs your answer." }, "sound": "default" },
                "kind": "ask",
                "ask_id": "q7",
                "url": "drover://asks/q7",
            },
        })
    );
    let header = |name: &str| got.headers.get(name).cloned().unwrap_or_default();
    assert_eq!(header("x-relay-app"), "com.example.drover");
    assert_eq!(header("x-relay-timestamp"), "1234");
    let signature = Signature::from_slice(&b64url_decode(&header("x-relay-signature"))?)?;
    let public = VerifyingKey::from(&SigningKey::from(&identity()?));
    public.verify(format!("1234.{}", got.raw).as_bytes(), &signature)?;
    assert!(public
        .verify(format!("1235.{}", got.raw).as_bytes(), &signature)
        .is_err());
    Ok(())
}

#[test]
fn only_apples_dead_token_answers_prune() {
    for (status, body, want) in [
        (200, "", Outcome::Sent),
        (410, r#"{"reason":"Unregistered"}"#, Outcome::Gone),
        (410, "", Outcome::Gone),
        (400, r#"{"reason":"BadDeviceToken"}"#, Outcome::Gone),
        (
            400,
            r#"{"reason":"BadTopic"}"#,
            Outcome::Refused("HTTP 400 BadTopic".into()),
        ),
        (400, "", Outcome::Refused("HTTP 400".into())),
        (
            403,
            r#"{"reason":"token 0a1b was refused"}"#,
            Outcome::Refused("HTTP 403".into()),
        ),
        (0, "", Outcome::Refused("HTTP 0".into())),
    ] {
        assert_eq!(outcome(status, body), want, "{status} {body}");
    }
}

#[test]
fn the_relay_url_stays_on_this_machine() {
    for good in [
        "http://127.0.0.1:7790/push",
        "http://127.0.0.1",
        "http://[::1]:7790/",
        "http://localhost:7790/push",
    ] {
        assert!(check_relay_url(good).is_ok(), "{good}");
    }
    for bad in [
        "https://127.0.0.1/push",
        "http://10.0.0.5/push",
        "http://relay.example.com/push",
        "http://127.0.0.1@relay.example.com/",
        "http://localhost.example.com/",
        "http://127.0.0.1:0/",
        "http://127.0.0.1:x/",
        "http://[::1]x/",
        "http://127.0.0.1/a b",
        "http://",
        "",
    ] {
        assert!(check_relay_url(bad).is_err(), "{bad}");
    }
}

#[test]
fn the_identity_key_must_be_a_private_p256_pem() -> Result<()> {
    let fake = FakeRelay::start("identity")?;
    let key = identity()?;
    assert_eq!(pem_key(&pem(&key))?.to_bytes(), key.to_bytes());
    let sec1 = "-----BEGIN EC PARAMETERS-----\nBggqhkjOPQMBBw==\n-----END EC PARAMETERS-----\n".to_string()
        + &pem(&key).replace("PRIVATE KEY", "EC PRIVATE KEY");
    assert_eq!(pem_key(&sec1)?.to_bytes(), key.to_bytes());
    assert!(pem_key("").is_err());
    assert!(pem_key(&pem(&key).replace("PRIVATE", "PUBLIC")).is_err());

    std::fs::set_permissions(&fake.key_file, std::fs::Permissions::from_mode(0o640))?;
    assert!(Relay::open(&fake.config()).is_err(), "group-readable key accepted");
    let off = ApnsConfig {
        enabled: false,
        ..fake.config()
    };
    assert!(Relay::open(&off)?.is_none());
    Ok(())
}

#[test]
fn openssl_identity_keys_load() -> Result<()> {
    for args in [
        &["genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"][..],
        &["ecparam", "-name", "prime256v1", "-genkey"][..],
    ] {
        let Ok(out) = Command::new("openssl").args(args).output() else {
            return Ok(());
        };
        pem_key(&String::from_utf8(out.stdout)?)?;
    }
    Ok(())
}

#[test]
fn tokens_are_validated_and_normalized() -> Result<()> {
    let mut start = token(TokenKind::Start, "AB", "phone");
    start.activity_id = Some("left-over".into());
    start.pinned = true;
    let start = start.normalized()?;
    assert_eq!(start.token, "ab".repeat(32));
    assert_eq!((start.activity_id, start.pinned), (None, false));

    let edits: [fn(&mut ApnsToken); 6] = [
        |t| t.token = "zz".repeat(32),
        |t| t.token = "ab".into(),
        |t| t.token.push('a'),
        |t| t.device_id = Some("two words".into()),
        |t| t.device_id = Some(String::new()),
        |t| t.activity_id = None,
    ];
    for (at, edit) in edits.iter().enumerate() {
        let mut t = token(TokenKind::Update, "ab", "phone");
        edit(&mut t);
        assert!(t.normalized().is_err(), "edit {at}");
    }
    let mut alert = token(TokenKind::Alert, "ab", "phone");
    alert.device_id = None;
    assert!(alert.normalized().is_err());
    assert!(TokenFilter::default().normalized().is_err());
    Ok(())
}

#[test]
fn live_activity_payloads_hold_only_counters() {
    let state = Counters {
        open_asks: 2,
        active_lanes: 3,
        checking: 1,
        disk_free_gb: 40,
        alerts: 1,
    };
    let shown = json!({ "open_asks": 2, "active_lanes": 3, "checking": 1, "disk_free_gb": 40, "alerts": 1 });
    let start = Push::activity(Event::Start, &state, 9);
    assert_eq!(
        start.payload,
        json!({ "aps": {
            "timestamp": 9,
            "event": "start",
            "content-state": shown,
            "attributes-type": "DroverActivityAttributes",
            "attributes": {},
            "alert": { "title": "Drover", "body": "The fleet needs you." },
        }})
    );
    let routine = Push::activity(Event::Update { urgent: false }, &state, 9);
    assert_eq!(
        routine.priority, 5,
        "routine counters stay out of Apple's update budget"
    );
    assert_eq!(
        routine.payload,
        json!({ "aps": { "timestamp": 9, "event": "update", "content-state": shown } })
    );
    assert_eq!(
        Push::activity(Event::End, &state, 9).payload,
        json!({ "aps": { "timestamp": 9, "event": "end", "content-state": shown, "dismissal-date": 9 } })
    );
}

#[test]
fn updates_are_paced_by_what_changed() -> Result<()> {
    let old = Counters {
        open_asks: 1,
        ..Counters::default()
    };
    let shown = serde_json::to_string(&old)?;
    let sent = row(TokenKind::Update, Some(&shown), 100);
    let lanes = Counters { active_lanes: 4, ..old };
    let asks = Counters { open_asks: 2, ..old };
    let urgent = Step::Send(Event::Update { urgent: true });
    assert_eq!(plan(&sent, &old, false, 500), Step::Idle);
    assert_eq!(plan(&sent, &lanes, false, 120), Step::Hold(40));
    assert_eq!(
        plan(&sent, &lanes, false, 160),
        Step::Send(Event::Update { urgent: false })
    );
    assert_eq!(plan(&sent, &asks, false, 105), Step::Hold(10));
    assert_eq!(plan(&sent, &asks, false, 115), urgent);
    assert_eq!(plan(&row(TokenKind::Update, None, 0), &old, false, 100), urgent);
    assert_eq!(
        plan(&sent, &asks, false, 50),
        urgent,
        "a clock step back never blocks sending"
    );
    Ok(())
}

#[test]
fn only_a_live_activity_on_the_same_device_covers_a_start_token() {
    let start = row(TokenKind::Start, None, 0);
    let update = row(TokenKind::Update, None, 0);
    assert!(covers(&update, &start, 100));
    assert!(!covers(&update, &start, 8 * 3600), "iOS has ended it by now");
    assert!(!covers(&start, &start, 100));
    let mut other = update.clone();
    other.token.device_id = Some("tablet".into());
    assert!(!covers(&other, &start, 100));
    let (mut nameless, mut unknown) = (update, start);
    nameless.token.device_id = None;
    unknown.token.device_id = None;
    assert!(
        !covers(&nameless, &unknown, 100),
        "two unnamed devices are not the same one"
    );
}

#[test]
fn an_activity_starts_once_and_ends_unless_pinned() {
    let clear = Counters::default();
    let ask = Counters { open_asks: 1, ..clear };
    let warned = Counters { alerts: 1, ..clear };
    let idle = row(TokenKind::Start, None, 0);
    assert_eq!(plan(&idle, &clear, false, 100), Step::Idle);
    assert_eq!(plan(&idle, &ask, false, 100), Step::Send(Event::Start));
    assert_eq!(plan(&idle, &warned, false, 100), Step::Send(Event::Start));
    assert_eq!(plan(&idle, &ask, true, 100), Step::Idle);
    let started = row(TokenKind::Start, Some("{}"), 100);
    assert_eq!(plan(&started, &ask, false, 200), Step::Idle);
    assert_eq!(
        plan(&started, &ask, false, 100 + 8 * 3600),
        Step::Send(Event::Start),
        "iOS ends an activity after 8 hours"
    );
    assert_eq!(plan(&started, &clear, false, 200), Step::Reset);
    assert_eq!(
        plan(&row(TokenKind::Start, None, 100), &ask, false, 130),
        Step::Hold(30)
    );

    let mut update = row(TokenKind::Update, Some("{}"), 100);
    assert_eq!(plan(&update, &clear, false, 101), Step::Send(Event::End));
    update.token.pinned = true;
    assert_eq!(
        plan(&update, &clear, false, 200),
        Step::Send(Event::Update { urgent: true })
    );
    assert_eq!(
        plan(&row(TokenKind::Update, None, 100), &clear, false, 105),
        Step::Hold(10),
        "a refused end is retried at a pace"
    );
    let ending = row(TokenKind::Update, Some(ENDED), 100);
    assert_eq!(
        plan(&ending, &clear, false, 130),
        Step::Idle,
        "another process is ending it"
    );
    assert_eq!(plan(&ending, &clear, false, 160), Step::Send(Event::End));
}
