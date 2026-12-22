use super::prefix;
use crate::public_guard::{contains_redacted, discloses, may_file, must_hold, PeerFinding, PeerKind, REDACTED};

#[cfg(not(feature = "deep"))]
const PATH_LEN: usize = 12;
#[cfg(feature = "deep")]
const PATH_LEN: usize = 16;
const PEERS: usize = 3;

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(14))]
#[cfg_attr(feature = "deep", kani::unwind(18))]
fn public_tracker_never_receives_held_findings() {
    let security: bool = kani::any();
    let raw_path: [u8; PATH_LEN] = kani::any();
    let path = prefix(&raw_path);
    let raw_peers: [PeerFinding; PEERS] = kani::any();
    let peers = prefix(&raw_peers);
    let is_public: bool = kani::any();

    let held = must_hold(security, path, peers);
    let disclosing = peers.iter().any(|p| discloses(*p));
    // Held exactly when security, redacted, or disclosing a co-occurring finding.
    assert!(held == (security || contains_redacted(path) || disclosing));
    if is_public && (security || contains_redacted(path) || disclosing) {
        assert!(!may_file(is_public, held));
    }
    // A private tracker always receives the (redacted) finding.
    assert!(may_file(false, held));
}

#[kani::proof]
#[cfg_attr(not(feature = "deep"), kani::unwind(14))]
#[cfg_attr(feature = "deep", kani::unwind(18))]
fn redacted_path_is_always_held_off_public_trackers() {
    let raw_path: [u8; PATH_LEN] = kani::any();
    let marker = REDACTED.as_bytes();
    let at: usize = kani::any_where(|i| *i <= PATH_LEN - marker.len());
    let mut path = raw_path;
    let mut i = 0;
    while i < marker.len() {
        if let (Some(dst), Some(src)) = (path.get_mut(at + i), marker.get(i)) {
            *dst = *src;
        }
        i += 1;
    }
    assert!(contains_redacted(&path));
    assert!(!may_file(true, must_hold(false, &path, &[])));
}

#[kani::proof]
fn only_same_endpoint_sensitive_peers_disclose() {
    let p: PeerFinding = kani::any();
    let expected = p.same_endpoint
        && matches!(
            p.kind,
            PeerKind::UnknownHost | PeerKind::MixedContent { same_path: true }
        );
    assert!(discloses(p) == expected);
}
