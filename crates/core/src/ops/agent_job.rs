use super::{resolve_job_agent, JobRunCtx, PreparedAgentJob};
use crate::config::ScheduledJobConfig;
use crate::db::Store;
use crate::liveness::fingerprint;
use crate::liveness::start::{LaneStart, Room, Spawned};
use crate::liveness::LaneAccounts;
use crate::shed::SpawnSpec;

fn lane_start<'a>(ctx: &'a JobRunCtx<'_>) -> LaneStart<'a> {
    LaneStart {
        repo: ctx.name,
        issue: None,
        repo_account: ctx.rcfg.account.as_deref(),
        accounts: LaneAccounts {
            default: ctx.cfg_all.default_account.as_deref(),
            rotation: &ctx.cfg_all.accounts,
        },
        store: ctx.svc.store_access(),
        lanes: ctx.svc.lane_runner(),
        actor: ctx.actor,
    }
}

pub(super) fn room_wait(ctx: &JobRunCtx<'_>, jcfg: &ScheduledJobConfig, lane_name: &str) -> Option<String> {
    let (agent, _, _) = resolve_job_agent(ctx.rcfg, jcfg);
    match lane_start(ctx).room(&agent, lane_name) {
        Ok(Room::Full(wait)) => Some(wait),
        Ok(Room::On(_)) | Err(_) => None,
    }
}

pub(super) fn spawn(
    ctx: &JobRunCtx<'_>,
    jname: &str,
    lane_name: &str,
    prepared: PreparedAgentJob,
) -> Result<(String, String), String> {
    let spawned = ctx.rcfg.agent_env("job", None).and_then(|env| {
        lane_start(ctx).spawn(SpawnSpec {
            name: lane_name.to_string(),
            repo: ctx.name.to_string(),
            issue: 0,
            role: jname.to_string(),
            cwd: prepared.cwd,
            agent: prepared.agent,
            model: prepared.model,
            effort: prepared.effort,
            account: None,
            prompt: prepared.prompt,
            env,
            mcp_servers: prepared.mcp_servers,
        })
    });
    match spawned {
        Ok(Spawned::Lane(lane)) => {
            let now = Store::now_ts();
            let fp = fingerprint(&lane.state, "");
            drop(ctx.svc.with_store(|s| {
                s.lane_watch_forget(&lane.name)?;
                let _ = s.lane_watch_observe_job(&lane.name, &fp, now)?;
                Ok(())
            }));
            Ok(("spawned".into(), lane.name))
        }
        Ok(Spawned::NoRoom(wait)) => Err(wait),
        Err(e) => Ok(("error".into(), format!("{e:#}"))),
    }
}
