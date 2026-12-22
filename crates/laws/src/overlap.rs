//! Overlap serialization: which earlier open PR a later PR touching the same files waits for.
//!
//! Waiting follows the strict queue order `(position, issue)`, so the wait-for relation is irreflexive,
//! antisymmetric and acyclic: two PRs can never wait on each other (no deadlock).

use crate::stage::Stage;

/// A queue entry's place: its queue position, ties broken by issue number.
///
/// The derived order compares `position` first, then `issue`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct QueueKey {
    pub position: i64,
    pub issue: u64,
}

/// What the overlap check knows about another open PR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Peer {
    pub key: QueueKey,
    pub stage: Stage,
    /// The peer is waiting on an owner ask.
    pub asked: bool,
    /// The peer is itself blocked on `me` (waiting would deadlock).
    pub blocked_on_me: bool,
}

/// Whether `a` is queued strictly before `b`.
#[must_use]
pub fn earlier(a: QueueKey, b: QueueKey) -> bool {
    a < b
}

/// Whether the PR at `me` should wait for an overlapping `peer`: the peer is queued strictly earlier and can still
/// land (not terminal, parked, waiting on an ask, or blocked on `me`).
#[must_use]
pub fn may_wait_on(me: QueueKey, peer: Peer) -> bool {
    earlier(peer.key, me) && peer.stage.can_land() && !peer.asked && !peer.blocked_on_me
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn key(position: i64, issue: u64) -> QueueKey {
        QueueKey { position, issue }
    }

    const fn live(k: QueueKey) -> Peer {
        Peer {
            key: k,
            stage: Stage::Review,
            asked: false,
            blocked_on_me: false,
        }
    }

    #[test]
    fn earlier_orders_by_position_then_issue() {
        assert!(earlier(key(1, 9), key(2, 1)));
        assert!(!earlier(key(2, 1), key(1, 9)));
        assert!(earlier(key(3, 4), key(3, 5)));
        assert!(!earlier(key(3, 5), key(3, 4)));
        assert!(!earlier(key(3, 5), key(3, 5)));
        assert!(earlier(key(-1, 0), key(0, 0)));
    }

    #[test]
    fn waits_only_on_a_strictly_earlier_peer_that_can_land() {
        let me = key(5, 50);
        assert!(may_wait_on(me, live(key(4, 99))));
        assert!(may_wait_on(me, live(key(5, 49))));
        assert!(!may_wait_on(me, live(me)));
        assert!(!may_wait_on(me, live(key(5, 51))));
        assert!(!may_wait_on(me, live(key(6, 1))));
        for stage in [Stage::Merged, Stage::Closed, Stage::Parked, Stage::WaitingAsk] {
            assert!(
                !may_wait_on(
                    me,
                    Peer {
                        stage,
                        ..live(key(1, 1))
                    }
                ),
                "{stage:?}"
            );
        }
        assert!(may_wait_on(
            me,
            Peer {
                stage: Stage::Queued,
                ..live(key(1, 1))
            }
        ));
        assert!(!may_wait_on(
            me,
            Peer {
                asked: true,
                ..live(key(1, 1))
            }
        ));
        assert!(!may_wait_on(
            me,
            Peer {
                blocked_on_me: true,
                ..live(key(1, 1))
            }
        ));
    }

    #[test]
    fn two_prs_never_wait_on_each_other() {
        let (a, b) = (key(1, 2), key(1, 3));
        assert!(may_wait_on(b, live(a)));
        assert!(!may_wait_on(a, live(b)));
    }
}
