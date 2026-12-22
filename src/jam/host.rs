//! The host's side of a Jam: who knocked, who was let in, who's online, and
//! sealing each guest's frames with the guest's own key.

use std::collections::{HashMap, HashSet};

use x25519_dalek::{PublicKey, StaticSecret};

use super::{
    clock::{JamBucket, JamMinute},
    crypto::{Cipher, Sequence},
    invite::Invite,
    message::{Member, Message},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    Deny,
    Approve,
    Ask(Member),
}

struct Peer {
    member: Member,
    cipher: Cipher,
    failures: JamMinute,
    bucket: JamBucket,
    approved: bool,
    online: bool,
}

pub struct Host {
    key: StaticSecret,
    pub token: [u8; 32],
    pub invite: Invite,
    seen: HashSet<[u8; 32]>,
    slots: HashMap<u8, [u8; 32]>,
    peers: HashMap<[u8; 32], Peer>,
    pub missing: HashSet<u8>,
    knocks: usize,
    attempts: usize,
    pub locked: bool,
}

impl Host {
    pub fn new() -> Self {
        let key = StaticSecret::from(crate::jam::random::<32>());
        let host_key = PublicKey::from(&key).to_bytes();
        let invite = Invite::new(super::random(), host_key);
        Self {
            key,
            token: crate::jam::random::<32>(),
            invite,
            seen: HashSet::new(),
            slots: HashMap::new(),
            peers: HashMap::new(),
            missing: HashSet::new(),
            knocks: 0,
            attempts: 0,
            locked: false,
        }
    }

    pub fn recipients(&self) -> Vec<u8> {
        self.peers
            .values()
            .filter(|peer| peer.online && peer.approved)
            .map(|peer| peer.member.slot)
            .collect()
    }

    pub fn pending(&self) -> Vec<u8> {
        self.peers
            .values()
            .filter(|peer| !peer.approved)
            .map(|peer| peer.member.slot)
            .collect()
    }

    /// Every peer's slot must be replayed after a reconnect.
    pub fn begin_replay(&mut self) {
        self.missing = self.peers.values().map(|peer| peer.member.slot).collect();
    }

    pub fn knock(&mut self, slot: u8, guest_key: [u8; 32], sealed: &[u8]) -> Decision {
        if self.slots.get(&slot) == Some(&guest_key)
            && let Some(peer) = self.peers.get(&guest_key)
            && !peer.online
        {
            self.missing.remove(&slot);
            // Still knocking means the relay never heard our approval.
            return if peer.approved {
                Decision::Approve
            } else {
                Decision::Ignore
            };
        }
        if self.attempts >= 255 {
            self.locked = true;
            return Decision::Ignore;
        }
        self.attempts += 1;
        let fresh = self.seen.insert(guest_key);
        if !fresh || self.slots.contains_key(&slot) {
            return Decision::Deny;
        }
        if self.locked || self.knocks >= 30 || self.pending().len() >= 4 {
            return Decision::Ignore;
        }
        self.slots.insert(slot, guest_key);
        self.knocks += 1;
        if self.knocks == 30 {
            self.locked = true;
        }
        let Ok(mut cipher) = Cipher::new(&self.invite, &self.key, Some(&guest_key)) else {
            return Decision::Deny;
        };
        let Some(bytes) = cipher.open(sealed).ok() else {
            return Decision::Deny;
        };
        let Ok(Message::Knock(name)) = Message::decode(&bytes) else {
            return Decision::Deny;
        };
        let member = Member::new(slot, &name);
        self.peers.insert(
            guest_key,
            Peer {
                member: member.clone(),
                cipher,
                failures: JamMinute::new(2),
                bucket: JamBucket::new(10, 2_000),
                approved: false,
                online: false,
            },
        );
        Decision::Ask(member)
    }

    pub fn set_locked(&mut self, on: bool) {
        if self.locked && !on {
            self.knocks = 0;
        }
        self.locked = on;
    }

    pub fn approve(&mut self, slot: u8) -> bool {
        let Some(key) = self.slots.get(&slot).copied() else {
            return false;
        };
        let approved = self.peers.values().filter(|peer| peer.approved).count();
        let Some(peer) = self.peers.get_mut(&key) else {
            return false;
        };
        if peer.approved || approved >= 7 {
            return false;
        }
        peer.approved = true;
        true
    }

