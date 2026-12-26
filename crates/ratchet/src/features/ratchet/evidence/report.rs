use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

const MAX_REPORT: u64 = 8 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Report {
    proofs: Option<Source>,
    jobs: Vec<Job>,
}

#[derive(Debug, Deserialize)]
struct Source {
    schema: u32,
    head: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Job {
    shard: String,
    gates: Vec<Row>,
}

#[derive(Debug, Deserialize)]
struct Row {
    id: String,
    outcome: Value,
    proof: Option<Proof>,
    cache: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Passed,
    Verified,
    Skipped,
    Disabled,
    Failed,
    Cached,
    Incomplete,
    Empty,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Proof {
    pub law: bool,
    pub kani: bool,
    pub nightly: bool,
    pub status: Status,
    pub harnesses: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Observation {
    pub id: String,
    pub shard: String,
    #[serde(flatten)]
    pub proof: Proof,
    pub cache_commit: Option<String>,
}

pub(super) struct Evidence {
    pub head: Option<String>,
    pub gates: Vec<Observation>,
}

pub(super) fn oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn harness(name: &str) -> bool {
    name.len() <= 512
        && name.split("::").all(|part| {
            let mut chars = part.bytes();
            chars.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

fn gate_id(id: &str) -> bool {
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    id.len() <= 256 && id.split_once('/').is_some_and(|(p, n)| valid(p) && valid(n))
}

fn consistent(proof: &Proof, outcome: &Value, cache: Option<&Value>) -> bool {
    if !proof.kani && (!proof.law || !proof.harnesses.is_empty())
        || proof.harnesses.iter().any(|h| !harness(h))
        || proof.harnesses.iter().collect::<BTreeSet<_>>().len() != proof.harnesses.len()
    {
        return false;
    }
    let mixed = cache
        .and_then(|c| c.get("projects"))
        .and_then(Value::as_object)
        .is_some_and(|p| p.values().any(|v| v.get("cached").is_some()));
    let single = outcome.as_object().is_some_and(|v| v.len() == 1);
    let ran = single && outcome.pointer("/passed/slow").and_then(Value::as_bool).is_some();
    match proof.status {
        Status::Passed => ran && !mixed && !proof.kani,
        Status::Verified => ran && !mixed && proof.kani && !proof.harnesses.is_empty(),
        Status::Empty => ran && proof.kani && proof.harnesses.is_empty(),
        Status::Incomplete => ran,
        Status::Cached => single && outcome.get("cached").is_some() && proof.harnesses.is_empty(),
        Status::Skipped => single && outcome.get("skipped").is_some() && proof.harnesses.is_empty(),
        Status::Disabled => single && outcome.get("off").is_some() && proof.harnesses.is_empty(),
        Status::Failed => outcome.as_str() == Some("over-budget") || single && outcome.get("failed").is_some(),
    }
}

fn shard(s: &str) -> Option<(u32, u32)> {
    let (i, n) = s.split_once('/')?;
    let (i, n) = (i.parse().ok()?, n.parse().ok()?);
    (i > 0 && i <= n && n <= 65536).then_some((i, n))
}

fn observations(jobs: Vec<Job>) -> Option<Vec<Observation>> {
    let mut gates = Vec::new();
    let mut groups = BTreeMap::new();
    for job in jobs {
        let (index, count) = shard(&job.shard)?;
        for row in job.gates {
            let Some(proof) = row.proof else { continue };
            if !gate_id(&row.id) || !consistent(&proof, &row.outcome, row.cache.as_ref()) {
                return None;
            }
            let kind = (count, proof.law, proof.kani, proof.nightly);
            let (expected, seen, passed) = groups.entry(row.id.clone()).or_insert((kind, BTreeSet::new(), true));
            if *expected != kind || !seen.insert(index) {
                return None;
            }
            *passed &= matches!(proof.status, Status::Passed | Status::Verified);
            let cache_commit = row
                .outcome
                .pointer("/cached/proof/commit")
                .and_then(Value::as_str)
                .filter(|s| oid(s))
                .map(String::from);
            gates.push(Observation {
                id: row.id,
                shard: job.shard.clone(),
                proof,
                cache_commit,
            });
        }
    }
    for gate in &mut gates {
        let ((count, ..), seen, passed) = groups.get(&gate.id)?;
        if (!passed || seen.len() != usize::try_from(*count).ok()?)
            && matches!(gate.proof.status, Status::Passed | Status::Verified)
        {
            gate.proof.status = Status::Incomplete;
        }
    }
    Some(gates)
}

fn read(path: &Path) -> Result<Vec<u8>, &'static str> {
    if path.ends_with(super::DEFAULT_REPORT) && path.ancestors().skip(1).take(3).any(Path::is_symlink) {
        return Err("unreadable");
    }
    let info = path.symlink_metadata().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "missing",
        _ => "unreadable",
    })?;
    if !info.is_file() || info.len() > MAX_REPORT {
        return Err("unreadable");
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_REPORT + 1).read_to_end(&mut bytes))
        .map_err(|_| "unreadable")?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_REPORT {
        return Err("unreadable");
    }
    Ok(bytes)
}

pub(super) fn load(path: &Path) -> Result<Evidence, &'static str> {
    decode(&read(path)?)
}

pub(super) fn decode(bytes: &[u8]) -> Result<Evidence, &'static str> {
    let report: Report = serde_json::from_slice(bytes).map_err(|_| "malformed")?;
    let source = report.proofs.ok_or("legacy")?;
    if source.schema != 1 {
        return Err("unsupported");
    }
    if source.head.as_deref().is_some_and(|s| !oid(s)) {
        return Err("malformed");
    }
    let gates = observations(report.jobs).ok_or("malformed")?;
    Ok(Evidence {
        head: source.head,
        gates,
    })
}
