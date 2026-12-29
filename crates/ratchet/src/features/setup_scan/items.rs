use super::{Gap, Scope, SetupItem, ToolFleetState};
use crate::config::RepoConfig;
use crate::tracker_text::without_secrets;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};

const LEFT_OUT: &str = "(left out: it holds something that looks like a secret)";

fn for_other_tracker(scanned: &RepoConfig, text: &str) -> String {
    without_secrets(text).map_or_else(|| LEFT_OUT.into(), |safe| scanned.scrub(&safe.text))
}

type Key = (String, String);

fn keys_for_other_tracker(scanned: &RepoConfig, keys: BTreeSet<Key>) -> BTreeMap<Key, String> {
    let mut same: BTreeMap<Key, usize> = BTreeMap::new();
    let shown = keys.into_iter().map(|(fleet, key)| {
        let shown = for_other_tracker(scanned, &key);
        let nth = same.entry((fleet.clone(), shown.clone())).or_default();
        *nth = nth.saturating_add(1);
        let shown = if *nth == 1 { shown } else { format!("{shown} ({nth})") };
        ((fleet, key), shown)
    });
    shown.collect()
}

fn key_of(gap: &Gap) -> Option<Key> {
    match &gap.scope {
        Scope::Tool { fleet: Some(fleet), .. } => Some((fleet.clone(), gap.id.clone())),
        _ => None,
    }
}

pub(super) fn without_private_names(scanned: &RepoConfig, repo: &str, mut gaps: Vec<Gap>) -> Vec<Gap> {
    let keys = gaps.iter().filter_map(key_of).filter(|(fleet, _)| fleet != repo);
    let shown = keys_for_other_tracker(scanned, keys.collect());
    for gap in &mut gaps {
        if let Some(id) = key_of(gap).and_then(|key| shown.get(&key)) {
            gap.id.clone_from(id);
            for text in [&mut gap.gap, &mut gap.fix, &mut gap.feature] {
                *text = for_other_tracker(scanned, text);
            }
        }
    }
    gaps
}

pub(super) fn masked(scanned: &RepoConfig, repo: &str, items: &[SetupItem]) -> Vec<SetupItem> {
    let key_of = |it: &SetupItem| it.fleet.clone().map(|fleet| (fleet, it.item.clone()));
    let keys = items.iter().filter_map(key_of).filter(|(fleet, _)| fleet != repo);
    let shown = keys_for_other_tracker(scanned, keys.collect());
    let masked = items.iter().map(|it| match key_of(it).and_then(|key| shown.get(&key)) {
        Some(item) => SetupItem {
            item: item.clone(),
            report: for_other_tracker(scanned, &it.report),
            fleet: it.fleet.clone(),
        },
        None => it.clone(),
    });
    masked.collect()
}

pub(super) type ToolsByKey = BTreeMap<Key, BTreeSet<String>>;

pub(super) fn note_tools(gaps: &[Gap], tools_by_key: &mut ToolsByKey) {
    for gap in gaps {
        if let (Some(key), Scope::Tool { tool, .. }) = (key_of(gap), &gap.scope) {
            tools_by_key.entry(key).or_default().insert(tool.clone());
        }
    }
}

pub(super) fn tool_closure_blocked(fleet: &str, key: &str, state: &ToolFleetState) -> bool {
    let is_unsure = |tool: &str| state.failed_tools.contains(tool) || !state.verified_tools.contains(tool);
    match state.tools_by_key.get(&(fleet.to_string(), key.to_string())) {
        Some(tools) => tools.iter().any(|tool| is_unsure(tool)),
        None => key.split_once(':').is_some_and(|(tool, _)| is_unsure(tool)),
    }
}

pub(super) fn retire_superseded(active_by_tool: &mut BTreeMap<String, Vec<Gap>>, retired: &BTreeSet<String>) {
    for (tool, gaps) in active_by_tool.iter_mut() {
        gaps.retain(|gap| match gap.id.split_once(':') {
            Some((_, rest)) => !retired.contains(&format!("{tool}:{rest}")),
            None => true,
        });
    }
    active_by_tool.retain(|_, gaps| !gaps.is_empty());
}

