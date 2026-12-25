use super::RepoConfig;

pub(crate) const BUG_LABELS: [&str; 2] = ["bug", "repro"];

pub(crate) fn architect_label(cfg: &RepoConfig) -> String {
    cfg.role_labels
        .get("architect")
        .and_then(|labels| labels.iter().find(|l| l.as_str() != "*"))
        .cloned()
        .unwrap_or_else(|| "architect".into())
}
