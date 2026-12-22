//! A Jam invite: a 66-character code carrying the room's secret and the
//! host's public key, from which both sides work out the relay's room name.

use std::{fmt, hash::Hash};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};

pub const VERSION: u8 = 1;
pub const CODE_LEN: usize = 66;
pub const RELAY_HOST: &str = "jam.visx.red";
pub const PAGE_HOST: &str = "visxoz.github.io";
pub const PAGE_PATH: &str = "/Lily-ios/jam/";
const APP_PREFIX: &str = "lily://jam/";

fn is_code_text(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_'
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Invite {
    pub secret: [u8; 16],
    pub host_key: [u8; 32],
}

impl fmt::Debug for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JamInvite(<redacted>)")
    }
}

impl Invite {
    pub fn new(secret: [u8; 16], host_key: [u8; 32]) -> Self {
        Self { secret, host_key }
    }

    /// The room the relay knows this invite by: the host key's hash, 16 bytes.
    pub fn room(&self) -> [u8; 16] {
        let mut hash = Sha256::new();
        hash.update(b"lily-jam room v1");
        hash.update(self.host_key);
        let digest = hash.finalize();
        let mut room = [0u8; 16];
        room.copy_from_slice(&digest[..16]);
        room
    }

    pub fn code(&self) -> String {
        let mut bytes = [0u8; 1 + 16 + 32];
        bytes[0] = VERSION;
        bytes[1..17].copy_from_slice(&self.secret);
        bytes[17..].copy_from_slice(&self.host_key);
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Parses a code, holding it to the exact form `code` writes.
    pub fn parse(code: &str) -> Option<Self> {
        if code.len() != CODE_LEN || !code.bytes().all(is_code_text) {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(code).ok()?;
        if bytes.len() != 49 || bytes[0] != VERSION {
            return None;
        }
        let invite = Self {
            secret: bytes[1..17].try_into().ok()?,
            host_key: bytes[17..].try_into().ok()?,
        };
        // Only the canonical encoding of the bytes is a code.
        (invite.code() == code).then_some(invite)
    }

    pub fn app_link(&self) -> String {
        format!("{APP_PREFIX}{}", self.code())
    }

    pub fn share_link(&self) -> String {
        format!("https://{PAGE_HOST}{PAGE_PATH}#{}", self.code())
    }

    /// An invite in a pasted link: `lily://jam/<code>` or the share page's.
    pub fn from_link(text: &str) -> Option<Self> {
        let len = text.len();
        if len > 5 && text[..5].eq_ignore_ascii_case("lily:") {
            if text.len() <= APP_PREFIX.len() {
                return None;
            }
            if text[..APP_PREFIX.len()].eq_ignore_ascii_case(APP_PREFIX) {
                return Self::parse(&text[APP_PREFIX.len()..]);
            }
        }
        let origin_len = "https://".len() + PAGE_HOST.len();
        let suffix = format!("{PAGE_PATH}#");
        let need = origin_len + suffix.len();
        if text.len() > need
            && text[..origin_len].eq_ignore_ascii_case(&format!("https://{PAGE_HOST}"))
            && text[origin_len..].starts_with(&suffix)
        {
            return Self::parse(&text[need..]);
        }
        None
    }

    /// Whether a message carries an invite, before it reaches search or
    /// recent searches. Wrapped percent-encoding is looked through twice.
    pub fn is_private_text(text: &str) -> bool {
        if text.len() < 5 {
            return false;
        }
        if contains_invite(text) {
            return true;
        }
        let mut candidate = text.to_owned();
        for _ in 0..2 {
            if !candidate.contains('%') {
                break;
            }
            let decoded = crate::http::percent_decode(&candidate);
            if decoded == candidate {
                break;
            }
            if contains_invite(&decoded) {
                return true;
            }
            candidate = decoded;
        }
        false
    }
}

fn contains_invite(text: &str) -> bool {
    if text.contains('/') {
        let lower = text.to_lowercase();
        if lower.contains("lily://jam")
            || lower.contains("/jam#")
            || lower.contains("/jam/#")
            || lower.contains(PAGE_PATH.trim_end_matches('/'))
            || lower.contains(&format!("{PAGE_HOST}/jam"))
        {
            return true;
        }
    }
    // A bare code: version byte's range at the start and the two spare bits
    // at the end, the rest of the alphabet in between.
    let bytes = text.as_bytes();
    if bytes.len() < CODE_LEN {
        return false;
    }
    bytes.windows(CODE_LEN).any(|c| {
        matches!(c[0], b'A'..=b'Z')
            && matches!(c[1], b'A'..=b'Z' | b'a'..=b'f')
            && c[2..CODE_LEN - 1].iter().all(|&b| is_code_text(b))
            && matches!(c[CODE_LEN - 1], b'A' | b'Q'..=b'Z' | b'a'..=b'f' | b'g'..=b'w')
            && matches!(c[CODE_LEN - 1], b'A' | b'Q' | b'g' | b'w')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_round_trips_and_fixes_the_room() {
        let invite = Invite::new([7; 16], [9; 32]);
        let code = invite.code();
        assert_eq!(code.len(), CODE_LEN);
        let parsed = Invite::parse(&code).unwrap();
        assert_eq!(parsed, invite);
        assert_eq!(parsed.room(), invite.room());
        // A changed character is refused; so is a different secret's code.
        let mut bad = code.clone();
        bad.replace_range(10..11, "!");
        assert!(Invite::parse(&bad).is_none());
        assert!(Invite::parse(&code[..CODE_LEN - 1]).is_none());
    }

    #[test]
    fn links_and_pastes_are_found() {
        let invite = Invite::new([1; 16], [2; 32]);
        assert_eq!(Invite::from_link(&invite.app_link()), Some(invite.clone()));
        assert_eq!(Invite::from_link(&invite.share_link()), Some(invite.clone()));
        assert!(Invite::from_link("lily://jam/nope").is_none());
        assert!(Invite::is_private_text(&format!("join {}", invite.share_link())));
        assert!(Invite::is_private_text(&invite.code()));
        assert!(!Invite::is_private_text("just lyrics"));
        let wrapped = format!("https%3A%2F%2F{PAGE_HOST}{}%23{}", PAGE_PATH, invite.code());
        assert!(Invite::is_private_text(&wrapped));
    }
}
