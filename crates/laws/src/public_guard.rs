//! Public-tracker isolation (`PUBLIC_FINDING`): which HAR findings must never be filed to a public tracker.

/// The marker the HAR scrubber writes in place of a secret.
pub const REDACTED: &str = "<redacted>";

/// The kind of another finding in the same batch, as far as disclosure goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub enum PeerKind {
    /// Requests to an unknown host: the endpoint itself is sensitive.
    UnknownHost,
    /// Mixed content; `same_path` when its path (or path template) is the finding's path.
    MixedContent { same_path: bool },
    /// Any other kind discloses nothing about the finding's endpoint.
    Other,
}

/// Another finding in the batch, relative to the finding being filed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub struct PeerFinding {
    /// Same screen and host as the finding being filed.
    pub same_endpoint: bool,
    pub kind: PeerKind,
}

/// Whether filing the finding publicly would disclose `peer` through the shared endpoint metadata.
#[must_use]
pub(crate) fn discloses(peer: PeerFinding) -> bool {
    peer.same_endpoint
        && match peer.kind {
            PeerKind::UnknownHost => true,
            PeerKind::MixedContent { same_path } => same_path,
            PeerKind::Other => false,
        }
}

/// Whether `path` carries the scrubber's [`REDACTED`] marker anywhere.
#[must_use]
pub(crate) fn contains_redacted(path: &[u8]) -> bool {
    path.windows(REDACTED.len()).any(|w| w == REDACTED.as_bytes())
}

/// Whether a finding must be held off a public tracker: it is a security finding, its path was redacted, or its
/// endpoint would disclose a co-occurring finding in `peers`.
#[must_use]
pub fn must_hold(security: bool, path: &[u8], peers: &[PeerFinding]) -> bool {
    security || contains_redacted(path) || peers.iter().any(|p| discloses(*p))
}

/// Whether a finding may be filed to the tracker: always on a private tracker, only when not held on a public one.
#[must_use]
pub fn may_file(is_public: bool, held: bool) -> bool {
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
