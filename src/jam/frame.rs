//! The relay's frames (what the server sends) and commands (what a client
//! sends), byte for byte as the relay speaks them.

use super::crypto::Sequence;

pub const LIMIT: usize = 8_192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    Ended = 1,
    HostGone,
    Expired,
    Removed,
    Denied,
    Full,
    Locked,
    Flooding,
    UpgradeNeeded,
    Unavailable,
    NoSuchRoom,
}

impl Close {
    pub fn from_wire(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Ended,
            2 => Self::HostGone,
            3 => Self::Expired,
            4 => Self::Removed,
            5 => Self::Denied,
            6 => Self::Full,
            7 => Self::Locked,
            8 => Self::Flooding,
            9 => Self::UpgradeNeeded,
            10 => Self::Unavailable,
            11 => Self::NoSuchRoom,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    Welcome {
        slot: u8,
        relay: i64,
        token: [u8; 16],
        flags: u8,
    },
    Wait,
    Knocked {
        slot: u8,
        guest_key: [u8; 32],
        sealed: Vec<u8>,
    },
    Joined {
        slot: u8,
        guest_key: [u8; 32],
    },
    Away(u8),
    Left(u8),
    HostAway,
    HostBack,
    Locked,
    Closed(Close),
    From { slot: u8, sealed: Vec<u8> },
    FromHost(Vec<u8>),
    Time { relay: i64, sent: i64 },
}

/// The relay's clock value: eight bytes, big-endian, never negative.
fn time_value(data: &[u8]) -> Option<i64> {
    let raw: [u8; 8] = data.get(..8)?.try_into().ok()?;
    i64::try_from(u64::from_be_bytes(raw)).ok()
}

impl Frame {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let (&kind, body) = data.split_first()?;
        if data.len() > LIMIT {
            return None;
        }
        let slot = *body.first().unwrap_or(&0);
        Some(match kind {
            0x81 if body.len() == 26 => {
                let flags = *body.last()?;
                if flags > 7 {
                    return None;
                }
                let token: [u8; 16] = body[9..25].try_into().ok()?;
                if slot == 0 {
                    if flags & 1 == 0 || token.iter().any(|&b| b != 0) {
                        return None;
                    }
                } else if flags & 4 != 0 {
                    return None;
                }
                Self::Welcome {
                    slot,
                    relay: time_value(&body[1..])?,
                    token: body[9..25].try_into().ok()?,
                    flags,
                }
            }
            0x82 if body.is_empty() => Self::Wait,
            0x83 if slot > 0 && (62..=256).contains(&body.len()) => Self::Knocked {
                slot,
                guest_key: body[1..33].try_into().ok()?,
                sealed: body[33..].to_vec(),
            },
            0x84 if slot > 0 && body.len() == 33 => Self::Joined {
                slot,
                guest_key: body[1..].try_into().ok()?,
            },
            0x85 if slot > 0 && body.len() == 1 => Self::Away(slot),
            0x86 if slot > 0 && body.len() == 1 => Self::Left(slot),
            0x87 if body.is_empty() => Self::HostAway,
            0x88 if body.is_empty() => Self::HostBack,
            0x89 if body.len() == 1 => Self::Closed(Close::from_wire(slot)?),
            0x8A if body.is_empty() => Self::Locked,
            0x90 if slot > 0 && (30..=512).contains(&body.len()) => Self::From {
                slot,
                sealed: body[1..].to_vec(),
            },
            0x91 if (29..=LIMIT - 2).contains(&body.len()) => Self::FromHost(body.to_vec()),
            0x92 if body.len() == 16 => Self::Time {
                relay: time_value(body)?,
                sent: time_value(&body[8..])?,
            },
            _ => return None,
        })
    }
}

/// What a client writes to the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Open { key: [u8; 32], token: [u8; 32], },
    Knock { key: [u8; 32], sealed: Vec<u8> },
    Resume { token: [u8; 32], },
    ToSlot { slot: u8, sealed: Vec<u8> },
    ToHost(Vec<u8>),
    Approve(u8),
    Deny(u8),
    Kick(u8),
    Lock(bool),
    End,
    Time(i64),
    Leave,
}

