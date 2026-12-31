#[macro_export]
macro_rules! checks_pass {
    () => {
        fn run_checks(
            &self,
            _: &::std::path::Path,
            _: &str,
            _: &::std::collections::BTreeMap<String, String>,
        ) -> ::anyhow::Result<(bool, String)> {
            Ok((true, "ok".into()))
        }
    };
}

#[macro_export]
macro_rules! folders {
    ($me:ident, $place:pat => $folder:expr) => {
        $crate::folders!(prepare: $me, $place => $folder);
        $crate::folders!(prepare_job: $me, $place => $folder);
    };
    (prepare: $me:ident, $place:pat => $folder:expr) => {
        fn prepare(
            &$me,
            _: &str,
            _: &$crate::test_support::RepoConfig,
            issue: u64,
            _: &str,
        ) -> ::anyhow::Result<::std::path::PathBuf> {
            let $place = format!("issue-{issue}");
            Ok($folder)
        }
    };
    (prepare_job: $me:ident, $place:pat => $folder:expr) => {
        fn prepare_job(
            &$me,
            _: &str,
            _: &$crate::test_support::RepoConfig,
            job: &str,
        ) -> ::anyhow::Result<::std::path::PathBuf> {
            let $place = format!("job-{job}");
            Ok($folder)
        }
    };
}

#[macro_export]
macro_rules! cases {
    ($($run:ident { $($name:ident: $($arg:expr),+;)+ })+) => {$(
        mod $run {$(
            #[test]
            fn $name() -> ::anyhow::Result<()> {
                super::$run($($arg),+)
            }
        )+}
    )+};
}
