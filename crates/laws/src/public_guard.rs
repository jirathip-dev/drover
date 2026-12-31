/// The marker Drover writes in place of a secret.
pub const REDACTED: &str = "<redacted>";

#[cfg(any(test, kani))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) enum PeerKind {
    UnknownHost,
    MixedContent { same_path: bool },
    Other,
}

#[cfg(any(test, kani))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) struct PeerFinding {
    pub same_endpoint: bool,
    pub kind: PeerKind,
}

#[cfg(any(test, kani))]
#[must_use]
pub(crate) fn discloses(peer: PeerFinding) -> bool {
    peer.same_endpoint
        && match peer.kind {
            PeerKind::UnknownHost => true,
            PeerKind::MixedContent { same_path } => same_path,
            PeerKind::Other => false,
        }
}

#[cfg(any(test, kani))]
#[must_use]
pub(crate) fn contains_redacted(path: &[u8]) -> bool {
    path.windows(REDACTED.len()).any(|w| w == REDACTED.as_bytes())
}

#[cfg(any(test, kani))]
#[must_use]
pub(crate) fn must_hold(security: bool, path: &[u8], peers: &[PeerFinding]) -> bool {
    security || contains_redacted(path) || peers.iter().any(|p| discloses(*p))
}

#[cfg(any(test, kani))]
#[must_use]
pub(crate) fn may_file(is_public: bool, held: bool) -> bool {
    !(is_public && held)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn peer(same_endpoint: bool, kind: PeerKind) -> PeerFinding {
        PeerFinding { same_endpoint, kind }
    }

    #[test]
    fn discloses_only_sensitive_peers_on_the_same_endpoint() {
        assert!(discloses(peer(true, PeerKind::UnknownHost)));
        assert!(discloses(peer(true, PeerKind::MixedContent { same_path: true })));
        assert!(!discloses(peer(true, PeerKind::MixedContent { same_path: false })));
        assert!(!discloses(peer(true, PeerKind::Other)));
        assert!(!discloses(peer(false, PeerKind::UnknownHost)));
        assert!(!discloses(peer(false, PeerKind::MixedContent { same_path: true })));
    }

    #[test]
    fn contains_redacted_finds_the_marker_anywhere() {
        assert!(contains_redacted(b"<redacted>"));
        assert!(contains_redacted(b"/api/<redacted>"));
        assert!(contains_redacted(b"<redacted>/users"));
        assert!(contains_redacted(b"/a/<redacted>/b"));
        assert!(!contains_redacted(b"/api/users"));
        assert!(!contains_redacted(b"<redacted"));
        assert!(!contains_redacted(b"redacted>"));
        assert!(!contains_redacted(b""));
    }

    #[test]
    fn must_hold_security_redacted_and_disclosing_findings() {
        assert!(must_hold(true, b"/ok", &[]));
        assert!(must_hold(false, b"/x/<redacted>", &[]));
        assert!(must_hold(false, b"/ok", &[peer(true, PeerKind::UnknownHost)]));
        assert!(must_hold(
            false,
            b"/ok",
            &[peer(false, PeerKind::UnknownHost), peer(true, PeerKind::UnknownHost)]
        ));
        assert!(!must_hold(false, b"/ok", &[]));
        assert!(!must_hold(
            false,
            b"/ok",
            &[peer(false, PeerKind::UnknownHost), peer(true, PeerKind::Other)]
        ));
    }

    #[test]
    fn may_file_refuses_only_held_findings_on_public_trackers() {
        assert!(may_file(false, false));
        assert!(may_file(false, true));
        assert!(may_file(true, false));
        assert!(!may_file(true, true));
    }
}
