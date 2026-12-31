#[macro_export]
macro_rules! lane_calls {
    ($me:ident.$runner:tt: $($call:ident)+) => { $($crate::lane_calls!(@$call $me.$runner);)+ };
    (@list_lanes $me:ident.$runner:tt) => {
        fn list_lanes(&$me, repo: Option<&str>) -> ::anyhow::Result<Vec<$crate::test_support::LaneInfo>> {
            $me.$runner.list_lanes(repo)
        }
    };
    (@spawn_lane $me:ident.$runner:tt) => {
        fn spawn_lane(&$me, spec: &$crate::shed::SpawnSpec) -> ::anyhow::Result<$crate::test_support::LaneInfo> {
            $me.$runner.spawn_lane(spec)
        }
    };
    (@read_lane $me:ident.$runner:tt) => {
        fn read_lane(&$me, name: &str, lines: usize) -> ::anyhow::Result<String> { $me.$runner.read_lane(name, lines) }
    };
    (@close_lane $me:ident.$runner:tt) => {
        fn close_lane(&$me, name: &str) -> ::anyhow::Result<$crate::shed::Closed> { $me.$runner.close_lane(name) }
    };
    (@send_lane $me:ident.$runner:tt) => {
        fn send_lane(&$me, name: &str, text: &$crate::cloud::Cleared<'_>) -> ::anyhow::Result<()> {
            $me.$runner.send_lane(name, text)
        }
    };
    (@accounts $me:ident.$runner:tt) => {
        fn accounts(&$me, provider: &str) -> ::anyhow::Result<Vec<$crate::test_support::AccountInfo>> {
            $me.$runner.accounts(provider)
        }
    };
}