    pub fn joined(&mut self, slot: u8, guest_key: [u8; 32]) -> Option<Member> {
        if self.slots.get(&slot) != Some(&guest_key) {
            return None;
        }
        let peer = self.peers.get_mut(&guest_key)?;
        if !peer.approved || peer.online {
            return None;
        }
        self.missing.remove(&slot);
        peer.online = true;
        Some(peer.member.clone())
    }

    pub fn away(&mut self, slot: u8) -> bool {
        let Some(key) = self.slots.get(&slot).copied() else {
            return false;
        };
        let Some(peer) = self.peers.get_mut(&key) else {
            return false;
        };
        if !peer.approved {
            return false;
        }
        self.missing.remove(&slot);
        peer.online = false;
        true
    }

    pub fn remove(&mut self, slot: u8) -> bool {
        let Some(key) = self.slots.remove(&slot) else {
            return false;
        };
        self.missing.remove(&slot);
        self.peers.remove(&key).is_some()
    }

    pub fn is_away(&self, slot: u8) -> bool {
        self.slots
            .get(&slot)
            .and_then(|key| self.peers.get(key))
            .is_some_and(|peer| peer.approved && !peer.online)
    }

    pub fn seal(&self, data: &[u8], to: u8, sequence: &mut Sequence) -> Option<Vec<u8>> {
        let key = self.slots.get(&to)?;
        let peer = self.peers.get(key)?;
        if !peer.online || !peer.approved {
            return None;
        }
        peer.cipher.seal(data, sequence).ok()
    }

    pub fn request(&mut self, sealed: &[u8], from: u8, now: i64) -> Result<Option<Message>, ()> {
        let Some(key) = self.slots.get(&from).copied() else {
            return Ok(None);
        };
        let Some(peer) = self.peers.get_mut(&key) else {
            return Ok(None);
        };
        if !peer.online || !peer.approved || !peer.bucket.take(now) {
            return Ok(None);
        }
        let opened = peer.cipher.open(sealed);
        if let Ok(bytes) = opened
            && let Ok(message @ Message::Request { .. }) = Message::decode(&bytes)
        {
            return Ok(Some(message));
        }
        if peer.failures.accept(now) {
            Ok(None)
        } else {
            Err(())
        }
    }
}

impl Default for Host {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jam::message::Action;
    use x25519_dalek::PublicKey;

    #[test]
    fn a_guest_knocks_is_approved_and_seals_requests() {
        let mut host = Host::new();
        let guest_secret = StaticSecret::from(crate::jam::random::<32>());
        let guest_key = PublicKey::from(&guest_secret).to_bytes();
        let mut cipher = Cipher::new(&host.invite, &guest_secret, None).unwrap();
        let mut seq = Sequence::default();
        seq.reconnect().unwrap();

        let knock = Message::Knock("Ana".into()).encode().unwrap();
        let sealed = cipher.seal(&knock, &mut seq).unwrap();
        assert_eq!(
            host.knock(2, guest_key, &sealed),
            Decision::Ask(Member::new(2, "Ana"))
        );
        // The same key at another slot is refused.
        assert_eq!(host.knock(3, guest_key, &sealed), Decision::Deny);

        assert!(host.approve(2));
        assert_eq!(host.joined(2, guest_key), Some(Member::new(2, "Ana")));
        assert_eq!(host.recipients(), vec![2]);

        // A request from the guest reaches the host.
        let expected = Message::Request {
            entry_id: 5,
            action: Action::Next,
        };
        let request = expected.encode().unwrap();
        let sealed = cipher.seal(&request, &mut seq).unwrap();
        assert_eq!(
            host.request(&sealed, 2, 1_000).unwrap(),
            Some(expected)
        );

        // The host's answer to the guest decrypts on the guest's side.
        let mut host_seq = Sequence::default();
        host_seq.reconnect().unwrap();
        let answer = host
            .seal(&Message::Refused(crate::jam::message::Refusal::Stale).encode().unwrap(), 2, &mut host_seq)
            .unwrap();
        let opened = cipher.open(&answer).unwrap();
        assert_eq!(
            Message::decode(&opened).unwrap(),
            Message::Refused(crate::jam::message::Refusal::Stale)
        );

        // Away, then gone.
        assert!(host.away(2));
        assert!(host.recipients().is_empty());
        assert!(host.is_away(2));
        assert!(host.remove(2));
        assert!(!host.remove(2));
    }
}
