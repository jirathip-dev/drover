use crate::config::RepoConfig;
use crate::git::bare_branch_sha;
use anyhow::Result;

mod public;

pub use drover_hosts::anvil;
pub use drover_hosts::azure;
pub use drover_hosts::cache;
pub use drover_hosts::fake;
pub use drover_hosts::fetch;
pub use drover_hosts::forgejo;
pub use drover_hosts::github;
pub use drover_hosts::model::{
    evaluate_check_runs, evaluate_drover_check_runs, evaluate_required_checks, CheckRunInfo, CheckState, HistoryBundle,
    HostComment, HostConfig, HostIssue, HostPr, ImportSummary, MergeDeferred, MergeRefused, PendingMerge,
};
pub use drover_hosts::{
    civil_date, collect_pages, days_from_civil, format_utc_timestamp, invalidate_shared_cache, is_refused,
    is_temporary, may_have_arrived, parse_rfc3339, parse_timestamp, prefetch_open_prs, RepoHost,
};
pub use public::without_private_names;

pub(crate) fn host_config(cfg: &RepoConfig) -> Result<HostConfig> {
    let token = cfg.load_token()?;
    Ok(HostConfig {
        provider: cfg.provider,
        slug: cfg.slug.clone(),
        api_url: cfg.api_url.clone(),
        web_base: cfg.web_base(),
        token,
        poll_ttl_secs: cfg.remote.poll_ttl_secs,
        timeout_secs: cfg.remote.host_timeout_secs,
    })
}

pub fn build_host(cfg: &RepoConfig) -> Result<Box<dyn RepoHost>> {
    drover_hosts::build_host(&host_config(cfg)?)
}

pub fn anvil_host(cfg: &RepoConfig) -> Result<anvil::AnvilHost> {
    anvil::AnvilHost::from_config(&host_config(cfg)?)
}

/// The commit of `branch` in the repo Anvil serves, read from the local bare repo or, when the clone URL is remote, asked of Anvil. `None` when there is no such branch or local repo.
pub fn anvil_branch_sha(cfg: &RepoConfig, branch: &str) -> Result<Option<String>> {
    let url = cfg.resolved_clone_url();
    let remote = url.contains("://") || url.split('/').next().is_some_and(|host| host.contains(':'));
    if remote {
        anvil_host(cfg)?.branch_sha(branch)
    } else {
        Ok(bare_branch_sha(cfg, branch))
    }
}

pub fn invalidate_host_cache(cfg: &RepoConfig) {
    if let Ok(hc) = host_config(cfg) {
        invalidate_shared_cache(&hc.cache_key());
    }
}

pub fn prefetch_remote_repos<'a>(repos: impl IntoIterator<Item = &'a RepoConfig>) {
    let configs: Vec<HostConfig> = repos
        .into_iter()
        .filter(|cfg| !cfg.paused && cfg.provider.is_remote())
        .filter_map(|cfg| host_config(cfg).ok())
        .collect();
    prefetch_open_prs(&configs, 6);
}
