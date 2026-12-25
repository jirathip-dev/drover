use anyhow::Result;
use drover_core::config::Config;
use drover_core::DroverService;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_drover");

fn seeded(dir: &Path) -> Result<Value> {
    let path = dir.join("config.toml");
    let config = format!(
        "state_db=\"{0}/state.db\"\nshed_socket=\"{0}/none.sock\"\n[repo.app]\nprovider=\"anvil\"\nslug=\"app\"\n\
         [[repo.app.mirror]]\nremote_url=\"https://github.com/o/app\"\nbranch=\"main\"\n",
        dir.display()
    );
    std::fs::write(&path, config)?;
    let svc = DroverService::open_with_path(Config::load(&path)?, Some(path))?;
    svc.create_ask("app", Some(4), "owner", "Ship it?", &["Yes".into()], "test")?;
    for _ in 0..3 {
        let failure = json!({ "remote_url": "https://github.com/o/app", "branch": "main", "error": "no route" });
        svc.append_event("app", None, "mirror-failed", "daemon", &failure)?;
    }
    Ok(json!(svc.needs_you()?))
}

fn drover(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_remove("DROVER_MANAGED_LANE")
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args(args);
    cmd
}

fn mcp_answer(dir: &Path) -> Result<Value> {
    let mut mcp = drover(dir, &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "drover_needs_you" } });
    if let Some(mut stdin) = mcp.stdin.take() {
        writeln!(stdin, "{call}")?;
    }
    let reply: Value = serde_json::from_slice(&mcp.wait_with_output()?.stdout)?;
    let text = reply.pointer("/result/content/0/text").and_then(Value::as_str);
    Ok(serde_json::from_str(text.unwrap_or_default())?)
}

#[test]
fn the_cli_and_the_stdio_mcp_server_give_the_service_answer() -> Result<()> {
    let dir = std::env::temp_dir()
        .canonicalize()?
        .join(format!("drover-needs-cli-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    let want = seeded(&dir)?;
    let count = |key: &str| want.get(key).and_then(Value::as_array).map(Vec::len);
    assert_eq!((count("items"), count("unreadable")), (Some(2), Some(1)), "{want}");

    let out = drover(&dir, &["--json", "needs-you"]).output()?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, want);
    assert_eq!(mcp_answer(&dir)?, want);

    let text = String::from_utf8(drover(&dir, &["needs-you"]).output()?.stdout)?;
    for part in ["ask app #4 since", "(ask:q1)", "mirror app since", "unknown: "] {
        assert!(text.contains(part), "no `{part}` in {text}");
    }
    assert!(!text.contains("nothing needs you"), "{text}");
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn a_key_is_read_only_only_when_asked() -> Result<()> {
    let dir = std::env::temp_dir()
        .canonicalize()?
        .join(format!("drover-key-cli-{}", std::process::id()));
    std::fs::create_dir(&dir)?;
    seeded(&dir)?;
    for args in [
        &["key", "create", "agent"][..],
        &["key", "create", "watcher", "--read-only"],
    ] {
        assert!(drover(&dir, args).output()?.status.success());
    }
    let keys: Value = serde_json::from_slice(&drover(&dir, &["--json", "key", "ls"]).output()?.stdout)?;
    let access: Vec<_> = keys
        .as_array()
        .into_iter()
        .flatten()
        .map(|k| k.get("read_only"))
        .collect();
    assert_eq!(access, [Some(&json!(false)), Some(&json!(true))], "{keys}");
    let text = String::from_utf8(drover(&dir, &["key", "ls"]).output()?.stdout)?;
    assert!(
        text.contains("access=full") && text.contains("access=read-only"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}
