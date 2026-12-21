//! PO tokens: an attestation YouTube asks for before it serves some streams.
//!
//! Windows mints them by running YouTube's own BotGuard script in a hidden
//! WebView2. This desktop has no WebView2, and its page engine is the one
//! Lily's sign-in needs first, so minting reports that it cannot: the player
//! then asks for the streams that need no token, which every song has.
//!
//! Everything here keeps the same shape as the Windows module, so nothing
//! outside it has to know which desktop it is on.

use std::{fmt, sync::Arc};

use crate::streams::FetchError;

/// A minted video-bound PO token together with the user agent that minted it.
#[derive(Debug, Clone)]
pub(crate) struct MintedToken {
    pub value: String,
    pub user_agent: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // the shared error type; this desktop reports Page.
pub(crate) enum BotGuardError {
    Page,
    Vm,
    Refused,
    TimedOut,
    Network { message: String, offline: bool },
}

impl fmt::Display for BotGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Page => f.write_str("BotGuard page could not be read"),
            Self::Vm => f.write_str("BotGuard VM gave no token"),
            Self::Refused => f.write_str("BotGuard attestation refused"),
            Self::TimedOut => f.write_str("BotGuard timed out"),
            Self::Network { message, .. } => f.write_str(message),
        }
    }
}

impl From<FetchError> for BotGuardError {
    fn from(error: FetchError) -> Self {
        Self::Network {
            message: error.message,
            offline: error.offline,
        }
    }
}

impl BotGuardError {
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Network { offline: true, .. })
    }
}

/// No attestation is possible without a page engine, and the streams that
/// need one are the ones Lily does without.
fn unavailable() -> BotGuardError {
    BotGuardError::Page
}

pub(crate) async fn token(_video_id: &str) -> Result<MintedToken, BotGuardError> {
    Err(unavailable())
}

pub(crate) async fn warm_token(_video_id: &str) -> Result<MintedToken, BotGuardError> {
    Err(unavailable())
}

pub(crate) async fn ready_for(_video_id: &str) -> bool {
    false
}

/// Nothing was ever minted, so nothing is cached.
pub(crate) fn cached_token(_video_id: &str) -> Option<String> {
    None
}

pub(crate) fn evict() {}

pub(crate) async fn available(_video_id: Option<&str>) -> Result<(), BotGuardError> {
    Err(unavailable())
}

pub(crate) fn discard() {}

pub(crate) fn prepare() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_plainly_that_it_cannot_mint() {
        assert_eq!(cached_token("dQw4w9WgXcQ"), None);
        assert!(matches!(
            token_blocking("dQw4w9WgXcQ"),
            Some(Err(BotGuardError::Page))
        ));
        assert!(!BotGuardError::Page.is_offline());
    }

    fn token_blocking(video_id: &str) -> Option<Result<MintedToken, BotGuardError>> {
        pollster(token(video_id))
    }

    /// Runs a future to completion on this thread, so a test needs no runtime.
    fn pollster<F: std::future::Future>(future: F) -> Option<F::Output> {
        let mut future = std::pin::pin!(future);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        match future.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }
    }
}
