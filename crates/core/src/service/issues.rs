use super::DroverService;
use crate::model::HostIssue;
use anyhow::Result;

impl DroverService {
    /// File an issue that a person or an agent wrote. On a public tracker it is refused when it holds a private name.
    pub fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
        enqueue: bool,
        actor: &str,
    ) -> Result<HostIssue> {
        let typed = [("title", title), ("text", body)].into_iter();
        let typed = typed.chain(labels.iter().map(|l| ("label", l.as_str())));
        self.read_cfg()?.repo(repo)?.refuse_typed_names(typed)?;
        self.file_issue(repo, title, body, labels, enqueue, actor)
    }

    pub(crate) fn file_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[String],
        enqueue: bool,
        actor: &str,
    ) -> Result<HostIssue> {
        let issue = self.host(repo)?.create_issue(title, body, labels)?;
        if enqueue {
            let _ = self.with_store(|s| {
                s.queue_add_labeled(repo, issue.number, Some(&issue.title), Some(&issue.url), labels, actor)
            })?;
        }
        Ok(issue)
    }
}
