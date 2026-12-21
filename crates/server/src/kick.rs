//! Event-driven drive kicks: Shed lane events, Anvil webhooks and answered asks ask for a drive tick now; the
//! daemon gathers them for a short debounce. A tick covers the named repos and any peers waiting for a shared
//! resource that has become available. The periodic tick covers anything no event reported.

use drover_core::DroverService;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{broadcast, Notify};

/// What the kicks gathered since the last tick ask to drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// Every repo.
    All,
    /// Only these repos.
    Repos(BTreeSet<String>),
}

/// Kicks gathered until the drive loop takes them. Cheap to call from any thread.
#[derive(Default)]
pub(crate) struct Kicks {
    pending: Mutex<Option<Target>>,
    notify: Notify,
}

impl Kicks {
    /// Ask for a drive tick of `repo` (every repo for `None`) and wake the drive loop.
    pub(crate) fn kick(&self, repo: Option<&str>) {
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            *pending = Some(match (pending.take(), repo) {
                (Some(Target::All), _) | (_, None) => Target::All,
                (Some(Target::Repos(mut set)), Some(r)) => {
                    set.insert(r.to_string());
                    Target::Repos(set)
                }
                (None, Some(r)) => Target::Repos(BTreeSet::from([r.to_string()])),
            });
        }
        self.notify.notify_one();
    }

    /// Take what was gathered, leaving nothing pending.
    pub(crate) fn take(&self) -> Option<Target> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// Wait for the next kick (returns at once when one came since the last wait).
    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }
}

/// Run the drive loop: a tick for each batch of kicks (gathered for `debounce`), and when `fallback` is set, a
/// full tick at that interval as a safety net. A full tick also clears the kicks it covers.
pub(crate) async fn drive_loop(
    service: Arc<DroverService>,
    kicks: Arc<Kicks>,
    events_tx: broadcast::Sender<()>,
    fallback: Option<Duration>,
    debounce: Duration,
) {
    let mut interval = tokio::time::interval(fallback.unwrap_or(Duration::from_hours(1)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let (target, actor) = tokio::select! {
            _ = interval.tick(), if fallback.is_some() => {
                drop(kicks.take());
                (Some(Target::All), "daemon")
            }
            () = kicks.notified() => {
                tokio::time::sleep(debounce).await;
                (kicks.take(), "kick")
            }
        };
        let Some(target) = target else { continue };
        let svc = Arc::clone(&service);
        drop(tokio::task::spawn_blocking(move || drive(&svc, &target, actor, fallback.is_some())).await);
        drop(events_tx.send(()));
    }
}

/// One drive tick of `target`. A repo that no longer exists is skipped.
fn drive(svc: &Arc<DroverService>, target: &Target, actor: &str, automatic: bool) {
    // Webhook-only mode has no completion hook or fallback tick. Finish that request synchronously.
    match target {
        Target::All if !automatic => drop(svc.drive_now(None, actor)),
        Target::Repos(repos) if !automatic => drop(svc.drive_kicked(repos, actor)),
        Target::All => drop(svc.drive_daemon(None, actor)),
        Target::Repos(repos) => drop(svc.drive_daemon(Some(repos), actor)),
    }
}

/// Follow Shed's event stream for drover's lanes on a thread of its own, kicking the lane's repo when a turn
/// ends, a lane pushes, or a lane exits. Reconnects every `retry` while Shed is down.
pub(crate) fn spawn_shed_follower(socket: std::path::PathBuf, kicks: Arc<Kicks>, retry: Duration) {
    std::thread::spawn(move || {
        drover_core::shed::follow_lane_events(&socket, retry, &|| true, &|repo, _reason| kicks.kick(repo));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repos(names: &[&str]) -> Target {
        Target::Repos(names.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn kicks_gather_repos_until_taken() {
        let kicks = Kicks::default();
        assert_eq!(kicks.take(), None);
        kicks.kick(Some("b"));
        kicks.kick(Some("a"));
        kicks.kick(Some("b"));
        assert_eq!(kicks.take(), Some(repos(&["a", "b"])));
        assert_eq!(kicks.take(), None, "taking leaves nothing pending");
    }

    #[test]
    fn a_kick_for_every_repo_wins_over_named_ones() {
        let kicks = Kicks::default();
        kicks.kick(Some("a"));
        kicks.kick(None);
        kicks.kick(Some("b"));
        assert_eq!(kicks.take(), Some(Target::All));
    }

    #[tokio::test]
    async fn a_kick_before_the_wait_still_wakes_it() -> anyhow::Result<()> {
        let kicks = Kicks::default();
        kicks.kick(Some("a"));
        tokio::time::timeout(Duration::from_secs(1), kicks.notified()).await?;
        Ok(())
    }
}
