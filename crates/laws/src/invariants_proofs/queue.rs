use crate::queue::{goes_before, place, Rank, Slot};

#[cfg(not(feature = "deep"))]
const N: usize = 3;
#[cfg(feature = "deep")]
const N: usize = 4;

fn same_rank(a: Option<Rank>, b: Option<Rank>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.ahead == y.ahead && x.fraction.to_bits() == y.fraction.to_bits(),
        _ => false,
    }
}

fn queue() -> [Slot; N] {
    let ranks: [Option<Rank>; N] = kani::any();
    let mut q = [Slot { id: 0, rank: None }; N];
    let mut id = 0;
    for (slot, rank) in q.iter_mut().zip(ranks) {
        *slot = Slot { id, rank };
        id += 1;
    }
    q
}

#[kani::proof]
#[kani::unwind(6)]
fn place_keeps_slots_and_permutes_the_queue() {
    let before = queue();
    let mut after = before;
    place(&mut after);

    for (b, a) in before.iter().zip(after.iter()) {
        // Idea slots stay idea slots; every other entry keeps its slot.
        assert!(b.rank.is_some() == a.rank.is_some());
        if b.rank.is_none() {
            assert!(a.id == b.id);
        }
    }
    // Every original entry appears exactly once, carrying its own rank.
    for b in &before {
        let mut seen = 0;
        for a in &after {
            if a.id == b.id {
                seen += 1;
                assert!(same_rank(a.rank, b.rank));
            }
        }
        assert!(seen == 1);
    }
}

#[kani::proof]
#[kani::unwind(6)]
fn place_sorts_ideas_stably() {
    let mut q = queue();
    place(&mut q);

    let mut last: Option<Slot> = None;
    for s in &q {
        if let Some(rank) = s.rank {
            if let Some(prev) = last {
                if let Some(prank) = prev.rank {
                    // No idea is placed after one it goes before.
                    assert!(!goes_before(rank, prank));
                    // Ties keep queue order (ids are original positions).
                    if !goes_before(prank, rank) {
                        assert!(prev.id < s.id);
                    }
                }
            }
            last = Some(*s);
        }
    }
}
