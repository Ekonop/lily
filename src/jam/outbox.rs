//! What the host wants to send: commands for the relay, and messages for
//! each guest, keeping only the latest of each kind while the radio or the
//! relay catches up.

use std::collections::VecDeque;

use super::{
    clock::JamBucket,
    crypto::Sequence,
    frame::Command,
    host::Host,
    message::{Member, Message, Permissions},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Roster,
    Queue,
    State,
    Refused,
}

struct Delivery {
    kind: Kind,
    slot: u8,
    bytes: Vec<u8>,
}

pub enum Step {
    Send(Vec<u8>),
    Wait,
}

pub struct Outbox {
    deliveries: Vec<Delivery>,
    commands: VecDeque<Command>,
    /// Leave one frame for ending the Jam and one for a delayed arrival.
    bucket: JamBucket,
}

impl Default for Outbox {
    fn default() -> Self {
        Self {
            deliveries: Vec::new(),
            commands: VecDeque::new(),
            bucket: JamBucket::new(118, 500),
        }
    }
}

impl Outbox {
    pub fn clear(&mut self) {
        self.commands.clear();
        self.deliveries.clear();
    }

    pub fn discard(&mut self, slot: u8) {
        self.deliveries.retain(|delivery| delivery.slot != slot);
    }

    pub fn enqueue(&mut self, command: Command) -> bool {
        if self.commands.len() >= 32 {
            return false;
        }
        self.commands.push_back(command);
        true
    }

    pub fn publish(&mut self, message: &Message, to: &[u8]) -> Result<(), ()> {
        if to.is_empty() {
            return Ok(());
        }
        let kind = match message {
            Message::Roster { .. } => Kind::Roster,
            Message::Queue { .. } => Kind::Queue,
            Message::State(_) => Kind::State,
            Message::Refused(_) => Kind::Refused,
            _ => return Ok(()),
        };
        self.deliveries.retain(|delivery| {
            !(to.contains(&delivery.slot)
                && (delivery.kind == kind || (kind == Kind::Queue && delivery.kind == Kind::State)))
        });
        if let Message::Roster {
            members,
            permissions,
            ..
        } = message
        {
            for member in members.iter().filter(|member| to.contains(&member.slot)) {
                let bytes = roster_for(members, *permissions, Some(member.slot))?;
                self.deliveries.push(Delivery {
                    kind,
                    slot: member.slot,
                    bytes,
                });
            }
            return Ok(());
        }
        let data = message.encode()?;
        for slot in to {
            self.deliveries.push(Delivery {
                kind,
                slot: *slot,
                bytes: data.clone(),
            });
        }
        Ok(())
    }

    pub fn next(
        &mut self,
        host: Option<&Host>,
        sequence: &mut Sequence,
        at: i64,
    ) -> Result<Option<Step>, ()> {
        if let Some(command) = self.commands.front() {
            if matches!(
                command,
                Command::Approve(_) | Command::Deny(_) | Command::Kick(_) | Command::Lock(_)
            ) && !self.bucket.take(at)
            {
                return Ok(Some(Step::Wait));
            }
            let command = self.commands.pop_front().ok_or(())?;
            return Ok(Some(Step::Send(command.data())));
        }
        while !self.deliveries.is_empty() {
            let Some(host) = host else {
                return Ok(None);
            };
            if !self.bucket.take(at) {
                return Ok(Some(Step::Wait));
            }
            let delivery = self.deliveries.remove(0);
            if let Some(sealed) = host.seal(&delivery.bytes, delivery.slot, sequence) {
                return Ok(Some(Step::Send(
                    Command::ToSlot {
                        slot: delivery.slot,
                        sealed,
                    }
                    .data(),
                )));
            }
        }
        Ok(None)
    }
}

fn roster_for(members: &[Member], permissions: Permissions, recipient: Option<u8>) -> Result<Vec<u8>, ()> {
    Message::Roster {
        members: members.to_vec(),
        permissions,
        recipient,
    }
    .encode()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jam::host::Decision;
    use crate::jam::invite::Invite;
    use crate::jam::{crypto::Cipher, message::State};
    use x25519_dalek::{PublicKey, StaticSecret};

    #[test]
    fn commands_go_first_and_only_the_latest_state_is_kept() {
        let mut outbox = Outbox::default();
        let mut host = Host::new();
        let guest_secret = StaticSecret::from([5u8; 32]);
        let guest_key = PublicKey::from(&guest_secret).to_bytes();
        let mut cipher = Cipher::new(&host.invite, &guest_secret, None).unwrap();
        let mut seq = Sequence::default();
        seq.reconnect().unwrap();
        let sealed = cipher
            .seal(&Message::Knock("Bo".into()).encode().unwrap(), &mut seq)
            .unwrap();
        assert!(matches!(host.knock(4, guest_key, &sealed), Decision::Ask(_)));
        assert!(host.approve(4));
        host.joined(4, guest_key);

        assert!(outbox.enqueue(Command::Lock(true)));
        let mut host_seq = Sequence::default();
        host_seq.reconnect().unwrap();
        let first = outbox.next(Some(&host), &mut host_seq, 10_000).unwrap();
        assert!(matches!(first, Some(Step::Send(bytes)) if bytes == vec![0x23, 1]));

        let state = |position_ms| {
            Message::State(State {
                queue_rev: 1,
                entry_id: 2,
                position_ms,
                at_relay_ms: 5,
                playing: true,
            })
        };
        outbox.publish(&state(1_000), &[4]).unwrap();
        outbox.publish(&state(2_000), &[4]).unwrap();
        outbox.publish(&state(3_000), &[4]).unwrap();
        let mut sealed_frames = Vec::new();
        while let Some(Step::Send(bytes)) = outbox.next(Some(&host), &mut host_seq, 10_000).unwrap() {
            sealed_frames.push(bytes);
        }
        assert_eq!(sealed_frames.len(), 1, "only the latest state is sent");
        assert_eq!(sealed_frames[0][0], 0x10);
        assert_eq!(sealed_frames[0][1], 4);
        let opened = cipher.open(&sealed_frames[0][2..]).unwrap();
        assert_eq!(Message::decode(&opened).unwrap(), state(3_000));

        // A roster goes to each member with their own recipient field.
        let members = vec![Member::new(1, "Host"), Member::new(4, "Bo")];
        outbox
            .publish(
                &Message::Roster {
                    members: members.clone(),
                    permissions: Permissions(Permissions::CONTROL),
                    recipient: None,
                },
                &[6],
            )
            .unwrap();
        let _ = Invite::new([0; 16], [0; 32]);
    }
}
