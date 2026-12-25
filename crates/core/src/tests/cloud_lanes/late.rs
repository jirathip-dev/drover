use super::super::{acted, entry};
use super::slots::{heavy, one_slot, waits, BUSY};
use super::{Rig, LANE};
use crate::config::ProviderKind;
use crate::db::Store;
use crate::drive::DriveReport;
use crate::host::RepoHost;
use crate::model::IssueStage;
use crate::shed::cloud_close::tests::{said, say, Said, KEPT, NOT_COPIED};
use crate::shed::tests::{cloud_server, run_at};
use crate::shed::{FakeLaneRunner, ShedRunner};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use shed_client::fake::{Server, World};
use shed_client::proto::{ErrorCode, Method, RpcError, RunParams};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const CLOSED: &str = "closed cloud lane";
const NEXT: &str = "drv-demo-2-impl";

struct Late {
    rig: Rig,
    server: Server,
    said: Said,
}

fn free_slot(world: &mut World) -> Result<(), RpcError> {
    world.exit(BUSY, 0).map(drop)
}

impl Late {
    fn new(tag: &str, full: bool) -> Result<Self> {
        let server = cloud_server("cloud")?;
        let said = said(&server);
        let runner = Arc::new(ShedRunner::beside(&server));
        let fake = Arc::new(FakeLaneRunner::new());
        let rig = Rig::on(tag, ProviderKind::Anvil, true, heavy, fake, runner)?;
        one_slot(&rig, true)?;
        let late = Self { rig, server, said };
        let labels = [("owner", "drover"), ("repo", "app"), ("issue", "9"), ("role", "impl")];
        let busy = RunParams {
            name: Some(BUSY.into()),
            labels: labels.map(|(k, v)| (k.to_string(), v.to_string())).into(),
            ..RunParams::default()
        };
        if full {
            late.world(|w| w.run(busy))?;
        }
        late.rig.queue("AC: notes")?;
        late.rig.queue("AC: more notes")?;
        Ok(late)
    }

    fn timed_out(tag: &str) -> Result<Self> {
        let late = Self::new(tag, true)?;
        late.server.hang_up(Method::Run);
        late.rig.tick()?;
        assert!(waits(&late.rig, 1)? && waits(&late.rig, 2)?);
        assert!(entry(&late.rig.svc, 1)?.workflow.cloud_late);
        late.server.handle(Method::Run, |w, run| run_at(w, run, "cloud"));
        Ok(late)
    }

    fn world<T>(&self, f: impl FnOnce(&mut World) -> Result<T, RpcError>) -> Result<T> {
        self.server.with(f).map_err(|e| anyhow!("{e}"))
    }

    fn asked(&self) -> Result<Value> {
        let run = self.server.seen().into_iter().find(|(m, _)| *m == Method::Run);
        Ok(run.context("Shed was not asked")?.1)
    }

    fn vm_comes_up(&self) -> Result<()> {
        let run = self.asked()?;
        self.world(|w| run_at(w, run, "cloud")).map(drop)
    }

    fn lanes(&self) -> BTreeMap<String, bool> {
        let of = |w: &mut World| {
            w.terminals
                .iter()
                .map(|(n, t)| (n.clone(), t.cloud.is_some()))
                .collect()
        };
        self.server.with(of)
    }

    fn drive(&self) -> Result<Vec<DriveReport>> {
        let told = self.rig.tick()?;
        assert!(!acted(&told, "drive-error"), "{told:?}");
        Ok(told)
    }

    fn runs_here_as_a_first_try(&self) -> Result<()> {
        assert_eq!(self.lanes().get(LANE), Some(&false), "{:?}", self.lanes());
        let first = entry(&self.rig.svc, 1)?;
        assert_eq!((first.stage, first.lane.as_deref()), (IssueStage::Impl, Some(LANE)));
        let state = &first.workflow;
        assert!(state.notes.is_empty() && state.cloud_unclosed.is_none() && !state.cloud_lane);
        assert_eq!((state.impl_attempts, first.pr_number), (0, None));
        assert_eq!(self.rig.svc.list_asks(Some("demo"), true)?.len(), 0);
        assert_eq!(self.rig.host.list_open_prs()?.len(), 0);
        assert_eq!(self.rig.events("lane-ended")?.len(), 0);
        let sent = self.server.seen().into_iter().filter(|(m, _)| *m == Method::Send);
        let prompts: Vec<String> = sent.map(|(_, p)| p.to_string()).filter(|p| p.contains(LANE)).collect();
        assert!(prompts.iter().all(|p| !p.contains("left behind")), "{prompts:?}");
        assert_eq!(prompts.len(), 1);
        Ok(())
    }
}

#[test]
fn bug_331_a_vm_that_comes_up_after_the_wait_is_closed_and_the_issue_runs_here() -> Result<()> {
    let late = Late::timed_out("late")?;
    late.vm_comes_up()?;
    assert!(acted(&late.drive()?, CLOSED));
    assert!(waits(&late.rig, 1)?);
    let lanes = late.lanes();
    assert_eq!((lanes.get(LANE), lanes.get(NEXT)), (None, Some(&true)), "{lanes:?}");
    assert_eq!(late.rig.events("cloud-late-closed")?.len(), 1);

    late.world(free_slot)?;
    late.drive()?;
    late.runs_here_as_a_first_try()
}

