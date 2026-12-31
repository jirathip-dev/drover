#[macro_export]
macro_rules! host_calls {
    ($me:ident.$host:tt: $($call:ident)+) => { $($crate::host_calls!(@$call $me.$host);)+ };
    (@provider_name $me:ident.$host:tt) => {
        fn provider_name(&$me) -> &'static str { $me.$host.provider_name() }
    };
    (@list_issues $me:ident.$host:tt) => {
        fn list_issues(&$me, open_only: bool) -> ::anyhow::Result<Vec<$crate::model::HostIssue>> { $me.$host.list_issues(open_only) }
    };
    (@get_issue $me:ident.$host:tt) => {
        fn get_issue(&$me, number: u64) -> ::anyhow::Result<$crate::model::HostIssue> { $me.$host.get_issue(number) }
    };
    (@create_issue $me:ident.$host:tt) => {
        fn create_issue(&$me, title: &str, body: &str, labels: &[String]) -> ::anyhow::Result<$crate::model::HostIssue> {
            $me.$host.create_issue(title, body, labels)
        }
    };
    (@comment_issue $me:ident.$host:tt) => {
        fn comment_issue(&$me, number: u64, body: &str) -> ::anyhow::Result<()> { $me.$host.comment_issue(number, body) }
    };
    (@edit_issue_body $me:ident.$host:tt) => {
        fn edit_issue_body(&$me, number: u64, body: &str) -> ::anyhow::Result<()> { $me.$host.edit_issue_body(number, body) }
    };
    (@close_issue $me:ident.$host:tt) => {
        fn close_issue(&$me, number: u64) -> ::anyhow::Result<()> { $me.$host.close_issue(number) }
    };
    (@add_labels $me:ident.$host:tt) => {
        fn add_labels(&$me, number: u64, labels: &[String]) -> ::anyhow::Result<()> { $me.$host.add_labels(number, labels) }
    };
    (@list_prs $me:ident.$host:tt) => {
        fn list_prs(&$me, open_only: bool) -> ::anyhow::Result<Vec<$crate::model::HostPr>> { $me.$host.list_prs(open_only) }
    };
    (@list_open_prs $me:ident.$host:tt) => {
        fn list_open_prs(&$me) -> ::anyhow::Result<Vec<$crate::model::HostPr>> { $me.$host.list_open_prs() }
    };
    (@get_pr $me:ident.$host:tt) => {
        fn get_pr(&$me, number: u64) -> ::anyhow::Result<$crate::model::HostPr> { $me.$host.get_pr(number) }
    };
    (@create_pr $me:ident.$host:tt) => {
        fn create_pr(&$me, title: &str, body: &str, head: &str, base: &str) -> ::anyhow::Result<$crate::model::HostPr> {
            $me.$host.create_pr(title, body, head, base)
        }
    };
    (@edit_pr $me:ident.$host:tt) => {
        fn edit_pr(&$me, number: u64, title: Option<&str>, body: Option<&str>) -> ::anyhow::Result<()> {
            $me.$host.edit_pr(number, title, body)
        }
    };
    (@mark_pr_ready $me:ident.$host:tt) => {
        fn mark_pr_ready(&$me, number: u64) -> ::anyhow::Result<()> { $me.$host.mark_pr_ready(number) }
    };
    (@pr_diff $me:ident.$host:tt) => {
        fn pr_diff(&$me, number: u64) -> ::anyhow::Result<String> { $me.$host.pr_diff(number) }
    };
    (@pr_changed_files $me:ident.$host:tt) => {
        fn pr_changed_files(&$me, number: u64) -> ::anyhow::Result<Vec<String>> { $me.$host.pr_changed_files(number) }
    };
    (@pr_checks $me:ident.$host:tt) => {
        fn pr_checks(&$me, pr: &$crate::model::HostPr) -> ::anyhow::Result<$crate::model::CheckState> { $me.$host.pr_checks(pr) }
    };
    (@pr_check_runs $me:ident.$host:tt) => {
        fn pr_check_runs(&$me, pr: &$crate::model::HostPr) -> ::anyhow::Result<Vec<$crate::model::CheckRunInfo>> {
            $me.$host.pr_check_runs(pr)
        }
    };
    (@post_commit_status $me:ident.$host:tt) => {
        fn post_commit_status(&$me, sha: &str, state: &str, context: &str, text: &str) -> ::anyhow::Result<()> {
            $me.$host.post_commit_status(sha, state, context, text)
        }
    };
    (@merge_pr $me:ident.$host:tt) => {
        fn merge_pr(&$me, target: &$crate::model::PendingMerge, grant: &$crate::MayMerge) -> ::anyhow::Result<()> {
            $me.$host.merge_pr(target, grant)
        }
    };
}
