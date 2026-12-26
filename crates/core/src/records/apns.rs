use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

/// Which Apple push service a token belongs to: `sandbox` (Xcode debug builds) or `production` (`TestFlight`, App Store).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsEnv {
    Sandbox,
    Production,
}

impl ApnsEnv {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }
}

/// What a token receives: alerts, Live Activity push-to-start, or updates to one running Live Activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenKind {
    Alert,
    Start,
    Update,
}

impl TokenKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Alert => "alert",
            Self::Start => "start",
            Self::Update => "update",
        }
    }
}

/// One registered APNs token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApnsToken {
    pub token: String,
    pub env: ApnsEnv,
    pub kind: TokenKind,
    /// The app's own id for the device. Required for alerts; links a start token to its device's running activity.
    pub device_id: Option<String>,
    /// The Live Activity an update token belongs to.
    pub activity_id: Option<String>,
    /// Started by hand (Pin Watch): kept updated, never ended by drover.
    pub pinned: bool,
}

impl ApnsToken {
    pub(crate) fn normalized(mut self) -> Result<Self> {
        ensure!(
            (32..=512).contains(&self.token.len())
                && self.token.len().is_multiple_of(2)
                && self.token.bytes().all(|b| b.is_ascii_hexdigit()),
            "token must be an APNs token in hex"
        );
        self.token.make_ascii_lowercase();
        for (name, id) in [("device_id", &self.device_id), ("activity_id", &self.activity_id)] {
            if let Some(id) = id {
                ensure!(
                    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic()),
                    "{name} must be 1 to 128 printable ASCII characters without spaces"
                );
            }
        }
        match self.kind {
            TokenKind::Alert => ensure!(self.device_id.is_some(), "device_id is required"),
            TokenKind::Start => {}
            TokenKind::Update => ensure!(
                self.activity_id.is_some(),
                "activity_id is required for an update token"
            ),
        }
        if self.kind != TokenKind::Update {
            self.activity_id = None;
            self.pinned = false;
        }
        Ok(self)
    }
}

/// Which tokens to forget: every field that is set must match. A token, device or activity has to be named.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenFilter {
    pub kinds: Vec<TokenKind>,
    pub token: Option<String>,
    pub env: Option<ApnsEnv>,
    pub device_id: Option<String>,
    pub activity_id: Option<String>,
}

impl TokenFilter {
    pub(crate) fn normalized(mut self) -> Result<Self> {
        ensure!(
            self.token.is_some() || self.device_id.is_some() || self.activity_id.is_some(),
            "name a token, device_id or activity_id to remove"
        );
        if let Some(token) = &mut self.token {
            token.make_ascii_lowercase();
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenRow {
    pub token: ApnsToken,
    pub registered_at: i64,
    pub sent: Option<String>,
    pub sent_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Warning {
    Disk,
    RateLimit,
    DriveError,
    Recovery,
}

impl Warning {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Disk => "disk",
            Self::RateLimit => "rate-limit",
            Self::DriveError => "drive-error",
            Self::Recovery => "recovery",
        }
    }

    pub(crate) fn text(self) -> &'static str {
        match self {
            Self::Disk => "Disk space is running low.",
            Self::RateLimit => "Lanes are waiting on a rate limit or quota.",
            Self::DriveError => "A repo could not be driven.",
            Self::Recovery => "A repo entered recovery mode.",
        }
    }
}
