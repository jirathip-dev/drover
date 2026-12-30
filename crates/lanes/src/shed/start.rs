use super::cloud_close::{self, on_cloud};
use super::left::{Below, Left};
use super::{lane_params, may_have_started, ShedRunner, SpawnSpec, CLOUD_WAIT, MANAGED_LANE_ENV};
use crate::model::LaneInfo;
use anyhow::{anyhow, Context, Result};
use serde_json::json;
use shed_client::proto::{CloudRun, CloudWorkspace, RunParams};
use shed_client::Calls;
use std::collections::BTreeMap;

/// The variable that names a lane's folder for extra checkouts and build output.
pub const SCRATCH_ENV: &str = "DROVER_SCRATCH";
const EXTRA_ROOTS: &str = "additionalRoots";

impl ShedRunner {
    pub(super) fn start_here(&self, spec: &SpawnSpec, closed: &mut Vec<Left>) -> Result<LaneInfo> {
        let mut env = spec.env.clone();
        env.insert(MANAGED_LANE_ENV.to_string(), spec.name.clone());
        let client = self.client();
        let previous = self.claim(&client, &spec.name);
        let tmp = self
            .tmp
            .create(&spec.name, &spec.cwd, &mut env)
            .with_context(|| format!("creating a private TMPDIR for shed lane `{}`", spec.name))?;
        let mut params = RunParams {
            replace: true,
            env,
            mcp_servers: spec.mcp_servers.clone(),
            ..lane_params(spec)
        };
        if let Some(dir) = spec.env.get(SCRATCH_ENV) {
            let meta = params.meta.get_or_insert_default();
            meta.insert(EXTRA_ROOTS.into(), json!([dir]));
        }
        let started = self.run_lane(&client, &params, &spec.name, &previous, closed);
        if started.as_ref().err().is_none_or(may_have_started) {
            if let Some(tmp) = tmp {
                tmp.keep();
            }
        }
        let term = started.map_err(cloud_close::unclear)?;
        client
            .prompt(&spec.name, &spec.prompt)
            .with_context(|| format!("sending prompt to shed lane `{}`", spec.name))
            .map_err(|err| {
                let ended = self.close_and_clean(&spec.name);
                closed.extend(ended.as_ref().ok().map(|ended| ended.left.clone()));
                cloud_close::after_failed_start(err, ended)
            })?;
        Ok(Self::map_terminal(term))
    }

    pub(super) fn start_on_cloud(&self, spec: &SpawnSpec, upstream: &str, closed: &mut Vec<Left>) -> Result<LaneInfo> {
        let client = self.client().timeout(Some(CLOUD_WAIT));
        let previous = self.claim(&client, &spec.name);
        let params = RunParams {
            env: BTreeMap::from([(MANAGED_LANE_ENV.to_string(), spec.name.clone())]),
            cloud: Some(CloudRun {
                workspace: CloudWorkspace::Git,
                fallback_local: Some(false),
                upstream: Some(upstream.to_string()),
            }),
            ..lane_params(spec)
        };
        let term = match self.run_lane(&client, &params, &spec.name, &previous, closed) {
            Ok(term) => term,
            Err(err) => {
                if may_have_started(&err) && client.get(&spec.name).is_ok_and(|t| on_cloud(&t)) {
                    drop(client.close(&spec.name));
                }
                return Err(err);
            }
        };
        let prompted = if on_cloud(&term) {
            client
                .prompt(&spec.name, &spec.prompt)
                .with_context(|| format!("sending prompt to cloud lane `{}`", spec.name))
        } else {
            Err(anyhow!("shed started `{}` on this host, not on a cloud VM", spec.name))
        };
        if let Err(err) = prompted {
            let below = Below::of(&term);
            if client.close(&spec.name).is_ok() {
                closed.push(Left {
                    folder_until: None,
                    running: below.still_running(),
                });
            }
            return Err(err);
        }
        Ok(Self::map_terminal(term))
    }
}

#[cfg(test)]
mod tests;
