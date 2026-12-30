use crate::shutdown::Shutdown;
use drover_core::DroverService;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{broadcast, Notify};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    All,
    Repos(BTreeSet<String>),
}

#[derive(Default)]
pub(crate) struct Kicks {
    pending: Mutex<Option<Target>>,
    notify: Notify,
}

impl Kicks {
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

    pub(crate) fn take(&self) -> Option<Target> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    pub(crate) async fn notified(&self) {
        self.notify.notified().await;
    }
}

pub(crate) async fn drive_loop(
    service: Arc<DroverService>,
    kicks: Arc<Kicks>,
    events_tx: broadcast::Sender<()>,
    fallback: Option<Duration>,
    debounce: Duration,
    shutdown: Shutdown,
) {
    let mut interval = tokio::time::interval(fallback.unwrap_or(Duration::from_hours(1)));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let next = async {
            tokio::select! {
                _ = interval.tick(), if fallback.is_some() => {
                    drop(kicks.take());
                    (Some(Target::All), "daemon")
                }
                () = kicks.notified() => {
                    tokio::time::sleep(debounce).await;
                    (kicks.take(), "kick")
                }
            }
        };
        let Some((target, actor)) = shutdown.unless_begun(next).await else {
            return;
        };
        let Some(target) = target else { continue };
        let svc = Arc::clone(&service);
        drop(tokio::task::spawn_blocking(move || drive(&svc, &target, actor, fallback.is_some())).await);
        drop(events_tx.send(()));
    }
}

fn drive(svc: &Arc<DroverService>, target: &Target, actor: &str, automatic: bool) {
    match target {
        Target::All if !automatic => drop(svc.drive_now(None, actor)),
        Target::Repos(repos) if !automatic => drop(svc.drive_kicked(repos, actor)),
        Target::All => drop(svc.drive_daemon(None, actor)),
        Target::Repos(repos) => drop(svc.drive_daemon(Some(repos), actor)),
    }
}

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