impl Command {
    pub fn data(&self) -> Vec<u8> {
        match self {
            Self::Open { key, token } => {
                let mut out = Vec::with_capacity(49);
                out.push(0x01);
                out.extend_from_slice(key);
                out.extend_from_slice(token);
                out
            }
            Self::Knock { key, sealed } => {
                let mut out = Vec::with_capacity(33 + sealed.len());
                out.push(0x02);
                out.extend_from_slice(key);
                out.extend_from_slice(sealed);
                out
            }
            Self::Resume { token } => {
                let mut out = Vec::with_capacity(33);
                out.push(0x03);
                out.extend_from_slice(token);
                out
            }
            Self::ToSlot { slot, sealed } => {
                let mut out = Vec::with_capacity(2 + sealed.len());
                out.extend_from_slice(&[0x10, *slot]);
                out.extend_from_slice(sealed);
                out
            }
            Self::ToHost(sealed) => {
                let mut out = Vec::with_capacity(1 + sealed.len());
                out.push(0x11);
                out.extend_from_slice(sealed);
                out
            }
            Self::Approve(slot) => vec![0x20, *slot],
            Self::Deny(slot) => vec![0x21, *slot],
            Self::Kick(slot) => vec![0x22, *slot],
            Self::Lock(on) => vec![0x23, u8::from(*on)],
            Self::End => vec![0x24],
            Self::Time(sent) => {
                let mut out = Vec::with_capacity(9);
                out.push(0x30);
                out.extend_from_slice(&sent.to_be_bytes());
                out
            }
            Self::Leave => vec![0x31],
        }
    }
}

/// A guest's sealed frame to its slot, or to the host.
pub fn to_slot(slot: u8, sealed: Vec<u8>) -> Command {
    Command::ToSlot { slot, sealed }
}

/// For a host sealing every recipient in turn with one sequence.
pub fn seal_to(cipher: &mut super::crypto::Cipher, data: &[u8], sequence: &mut Sequence) -> Option<Vec<u8>> {
    cipher.seal(data, sequence).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_relays_frames() {
        let mut welcome = vec![0x81, 3];
        welcome.extend_from_slice(&50_000i64.to_be_bytes());
        welcome.extend_from_slice(&[7u8; 16]);
        welcome.push(2);
        assert_eq!(
            Frame::parse(&welcome),
            Some(Frame::Welcome { slot: 3, relay: 50_000, token: [7; 16], flags: 2 })
        );
        // A guest's welcome carries no token and must ask for one.
        let mut guest = vec![0x81, 0];
        guest.extend_from_slice(&1i64.to_be_bytes());
        guest.extend_from_slice(&[0u8; 16]);
        guest.push(1);
        assert!(matches!(Frame::parse(&guest), Some(Frame::Welcome { slot: 0, flags: 1, .. })));
        guest.pop();
        guest.push(0);
        assert!(Frame::parse(&guest).is_none());

        assert_eq!(Frame::parse(&[0x82]), Some(Frame::Wait));
        assert_eq!(Frame::parse(&[0x89, 3]), Some(Frame::Closed(Close::Expired)));
        assert_eq!(Frame::parse(&[0x89, 99]), None);
        assert_eq!(Frame::parse(&[0x87]), Some(Frame::HostAway));

        let mut time = vec![0x92];
        time.extend_from_slice(&123i64.to_be_bytes());
        time.extend_from_slice(&456i64.to_be_bytes());
        assert_eq!(Frame::parse(&time), Some(Frame::Time { relay: 123, sent: 456 }));

        let mut knocked = vec![0x83, 5];
        knocked.extend_from_slice(&[9u8; 32]);
        knocked.extend_from_slice(&[1u8; 30]);
        assert_eq!(
            Frame::parse(&knocked),
            Some(Frame::Knocked { slot: 5, guest_key: [9; 32], sealed: vec![1; 30] })
        );
        assert!(Frame::parse(&[0x83, 5]).is_none());
        assert!(Frame::parse(&[]).is_none());
        assert!(Frame::parse(&vec![0x91; LIMIT + 1]).is_none());
    }

    #[test]
    fn writes_commands_as_the_relay_reads_them() {
        assert_eq!(Command::Approve(4).data(), vec![0x20, 4]);
        assert_eq!(Command::Lock(true).data(), vec![0x23, 1]);
        assert_eq!(Command::End.data(), vec![0x24]);
        assert_eq!(Command::Leave.data(), vec![0x31]);
        assert_eq!(
            Command::Time(0x0102_0304_0506_0708).data(),
            vec![0x30, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(
            Command::ToSlot { slot: 2, sealed: vec![5, 6] }.data(),
            vec![0x10, 2, 5, 6]
        );
        assert_eq!(Command::ToHost(vec![9]).data(), vec![0x11, 9]);
    }
}
