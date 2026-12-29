use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_drover");

struct Fleet(PathBuf);

impl Drop for Fleet {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

struct Server(Child, BufReader<ChildStderr>);

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

impl Fleet {
    fn new() -> Result<Self> {
        let dir = std::env::temp_dir()
            .canonicalize()?
            .join(format!("drover-pause-cli-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let mut text = format!(
            "# mine\nstate_db = \"{0}/state.db\"\nwork_dir = \"{0}/work\"\nshed_socket = \"{0}/none.sock\"\n",
            dir.display()
        );
        for repo in ["a", "b"] {
            text +=
                &format!("[repo.{repo}]\nprovider = \"anvil\"\napi_url = \"http://127.0.0.1:1\"\nslug = \"{repo}\"\n");
        }
        std::fs::write(dir.join("drover.toml"), text)?;
        Ok(Self(dir))
    }

    fn drover(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env("HOME", &self.0).arg("--config").arg(self.0.join("drover.toml"));
        cmd
    }

    fn serve(&self) -> Result<Server> {
        let mut child = self
            .drover()
            .args(["serve", "--bind", "127.0.0.1:0", "--drive-secs", "0"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut said = BufReader::new(child.stderr.take().context("no stderr")?);
        let mut line = String::new();
        while !line.contains("listening on") {
            line.clear();
            anyhow::ensure!(said.read_line(&mut line)? > 0, "the server ended");
        }
        Ok(Server(child, said))
    }

    fn mcp(&self) -> Result<Child> {
        Ok(self
            .drover()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?)
    }

    fn paused(&self) -> Result<Vec<bool>> {
        let out = self.drover().args(["--json", "status"]).output()?;
        let status: Value = serde_json::from_slice(&out.stdout)?;
        let repos = status.get("repos").and_then(Value::as_array).context("no repos")?;
        Ok(repos
            .iter()
            .filter_map(|r| r.get("paused").and_then(Value::as_bool))
            .collect())
    }
}

fn ask(mcp: &mut Child, repo: &str, paused: bool) -> Result<()> {
    let args = json!({ "repo": repo, "paused": paused });
    let call = json!({ "id": 1, "method": "tools/call", "params": { "name": "drover_repo_pause", "arguments": args } });
    let stdin = mcp.stdin.as_mut().context("no stdin")?;
    writeln!(stdin, "{call}")?;
    Ok(())
}

fn succeeded(mcp: Child) -> Result<bool> {
    let out = String::from_utf8(mcp.wait_with_output()?.stdout)?;
    Ok(!out.is_empty() && out.lines().all(|l| l.contains("\"isError\":false")))
}

fn served(server: &Server, fleet: &Fleet) -> Result<Vec<Value>> {
    let _ = &server.1;
    let addr = std::fs::read_to_string(fleet.0.join(".drover.toml.serve"))?;
    let mut stream = std::net::TcpStream::connect(addr.trim())?;
    write!(stream, "GET /api/v1/status HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let raw = std::io::read_to_string(stream)?;
    let status: Value = serde_json::from_str(raw.split_once("\r\n\r\n").context("no body")?.1)?;
    let repos = status.get("repos").and_then(Value::as_array).context("no repos")?;
    Ok(repos.iter().filter_map(|r| r.get("paused").cloned()).collect())
}

#[test]
fn separate_processes_keep_both_changes_with_and_without_a_server() -> Result<()> {
    let fleet = Fleet::new()?;
    assert_eq!(fleet.paused()?, [false, false]);
    let (mut one, mut two) = (fleet.mcp()?, fleet.mcp()?);
    for round in 0..15 {
        ask(&mut one, "a", round % 2 == 0)?;
        ask(&mut two, "b", round % 2 == 0)?;
    }
    assert!(succeeded(one)? && succeeded(two)?);
    assert_eq!(fleet.paused()?, [true, true]);

    let (mut one, mut two) = (fleet.mcp()?, fleet.mcp()?);
    let server = fleet.serve()?;
    assert_eq!(served(&server, &fleet)?, [true, true], "a later start follows the file");
    ask(&mut one, "a", false)?;
    ask(&mut two, "b", false)?;
    assert!(succeeded(one)? && succeeded(two)?);
    assert_eq!(served(&server, &fleet)?, [false, false]);
    drop(server);

    let mut alone = fleet.mcp()?;
    ask(&mut alone, "b", true)?;
    assert!(succeeded(alone)?);
    assert_eq!(fleet.paused()?, [false, true]);
    assert!(std::fs::read_to_string(fleet.0.join("drover.toml"))?.starts_with("# mine\n"));
    Ok(())
}
