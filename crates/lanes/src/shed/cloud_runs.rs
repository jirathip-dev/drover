use super::cloud_close::{on_cloud, told};
use super::turn::{final_message, last_reply, ENDED};
use super::{lane_params, paused_candidate, ShedRunner, SpawnSpec};
use super::{CLOUD_WAIT, MANAGED_LANE_ENV, OWNER_LABEL_KEY, OWNER_LABEL_VAL, VM_LIMIT};
use crate::cloud::runs::{end_of, CloudRuns, LastTurn, NoLane, Seen};
use crate::db::StoreAccess;
use crate::model::cloud::run::run_of;
use crate::model::LaneInfo;
use anyhow::{anyhow, ensure, Context, Result};
use shed_client::proto::{CloudRun, CloudWorkspace, ErrorCode, EventKind, ReadParams, RunParams, TerminalInfo};
use shed_client::{Calls, Shed};
use std::collections::BTreeMap;

pub(crate) fn is_vm_limit(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| cause.to_string().contains(VM_LIMIT))
}

const ONLY_BEFORE_A_LANE: [ErrorCode; 14] = [
    ErrorCode::Version,
    ErrorCode::MethodNotFound,
    ErrorCode::InvalidParams,
    ErrorCode::NameTaken,
    ErrorCode::NoAccount,
    ErrorCode::AccountLimited,
    ErrorCode::AccountLocalOnly,
    ErrorCode::AccountSetup,
    ErrorCode::AccountSignedOut,
    ErrorCode::NoProxy,
    ErrorCode::SandboxMissing,
    ErrorCode::SecretStore,
    ErrorCode::SpawnFailed,
    ErrorCode::ToolsMissing,
];
const NO_MACHINE: &str = "cloud VM start failed";

fn is_refused_start(err: &shed_client::Error) -> bool {
    let no_machine = err.is(ErrorCode::Internal) && err.to_string().contains(NO_MACHINE);
    no_machine || ONLY_BEFORE_A_LANE.iter().any(|code| err.is(*code))
}

fn is_same(term: &TerminalInfo, id: &str) -> bool {
    term.id == id
        && term
            .labels
            .get(OWNER_LABEL_KEY)
            .is_some_and(|owner| owner == OWNER_LABEL_VAL)
}

/// A paused repo still has an ended lane to close or a cloud fix to settle.
pub fn has_paused_work(store: StoreAccess<'_>, listed: &[LaneInfo], repo: &str) -> bool {
    listed.iter().any(|lane| paused_candidate(lane, repo))
        || store
            .with(|s| s.open_cloud_runs(repo))
            .is_ok_and(|runs| !runs.is_empty())
}

pub(super) fn ensure_same_run(term: &TerminalInfo) -> Result<()> {
    let own = run_of(&term.name).is_none_or(|id| is_same(term, id));
    ensure!(
        own,
        "shed lane `{}` is not the one that Drover started for this cloud fix",
        term.name
    );
    Ok(())
}

fn seen(term: TerminalInfo) -> Seen {
    let cloud = term.cloud.as_ref();
    let ended = cloud.and_then(|cloud| cloud.ended.as_ref());
    let named = ended.map_or_default(|ended| ended.machine.clone());
    Seen {
        machine: if named.is_empty() {
            cloud.map_or_default(|cloud| cloud.name.clone())
        } else {
            named
        },
        told: told(&term).map(str::to_string),
        end: cloud.and_then(end_of),
        lane: ShedRunner::map_terminal(term),
    }
}

impl ShedRunner {
    pub(super) fn ensure_same_lane(&self, name: &str) -> Result<()> {
        if run_of(name).is_some() {
            ensure_same_run(&self.client().get(name)?)?;
        }
        Ok(())
    }

    fn cloud_client(&self) -> Shed {
        self.client().timeout(Some(CLOUD_WAIT))
    }

    fn own(client: &Shed, lane: &str) -> Result<Option<TerminalInfo>> {
        let id = run_of(lane).with_context(|| format!("`{lane}` is not the lane of a cloud fix"))?;
        match client.get(lane) {
            Ok(term) => Ok(Some(term).filter(|term| is_same(term, id))),
            Err(err) if err.is(ErrorCode::NoSuchTerminal) => Ok(None),
            Err(err) => Err(err).with_context(|| format!("looking at shed lane `{lane}`")),
        }
    }