#[test]
fn a_vm_that_comes_up_as_a_slot_frees_does_not_stop_the_drive() -> Result<()> {
    let late = Late::timed_out("late-slot")?;
    late.vm_comes_up()?;
    late.world(free_slot)?;
    assert!(acted(&late.drive()?, CLOSED));
    late.runs_here_as_a_first_try()?;
    assert_eq!(late.lanes().get(NEXT), Some(&true));
    Ok(())
}

#[test]
fn a_vm_that_comes_up_during_the_drive_is_closed_before_the_local_start() -> Result<()> {
    let late = Late::timed_out("late-listed")?;
    late.vm_comes_up()?;
    late.world(free_slot)?;
    let demo = AtomicUsize::new(0);
    late.server.handle(Method::Ls, move |w, asked| {
        let ours = asked.to_string().contains("\"demo\"");
        let hidden = ours && demo.fetch_add(1, Ordering::SeqCst) == 0;
        let shown = w.terminals.values().filter(|t| !(hidden && t.name == LANE));
        Ok(json!(shown.collect::<Vec<_>>()))
    });
    assert!(acted(&late.drive()?, CLOSED));
    late.runs_here_as_a_first_try()
}

#[test]
fn a_vm_that_takes_the_name_at_the_local_start_only_delays_its_own_issue() -> Result<()> {
    for full in [true, false] {
        let late = Late::new(&format!("late-race-{full}"), full)?;
        if full {
            late.server.hang_up(Method::Run);
            late.rig.tick()?;
            late.world(free_slot)?;
        }
        let first = AtomicUsize::new(usize::from(full));
        late.server.handle(Method::Run, move |w, run| {
            let ours = run.to_string().contains(LANE);
            match ours.then(|| first.fetch_add(1, Ordering::SeqCst)) {
                Some(0) => return Err(RpcError::new(ErrorCode::Internal, "timed out")),
                Some(1) => {
                    let mut vm = run.clone();
                    if let Some(vm) = vm.as_object_mut() {
                        vm.insert("cloud".into(), json!({"workspace": "git"}));
                    }
                    run_at(w, vm, "cloud")?;
                }
                _ => {}
            }
            run_at(w, run, "cloud")
        });
        late.drive()?;
        let lanes = late.lanes();
        assert_eq!(lanes.get(LANE), Some(&true), "{full}: {lanes:?}");
        assert!(lanes.contains_key(NEXT), "the next issue goes on, {full}: {lanes:?}");
        assert_eq!(entry(&late.rig.svc, 1)?.stage, IssueStage::Queued);

        assert!(acted(&late.drive()?, CLOSED), "{full}");
        assert_ne!(late.lanes().get(LANE), Some(&full), "{full}");
    }
    Ok(())
}

#[test]
fn a_late_lane_that_does_not_close_holds_only_its_own_issue_and_is_no_partial_result() -> Result<()> {
    let late = Late::timed_out("late-unclosed")?;
    late.vm_comes_up()?;
    late.world(free_slot)?;
    let now = u64::try_from(Store::now_ts())?;
    say(&late.said, NOT_COPIED, now);
    for _ in 0..2 {
        assert!(acted(&late.drive()?, "could not be closed yet"));
        let lanes = late.lanes();
        assert_eq!((lanes.get(LANE), lanes.get(NEXT)), (Some(&true), Some(&true)));
        assert_eq!(entry(&late.rig.svc, 1)?.lane, None);
    }
    say(&late.said, KEPT, now);
    assert!(acted(&late.drive()?, CLOSED));
    late.runs_here_as_a_first_try()
}

#[test]
fn a_parked_issue_or_a_paused_repo_takes_no_result_from_a_late_lane() -> Result<()> {
    for (paused, ended) in [(false, false), (false, true), (true, true)] {
        let late = Late::timed_out(&format!("late-idle-{paused}-{ended}"))?;
        late.vm_comes_up()?;
        say(&late.said, KEPT, 1);
        if ended {
            late.world(|w| w.exit(LANE, 143).map(drop))?;
        }
        if paused {
            late.rig.svc.set_repo_paused("demo", true, "test")?;
        } else {
            late.rig.svc.queue_set_parked("demo", 1, true, "owner")?;
        }
        late.drive()?;
        assert_eq!(late.lanes().get(LANE), None, "{paused} {ended}");
        assert!(entry(&late.rig.svc, 1)?.workflow.notes.is_empty());
        assert_eq!(late.rig.svc.list_asks(Some("demo"), true)?.len(), 0);
    }
    Ok(())
}

#[test]
fn a_late_lane_the_owner_kills_leaves_nothing_for_the_next_one() -> Result<()> {
    let late = Late::timed_out("late-killed")?;
    late.vm_comes_up()?;
    say(&late.said, KEPT, 1);
    late.rig.svc.kill_lane(LANE, "owner")?;
    late.world(free_slot)?;
    late.drive()?;
    late.runs_here_as_a_first_try()
}
