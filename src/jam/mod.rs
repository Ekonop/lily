//! Jam: listening together. Ported from Lily's iOS client (`YTMCore/Jam`).
//!
//! A host opens a room on the relay (`wss://jam.visx.red/v1/room/<room>`),
//! shares an invite code carrying a room secret and the host's public key,
//! and guests knock. Each guest's frames are sealed with a key agreed over
//! X25519 and HKDF, and every frame carries a counter so nothing repeats.
//!
//! The wire protocol, invite code, crypto and the host's state machine live
//! here; the session loop and the UI are built on them.

pub mod clock;
pub mod crypto;
pub mod frame;
pub mod host;
pub mod invite;
pub mod message;
pub mod outbox;
pub mod session;
pub mod transport;

/// Fills `buf` from the OS's random source, for codes and nonces.
pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    let _ = getrandom::getrandom(&mut bytes);
    bytes
}