pub fn parse_items_jsonl_checked(raw: &str) -> Result<Vec<SetupItem>> {
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: SetupItem = serde_json::from_str(trimmed)
            .with_context(|| format!("invalid JSONL item on line {}", idx.saturating_add(1)))?;
        if item.item.trim().is_empty() {
            anyhow::bail!("empty `item` key on line {}", idx.saturating_add(1));
        }
        out.push(item);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ScheduledJobConfig;
    use crate::setup_scan::job_config;
    use serde_json::json;

    #[test]
    fn bug_199_only_what_goes_to_another_repo_is_masked() {
        let scanned = RepoConfig {
            private_names: vec!["Globex".into()],
            ..RepoConfig::default()
        };
        let token = concat!("ghp_", "1234567890abcdef1234");
        let item = |fleet: Option<&str>| SetupItem {
            item: "globex-lint:globex rule".into(),
            report: format!("globex.toml is missing\nsent {token} to it"),
            fleet: fleet.map(Into::into),
        };
        let other = SetupItem {
            item: "***-lint:*** rule".into(),
            report: "***.toml is missing\nsent <redacted> to it".into(),
            fleet: Some("tool".into()),
        };
        let items = [item(None), item(Some("app")), item(Some("tool"))];
        let expected = [item(None), item(Some("app")), other];
        assert_eq!(masked(&scanned, "app", &items), expected);
    }

    #[test]
    fn bug_199_two_gaps_that_look_the_same_when_masked_stay_two() {
        let scanned = RepoConfig {
            private_names: vec!["Globex".into(), "Initech".into()],
            ..RepoConfig::default()
        };
        let keys = [
            ("a", "lint:initech"),
            ("a", "lint:globex"),
            ("a", "lint:rule"),
            ("b", "lint:initech"),
        ];
        let keys = keys.map(|(fleet, key)| (fleet.to_string(), key.to_string()));
        let shown = keys_for_other_tracker(&scanned, keys.into());
        let shown: Vec<&str> = shown.values().map(String::as_str).collect();
        assert_eq!(shown, ["lint:***", "lint:*** (2)", "lint:rule", "lint:***"]);
    }

    #[test]
    fn bug_199_a_retired_gap_is_found_by_its_tool_when_its_name_is_masked() -> Result<()> {
        let scope = Scope::Tool {
            tool: "globex-lint".into(),
            fleet: Some("tool".into()),
        };
        let gap = json!({"id": "***-lint:no-setup-json", "gap": "", "fix": "", "scope": scope, "required": true, "feature": ""});
        let mut active = BTreeMap::from([("globex-lint".to_string(), vec![serde_json::from_value::<Gap>(gap)?])]);
        retire_superseded(&mut active, &BTreeSet::from(["globex-lint:other".into()]));
        assert_eq!(active.len(), 1);
        retire_superseded(&mut active, &BTreeSet::from(["globex-lint:no-setup-json".into()]));
        assert_eq!(active.len(), 0);
        Ok(())
    }

    #[test]
    fn setup_job_is_overridable_key_by_key() {
        let mut rcfg = RepoConfig::default();
        let default_job = job_config(&rcfg);
        assert!(default_job.enabled);
        assert_eq!(default_job.interval(), 86_400);
        assert!(default_job.close_gone());

        rcfg.job.insert(
            "setup".into(),
            ScheduledJobConfig {
                kind: "command".into(),
                interval_secs: Some(3600),
                ..ScheduledJobConfig::default()
            },
        );
        let overridden = job_config(&rcfg);
        assert_eq!(overridden.interval(), 3600);
        assert!(overridden.close_gone());

        rcfg.job.insert(
            "setup".into(),
            ScheduledJobConfig {
                close_gone: Some(false),
                ..overridden
            },
        );
        assert!(!job_config(&rcfg).close_gone());
    }
}