    fn remove_own(client: &Shed, lane: &str) -> Result<Option<Seen>> {
        if Self::own(client, lane)?.is_none() {
            return Ok(None);
        }
        match client.rm(lane) {
            Err(err) if err.is(ErrorCode::NoSuchTerminal) => Ok(None),
            removed => Ok(Some(seen(
                removed.with_context(|| format!("removing shed lane `{lane}`"))?,
            ))),
        }
    }
}

impl CloudRuns for ShedRunner {
    fn start(&self, spec: &SpawnSpec, upstream: &str) -> Result<Seen, NoLane> {
        let id = run_of(&spec.name).ok_or_else(|| NoLane::Refused(format!("`{}` names no cloud fix", spec.name)))?;
        let params = RunParams {
            id: Some(id.into()),
            env: BTreeMap::from([(MANAGED_LANE_ENV.to_string(), spec.name.clone())]),
            cloud: Some(CloudRun {
                workspace: CloudWorkspace::Git,
                fallback_local: Some(false),
                upstream: Some(upstream.to_string()),
            }),
            ..lane_params(spec)
        };
        let client = self.cloud_client();
        let term = client.run(&params).map_err(|err| {
            let is_refused = is_refused_start(&err);
            let err = anyhow!(err);
            let why = format!("{err:#}");
            if is_vm_limit(&err) {
                NoLane::Full(why)
            } else if is_refused {
                NoLane::Refused(why)
            } else {
                NoLane::Silent(why)
            }
        })?;
        if !is_same(&term, id) {
            return Err(NoLane::Refused(format!("another lane has the name `{}`", spec.name)));
        }
        if on_cloud(&term) {
            return Ok(seen(term));
        }
        let why = format!("shed started `{}` on this host, not on a cloud machine", spec.name);
        match client.kill(&spec.name).map(drop).map_err(anyhow::Error::from) {
            Ok(()) => drop(
                Self::remove_own(&client, &spec.name)
                    .map_err(|err| NoLane::Silent(format!("{why}, and it could not be removed: {err:#}")))?,
            ),
            Err(err) => return Err(NoLane::Silent(format!("{why}, and it could not be stopped: {err:#}"))),
        }
        Err(NoLane::Refused(why))
    }

    fn prompt(&self, lane: &str, text: &str) -> Result<()> {
        let client = self.cloud_client();
        ensure!(Self::own(&client, lane)?.is_some(), "shed lane `{lane}` is gone");
        client
            .prompt(lane, text)
            .with_context(|| format!("sending the prompt to cloud lane `{lane}`"))
    }

    fn look(&self, lane: &str) -> Result<Option<Seen>> {
        Ok(Self::own(&self.client(), lane)?.map(seen))
    }

    fn stop(&self, lane: &str) -> Result<Option<Seen>> {
        let client = self.cloud_client();
        if Self::own(&client, lane)?.is_none() {
            return Ok(None);
        }
        match client.kill(lane) {
            Err(err) if err.is(ErrorCode::NoSuchTerminal) => Ok(None),
            killed => Ok(Some(seen(
                killed.with_context(|| format!("stopping shed lane `{lane}`"))?,
            ))),
        }
    }

    fn last_turn(&self, lane: &str) -> Result<Option<LastTurn>> {
        let client = self.client();
        let Some(term) = Self::own(&client, lane)? else {
            return Ok(None);
        };
        let read = client.read(&ReadParams {
            name: lane.to_string(),
            events: true,
            ..ReadParams::default()
        })?;
        let events: Vec<EventKind> = read.events.into_iter().map(|logged| logged.kind).collect();
        let start = events.iter().rposition(|event| matches!(event, EventKind::Turn { .. }));
        let last = start.and_then(|at| events.get(at..)).unwrap_or_default();
        let finished = match last_reply(last) {
            Some((reply, ENDED)) => {
                let agent = term.acp.as_deref().unwrap_or_default();
                client.matched(agent, reply)?.limit.is_none()
            }
            _ => false,
        };
        let text = final_message(last);
        Ok(Some(LastTurn { finished, text }))
    }

    fn remove(&self, lane: &str) -> Result<Option<Seen>> {
        Self::remove_own(&self.cloud_client(), lane)
    }
}

#[cfg(test)]
mod tests;
