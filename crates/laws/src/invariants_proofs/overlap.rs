use crate::overlap::{earlier, may_wait_on, Peer, QueueKey};

#[kani::proof]
fn overlap_wait_is_irreflexive_and_antisymmetric() {
    let a: Peer = kani::any();
    let b: Peer = kani::any();
    assert!(!may_wait_on(a.key, a));
    assert!(!(may_wait_on(a.key, b) && may_wait_on(b.key, a)));
    if may_wait_on(a.key, b) {
        assert!(earlier(b.key, a.key));
        assert!(b.stage.can_land() && !b.asked && !b.blocked_on_me);
    }
}

#[kani::proof]
fn overlap_wait_has_no_three_cycle() {
    let a: Peer = kani::any();
    let b: Peer = kani::any();
    let c: Peer = kani::any();
    assert!(!(may_wait_on(a.key, b) && may_wait_on(b.key, c) && may_wait_on(c.key, a)));
    let (x, y, z): (QueueKey, QueueKey, QueueKey) = (a.key, b.key, c.key);
    if earlier(x, y) && earlier(y, z) {
        assert!(earlier(x, z));
    }
    assert!(x == y || earlier(x, y) || earlier(y, x));
}
