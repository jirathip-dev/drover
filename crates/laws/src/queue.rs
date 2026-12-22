//! Ratchet idea placement in a repo queue: ideas are re-sorted among the slots ideas already hold.
//!
//! Non-idea entries keep their slots, idea slots stay idea slots, the result is a permutation of the queue, ideas
//! come ahead-first then biggest share first, and ties keep their queue order (a stable sort).

use core::cmp::Ordering;

/// How an idea ranks: queued ahead of the rest, then by its fraction of the whole goal.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Rank {
    pub ahead: bool,
    pub fraction: f64,
}

/// One queue entry: its issue number and, for an idea, its rank.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct Slot {
    pub id: u64,
    pub rank: Option<Rank>,
}

/// Whether an idea ranked `a` goes strictly before one ranked `b`: ahead first, then the bigger fraction
/// (`f64::total_cmp`, so every float including NaN has a place).
#[must_use]
pub(crate) fn goes_before(a: Rank, b: Rank) -> bool {
    match (a.ahead, b.ahead) {
        (true, false) => true,
        (false, true) => false,
        _ => a.fraction.total_cmp(&b.fraction) == Ordering::Greater,
    }
}

fn rank_at(order: &[Slot], i: usize) -> Option<Rank> {
    order.get(i).and_then(|s| s.rank)
}

fn previous_idea(order: &[Slot], before: usize) -> Option<usize> {
    order.get(..before)?.iter().rposition(|s| s.rank.is_some())
}

/// Re-sort the ideas in `order` among the slots ideas hold (stable insertion sort over idea slots only).
pub fn place(order: &mut [Slot]) {
    for i in 0..order.len() {
        let mut cur = i;
        while let Some(me) = rank_at(order, cur) {
            let Some(prev) = previous_idea(order, cur) else {
                break;
            };
            let Some(them) = rank_at(order, prev) else {
                break;
            };
            if !goes_before(me, them) {
                break;
            }
            order.swap(prev, cur);
            cur = prev;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn idea(id: u64, ahead: bool, fraction: f64) -> Slot {
        Slot {
            id,
            rank: Some(Rank { ahead, fraction }),
        }
    }

    const fn plain(id: u64) -> Slot {
        Slot { id, rank: None }
    }

    fn ids(order: &[Slot]) -> [u64; 6] {
        let mut out = [0; 6];
        for (o, s) in out.iter_mut().zip(order) {
            *o = s.id;
        }
        out
    }

    #[test]
    fn goes_before_orders_ahead_then_fraction() {
        let r = |ahead, fraction| Rank { ahead, fraction };
        assert!(goes_before(r(true, 0.1), r(false, 0.9)));
        assert!(!goes_before(r(false, 0.9), r(true, 0.1)));
        assert!(goes_before(r(false, 0.5), r(false, 0.4)));
        assert!(!goes_before(r(false, 0.4), r(false, 0.5)));
        assert!(!goes_before(r(false, 0.5), r(false, 0.5)));
        assert!(goes_before(r(true, 1.0), r(true, 0.5)));
        assert!(!goes_before(r(true, 0.5), r(true, 0.5)));
    }

    #[test]
    fn ideas_resort_among_idea_slots_and_others_stay() {
        let mut q = [
            plain(1),
            idea(2, false, 0.2),
            plain(3),
            idea(4, true, 0.5),
            idea(5, false, 0.6),
            plain(6),
        ];
        place(&mut q);
        assert_eq!(ids(&q), [1, 4, 3, 5, 2, 6]);
    }

    #[test]
    fn ties_keep_queue_order() {
        let mut q = [
            idea(1, false, 0.3),
            idea(2, false, 0.3),
            plain(3),
            idea(4, false, 0.3),
            idea(5, true, 1.0),
            idea(6, true, 1.0),
        ];
        place(&mut q);
        assert_eq!(ids(&q), [5, 6, 3, 1, 2, 4]);
    }

    #[test]
    fn empty_and_idea_free_queues_are_unchanged() {
        let mut empty: [Slot; 0] = [];
        place(&mut empty);
        let mut q = [plain(3), plain(1), plain(2), plain(9), plain(8), plain(7)];
        place(&mut q);
        assert_eq!(ids(&q), [3, 1, 2, 9, 8, 7]);
    }
}
