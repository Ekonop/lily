//! Jam's encryption: X25519 to agree, HKDF to split the two directions, and
//! ChaCha20-Poly1305 per frame with a counter that only moves forward.

use chacha20poly1305::{
    ChaCha20Poly1305, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

use super::invite::{Invite, VERSION};

/// One counter for every recipient, consumed before sealing even if the
/// socket then drops.
#[derive(Debug, Default, Clone)]
pub struct Sequence {
    connection: u32,
    counter: u64,
}

impl Sequence {
    pub fn connection(&self) -> u32 {
        self.connection
    }

    pub fn reconnect(&mut self) -> Result<(), ()> {
        if self.connection == u32::MAX {
            return Err(());
        }
        self.connection += 1;
        self.counter = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<[u8; 12], ()> {
        if self.connection == 0 || self.counter == u64::MAX {
            return Err(());
        }
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.connection.to_be_bytes());
        nonce[4..].copy_from_slice(&self.counter.to_be_bytes());
        self.counter += 1;
        Ok(nonce)
    }
}

pub struct Cipher {
    to_host: [u8; 32],
    to_guest: [u8; 32],
    context: Vec<u8>,
    hosting: bool,
    last_nonce: Vec<u8>,
}

impl std::fmt::Debug for Cipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JamCipher(<redacted>)")
    }
}

impl Cipher {
    /// `guest_key` is `Some` on the host (the guest's public key) and `None`
    /// on a guest (the invite's host key is the peer).
    pub fn new(invite: &Invite, own: &StaticSecret, guest_key: Option<&[u8; 32]>) -> Result<Self, ()> {
        let hosting = guest_key.is_some();
        let peer = PublicKey::from(guest_key.copied().unwrap_or(invite.host_key));
        let shared = own.diffie_hellman(&peer);
        if shared.as_bytes().iter().all(|&b| b == 0) {
            return Err(());
        }
        let room = invite.room();
        let own_public = PublicKey::from(own).to_bytes();
        let mut info = Vec::with_capacity(64);
        info.extend_from_slice(b"lily-jam pair v1");
        info.extend_from_slice(&room);
        info.extend_from_slice(guest_key.map(|k| &k[..]).unwrap_or(&own_public[..]));
        info.extend_from_slice(&invite.host_key);
        let pair_hk = Hkdf::<Sha256>::new(Some(&invite.secret), shared.as_bytes());
        let mut pair = [0u8; 32];
        pair_hk.expand(&info, &mut pair).map_err(|_| ())?;
        let split = Hkdf::<Sha256>::new(None, &pair);
        let mut to_host = [0u8; 32];
        let mut to_guest = [0u8; 32];
        split.expand(b"lily-jam g2h", &mut to_host).map_err(|_| ())?;
        split.expand(b"lily-jam h2g", &mut to_guest).map_err(|_| ())?;
        let mut context = b"lily-jam".to_vec();
        context.push(VERSION);
        context.extend_from_slice(&room);
        Ok(Self {
            to_host,
            to_guest,
            context,
            hosting,
            last_nonce: Vec::new(),
        })
    }

    fn aad(&self, from_host: bool) -> Vec<u8> {
        let mut aad = self.context.clone();
        aad.push(u8::from(from_host));
        aad
    }

    pub fn seal(&self, data: &[u8], sequence: &mut Sequence) -> Result<Vec<u8>, ()> {
        let nonce = sequence.next()?;
        // A host's frames are authenticated as host frames, a guest's as guest frames.
        let aad = self.aad(self.hosting);
        let key = if self.hosting { &self.to_guest } else { &self.to_host };
        let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| ())?;
        let sealed = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: data, aad: &aad })
            .map_err(|_| ())?;
        let mut out = Vec::with_capacity(12 + sealed.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    /// A returning host opens a new socket, so even delayed frames from the
    /// old one are stale.
    pub fn host_went_away(&mut self) {
        if !self.hosting && self.last_nonce.len() == 12 {
            self.last_nonce.truncate(4);
            self.last_nonce.extend_from_slice(&[0xFF; 8]);
        }
    }

    pub fn open(&mut self, bytes: &[u8]) -> Result<Vec<u8>, ()> {
        if bytes.len() < 12 + 16 {
            return Err(());
        }
        let nonce = &bytes[..12];
        if nonce[..4].iter().all(|&b| b == 0) {
            return Err(());
        }
        // A frame at or before the last nonce seen is a replay.
        if !self.last_nonce.is_empty() && !(self.last_nonce.as_slice() < nonce) {
            return Err(());
        }
        let aad = self.aad(!self.hosting);
        let key = if self.hosting { &self.to_host } else { &self.to_guest };
        let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| ())?;
        let plain = cipher
            .decrypt(Nonce::from_slice(nonce), Payload { msg: &bytes[12..], aad: &aad })
            .map_err(|_| ())?;
        self.last_nonce = nonce.to_vec();
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_guest_agree_and_replays_are_refused() {
        let host_secret = StaticSecret::from([11; 32]);
        let host_public = PublicKey::from(&host_secret).to_bytes();
        let invite = Invite::new([3; 16], host_public);
        let guest_secret = StaticSecret::from([22; 32]);
        let guest_public = PublicKey::from(&guest_secret).to_bytes();

        let mut host = Cipher::new(&invite, &host_secret, Some(&guest_public)).unwrap();
        let mut guest = Cipher::new(&invite, &guest_secret, None).unwrap();

        let mut host_seq = Sequence::default();
        let mut guest_seq = Sequence::default();
        host_seq.reconnect().unwrap();
        guest_seq.reconnect().unwrap();

        let sealed = guest.seal(b"hello", &mut guest_seq).unwrap();
        assert_eq!(host.open(&sealed).unwrap(), b"hello");
        // The same frame twice is refused.
        assert!(host.open(&sealed).is_err());

        let reply = host.seal(b"hi back", &mut host_seq).unwrap();
        assert_eq!(guest.open(&reply).unwrap(), b"hi back");

        // After a host reconnects, frames from the old socket stay stale.
        guest.host_went_away();
        assert!(guest.open(&reply).is_err());

        // A different secret can't open the frame.
        let other = Invite::new([4; 16], host_public);
        let mut stranger = Cipher::new(&other, &guest_secret, None).unwrap();
        assert!(stranger.open(&sealed).is_err());
    }
}
