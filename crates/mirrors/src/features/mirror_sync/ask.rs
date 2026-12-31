use super::health::{mirror_health, MirrorHealth, MirrorState};
use crate::config::RepoConfig;
use crate::db::Store;
use crate::host::format_utc_timestamp;
use crate::model::events::MIRROR_ASK_KIND;
use crate::model::{AskRecord, EventRecord};
use crate::records::mirror::{PushReason, FAILED, PUSHED};
use crate::service_api::ServiceApi;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashSet;

const ASKED: &str = "mirror-ask";
const ASKER: &str = "drover";
const WILL_LOOK: &str = "I will look into it";
const WORKS_AGAIN: &str = "Closed by Drover: the mirror no longer fails";
const NOW_A_LEAK: &str = "Closed by Drover: the leak scan refuses the mirror now, see the newer ask";

struct Unasked {
    mirror: String,
    leak: bool,
    question: String,
}

#[derive(Default)]
struct Review {
    over: Vec<(String, &'static str)>,
    unasked: Vec<Unasked>,
}

fn review(store: &Store, repo: &str, cfg: &RepoConfig) -> Result<Review> {
    let lines = mirror_health(store, repo, cfg)?;
    let mut open = store.list_asks(Some(repo), true)?;
    open.retain(|a| a.kind == MIRROR_ASK_KIND);
    let mut found = Review::default();
    if open.is_empty() && !lines.iter().any(MirrorHealth::needs_owner) {
        return Ok(found);
    }
    let events = store.events_of_kinds(repo, &[FAILED, PUSHED, ASKED])?;
    for ask in open {
        let about = events.iter().find(|e| e.kind == ASKED && text(e, "ask") == ask.id);
        let Some(about) = about else { continue };
        let mirror = text(about, "mirror");
        if ask_of_outage(&events, mirror, &lines).is_none_or(|e| text(e, "ask") != ask.id) {
            found.over.push((ask.id, WORKS_AGAIN));
        } else if lines.iter().any(|l| l.id == mirror && !covers(about, l)) {
            found.over.push((ask.id, NOW_A_LEAK));
        }
    }
    let leaks = lines.iter().filter(|l| l.is_leak());
    for line in leaks.chain(lines.iter().filter(|l| !l.is_leak() && l.needs_owner())) {
        let asked = match ask_of_outage(&events, &line.id, &lines).filter(|e| covers(e, line)) {
            Some(about) => store
                .get_ask(text(about, "ask"))?
                .is_some_and(|a| a.answered_by.as_deref() != Some(ASKER)),
            None => false,
        };
        if !asked && !found.unasked.iter().any(|u| u.mirror == line.id) {
            found.unasked.push(Unasked {
                mirror: line.id.clone(),
                leak: line.is_leak(),
                question: question(repo, cfg, line),
            });
        }
    }
    Ok(found)
}

fn covers(asked: &EventRecord, line: &MirrorHealth) -> bool {
    !line.is_leak() || asked.data.get("leak").and_then(Value::as_bool) == Some(true)
}

fn ask_of_outage<'e>(events: &'e [EventRecord], mirror: &str, lines: &[MirrorHealth]) -> Option<&'e EventRecord> {
    let mut asked = None;
    let mut down = HashSet::new();
    for event in events {
        if event.kind == ASKED {
            if text(event, "mirror") == mirror {
                asked = Some(event);
            }
            continue;
        }
        let address = text(event, "remote_url");
        let branch = text(event, "branch");
        let configured = |l: &MirrorHealth| l.id == mirror && l.branch == branch && l.address == address;
        if !lines.iter().any(configured) {
            continue;
        }
        if event.kind == FAILED {
            down.insert(address);
        } else {
            down.remove(address);
            asked = asked.filter(|_| !down.is_empty());
        }
    }
    asked.filter(|_| !down.is_empty())
}

pub(super) fn settle_asks(svc: &impl ServiceApi, repo: &str, cfg: &RepoConfig) -> Result<()> {
    loop {
        let found = svc.with_read_store(|s| review(s, repo, cfg))?;
        for (id, why) in &found.over {
            close(svc, id, why)?;
        }
        if found.unasked.is_empty() {
            return Ok(());
        }
        if let Some(opened) = open_new(svc, repo, cfg)? {
            for ask in &opened {
                svc.announce_ask(ask);
            }
            return Ok(());
        }
    }
}

fn close(svc: &impl ServiceApi, id: &str, why: &str) -> Result<()> {
    let Err(err) = svc.answer_ask(id, why, ASKER) else {
        return Ok(());
    };
    let ask = svc.with_read_store(|s| s.get_ask(id))?;
    if ask.is_some_and(|a| a.status == "open") {
        return Err(err);
    }
    Ok(())
}

pub(super) fn open_new(svc: &impl ServiceApi, repo: &str, cfg: &RepoConfig) -> Result<Option<Vec<AskRecord>>> {
    svc.with_store(|s| {
        s.in_immediate_tx(|s| {
            let found = review(s, repo, cfg)?;
            if !found.over.is_empty() {
                return Ok(None);
            }
            let options = [WILL_LOOK.to_string()];
            let mut opened = Vec::new();
            for new in found.unasked {
                let (ask, _) = s.create_ask_with_event(repo, None, MIRROR_ASK_KIND, &new.question, &options, ASKER)?;
                let about = json!({ "ask": ask.id, "mirror": new.mirror, "leak": new.leak });
                s.append_event(repo, None, ASKED, ASKER, &about)?;
                opened.push(ask);
            }
            Ok(Some(opened))
        })
    })
}

fn text<'e>(event: &'e EventRecord, key: &str) -> &'e str {
    event.data.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn question(repo: &str, cfg: &RepoConfig, line: &MirrorHealth) -> String {
    let MirrorHealth {
        branch,
        host,
        address,
        failures,
        ..
    } = line;
    let MirrorState::Failing { since, leak } = line.state else {
        return String::new();
    };
    let since = format_utc_timestamp(since);
    if leak {
        let commit = line
            .refused
            .as_deref()
            .map_or_default(|sha| format!("commit {sha} of "));
        let source = cfg.slug.rsplit('/').next().unwrap_or(&cfg.slug);
        return format!(
            "The mirror of `{branch}` in {repo} to {host} is refused by the leak scan\n\n\
             It is out of date since {since}. The scan refused {commit}`{branch}`.\n\n\
             To see the rule and the file, run this on the machine that runs Anvil:\n\n\
             `anvil mirror {source} {address} --branch {branch}`\n\n\
             It runs the same scan, and it pushes the branch to the mirror if the scan finds nothing. The address is \
             shown without its login and query, so add them if that push needs them.\n\n\
             Drover tries again when the branch gets a new commit. To let it try the same commit, also after that \
             command pushed it, run `drover mirror-sync --repo {repo}`. This ask closes by itself when Drover's own \
             push succeeds."
        );
    }
    let reason = line.reason.unwrap_or(PushReason::Other);
    format!(
        "The mirror of `{branch}` in {repo} to {host} keeps failing\n\n\
         It is out of date since {since} ({failures} failed pushes). Last reason: {reason}.\n\n\
         Drover tries again in the next mirror pass. To try at once, run `drover mirror-sync --repo {repo}`. \
         This ask closes by itself when a push succeeds."
    )
}
