//! Google Cast V2: mDNS discovery, message framing and SChannel TLS sessions.

#[cfg(windows)]
#[path = "mdns.rs"]
mod mdns;

#[cfg(not(windows))]
#[path = "mdns_linux.rs"]
mod mdns;
mod message;
mod session;

pub use mdns::{CastDevice, browse};
pub use message::{CastIdleReason, CastItem, CastMediaState, CastMediaStatus, CastVolume};
pub use session::{CastSession, CastUpdate};
