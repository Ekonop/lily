//! Messages the host and its guests send each other inside the sealed frames,
//! in the same protobuf shape the iOS client uses.

use crate::proto::{Value, parse_fields, push_bytes_field, push_varint_field};

pub const QUEUE_LIMIT: usize = 21;
const MAX_ENCODED: usize = 8_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub slot: u8,
    pub name: String,
}

impl Member {
    pub fn new(slot: u8, name: &str) -> Self {
        let cleaned = plain(name, 64);
        Self {
            slot,
            name: if cleaned.is_empty() {
                "Guest".to_owned()
            } else {
                cleaned
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub entry_id: u32,
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub duration_s: u32,
    pub is_video: bool,
    pub added_by_slot: u8,
}

impl Entry {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        entry_id: u32,
        video_id: &str,
        title: &str,
        artist: &str,
        duration_s: u32,
        is_video: bool,
        added_by_slot: u8,
    ) -> Self {
        Self {
            entry_id,
            video_id: video_id.to_owned(),
            title: plain(title, 120),
            artist: plain(artist, 80),
            duration_s,
            is_video,
            added_by_slot,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Permissions(pub u8);

impl Permissions {
    pub const ADD: u8 = 1;
    pub const CONTROL: u8 = 2;

    pub fn add(self) -> bool {
        self.0 & Self::ADD != 0
    }

    pub fn control(self) -> bool {
        self.0 & Self::CONTROL != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub queue_rev: u32,
    pub entry_id: u32,
    pub position_ms: u32,
    pub at_relay_ms: i64,
    pub playing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Play,
    Pause,
    Seek(u32),
    Next,
    Previous,
    Jump(u32),
    Add { video_id: String, next: bool },
    Resync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Permission = 1,
    Limit,
    Unavailable,
    Duplicate,
    Stale,
}

impl Refusal {
    fn from_wire(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Permission,
            2 => Self::Limit,
            3 => Self::Unavailable,
            4 => Self::Duplicate,
            5 => Self::Stale,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Roster {
        members: Vec<Member>,
        permissions: Permissions,
        recipient: Option<u8>,
    },
    Queue {
        rev: u32,
        entries: Vec<Entry>,
    },
    State(State),
    Refused(Refusal),
    Knock(String),
    Request {
        entry_id: u32,
        action: Action,
    },
}

/// Whether a code point is one of the invisible kinds a name shouldn't carry:
/// controls, format characters, separators, and the blank braille cell.
fn hides(ch: char) -> bool {
    let c = ch as u32;
    ch.is_control()
        || matches!(c, 0x2028 | 0x2029 | 0x2800)
        || matches!(c,
            0x00AD | 0x034F | 0x061C | 0x115F..=0x1160 | 0x17B4..=0x17B5 | 0x180B..=0x180F
            | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
            | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFF8 | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF)
}

/// Joiners that make an emoji or Indic cluster whole, kept only after a
/// character they belong to.
fn joins(ch: char, last: Option<char>) -> bool {
    let Some(last) = last else {
        return false;
    };
    let emoji = |c: u32| matches!(c, 0x2300..=0x23FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0x1F000..=0x1FAFF);
    let virama = |c: u32| {
        matches!(c,
            0x094D | 0x09CD | 0x0A4D | 0x0ACD | 0x0B4D | 0x0BCD | 0x0C4D | 0x0CCD | 0x0D3B
            | 0x0D3C | 0x0D4D | 0x0DCA | 0x0E3A | 0x0F84 | 0x1039 | 0x103A | 0x1714 | 0x1734
            | 0x17D2 | 0x1A60 | 0x1B44 | 0x1BAA | 0x1BF2 | 0x1BF3 | 0xA806 | 0xA8C4 | 0xA953
            | 0xA9C0 | 0xAAF6 | 0xABED | 0x10A3F)
    };
    match ch as u32 {
        0xFE0F => emoji(last as u32),
        0x200C => virama(last as u32),
        0x200D => last == '\u{FE0F}' || emoji(last as u32) || virama(last as u32),
        _ => false,
    }
}

/// Text held to `limit` bytes of the characters that show.
pub fn plain(text: &str, limit: usize) -> String {
    let mut clean = String::new();
    for ch in text.chars() {
        if hides(ch) && !joins(ch, clean.chars().last()) {
            continue;
        }
        if clean.len() + ch.len_utf8() > limit {
            break;
        }
        clean.push(ch);
    }
    clean.trim().to_owned()
}

fn varint(buf: &mut Vec<u8>, field: u64, value: u64) {
    push_varint_field(buf, field, value);
}

fn bytes(buf: &mut Vec<u8>, field: u64, data: &[u8]) {
    push_bytes_field(buf, field, data);
}

impl Message {
    pub fn from_host(&self) -> bool {
        matches!(
            self,
            Self::Roster { .. } | Self::Queue { .. } | Self::State(_) | Self::Refused(_)
        )
    }

    fn roster_body(members: &[Member], permissions: Permissions) -> Result<Vec<u8>, ()> {
        if members.len() > 8 || permissions.0 > 3 {
            return Err(());
        }
        let mut body = Vec::new();
        for member in members {
            let mut item = Vec::new();
            varint(&mut item, 1, u64::from(member.slot));
            bytes(&mut item, 2, member.name.as_bytes());
            bytes(&mut body, 1, &item);
        }
        varint(&mut body, 2, u64::from(permissions.0));
        Ok(body)
    }

    pub fn encode(&self) -> Result<Vec<u8>, ()> {
        let mut out = Vec::new();
        match self {
            Self::Roster {
                members,
                permissions,
                recipient,
            } => {
                let mut body = Self::roster_body(members, *permissions)?;
                if let Some(recipient) = recipient {
                    if *recipient == 0 || !members.iter().any(|m| m.slot == *recipient) {
                        return Err(());
                    }
                    varint(&mut body, 3, u64::from(*recipient));
                }
                bytes(&mut out, 1, &body);
            }
            Self::Queue { rev, entries } => {
                if entries.len() > QUEUE_LIMIT {
                    return Err(());
                }
                let mut body = Vec::new();
                varint(&mut body, 1, u64::from(*rev));
                for entry in entries {
                    if entry.duration_s > 86_400
                        || (!entry.video_id.is_empty() && !crate::api::is_video_id(&entry.video_id))
                    {
                        return Err(());
                    }
                    let mut item = Vec::new();
                    varint(&mut item, 1, u64::from(entry.entry_id));
                    bytes(&mut item, 2, entry.video_id.as_bytes());
                    bytes(&mut item, 3, entry.title.as_bytes());
                    bytes(&mut item, 4, entry.artist.as_bytes());
                    varint(&mut item, 5, u64::from(entry.duration_s));
                    varint(&mut item, 6, u64::from(entry.is_video));
                    varint(&mut item, 7, u64::from(entry.added_by_slot));
                    bytes(&mut body, 2, &item);
                }
                bytes(&mut out, 2, &body);
            }
            Self::State(state) => {
                if state.at_relay_ms < 0 || state.position_ms > 86_400_000 {
                    return Err(());
                }
                let mut body = Vec::new();
                varint(&mut body, 1, u64::from(state.queue_rev));
                varint(&mut body, 2, u64::from(state.entry_id));
                varint(&mut body, 3, u64::from(state.position_ms));
                varint(&mut body, 4, state.at_relay_ms as u64);
                varint(&mut body, 5, u64::from(state.playing));
                bytes(&mut out, 3, &body);
            }
            Self::Refused(reason) => {
                let mut body = Vec::new();
                varint(&mut body, 1, *reason as u64);
                bytes(&mut out, 4, &body);
            }
            Self::Knock(name) => {
                let member = Member::new(0, name);
                let mut body = Vec::new();
                bytes(&mut body, 1, member.name.as_bytes());
                bytes(&mut out, 10, &body);
            }
            Self::Request { entry_id, action } => {
                let mut body = Vec::new();
                varint(&mut body, 1, u64::from(*entry_id));
                match action {
                    Action::Play => varint(&mut body, 2, 1),
                    Action::Pause => varint(&mut body, 3, 1),
                    Action::Seek(ms) => {
                        if *ms > 86_400_000 {
                            return Err(());
                        }
                        varint(&mut body, 4, u64::from(*ms));
                    }
                    Action::Next => varint(&mut body, 5, 1),
                    Action::Previous => varint(&mut body, 6, 1),
                    Action::Jump(id) => varint(&mut body, 7, u64::from(*id)),
                    Action::Add { video_id, next } => {
                        if !crate::api::is_video_id(video_id) {
                            return Err(());
                        }
                        let mut add = Vec::new();
                        bytes(&mut add, 1, video_id.as_bytes());
                        varint(&mut add, 2, u64::from(*next));
                        bytes(&mut body, 8, &add);
                    }
                    Action::Resync => varint(&mut body, 9, 1),
                }
                bytes(&mut out, 11, &body);
            }
        }
        if out.len() > MAX_ENCODED {
            return Err(());
        }
        Ok(out)
    }

    pub fn decode(data: &[u8]) -> Result<Self, ()> {
        if data.len() > MAX_ENCODED {
            return Err(());
        }
        let envelope = Fields::new(data, 11, None, Some(5..=9))?;
        let tag = envelope.choice(&[1, 2, 3, 4, 10, 11])?;
        let body = envelope.bytes(tag)?;
        match tag {
            1 => {
                let fields = Fields::new(body, 3, Some(1), None)?;
                let mut members = Vec::new();
                for item in fields.list(1, 8)? {
                    let member = Fields::new(item, 2, None, None)?;
                    let slot = member.integer(1, 255)? as u8;
                    let name = member.string(2)?;
                    members.push(Member::new(slot, &name));
                }
                let permissions = Permissions(fields.integer(2, 3)? as u8);
                let mut slots: Vec<u8> = members.iter().map(|m| m.slot).collect();
                slots.sort_unstable();
                slots.dedup();
                if slots.len() != members.len() {
                    return Err(());
                }
                let recipient = if fields.has(3) {
                    let recipient = fields.integer(3, 255)? as u8;
                    if recipient == 0 || !members.iter().any(|m| m.slot == recipient) {
                        return Err(());
                    }
                    Some(recipient)
                } else {
                    None
                };
                Ok(Self::Roster {
                    members,
                    permissions,
                    recipient,
                })
            }
            2 => {
                let fields = Fields::new(body, 2, Some(2), None)?;
                let mut entries = Vec::new();
                for item in fields.list(2, QUEUE_LIMIT)? {
                    let entry = Fields::new(item, 7, None, None)?;
                    let video_id = entry.string(2)?;
                    if !video_id.is_empty() && !crate::api::is_video_id(&video_id) {
                        return Err(());
                    }
                    entries.push(Entry {
                        entry_id: entry.integer(1, u64::from(u32::MAX))? as u32,
                        video_id,
                        title: plain(&entry.string(3)?, 120),
                        artist: plain(&entry.string(4)?, 80),
                        duration_s: entry.integer(5, 86_400)? as u32,
                        is_video: entry.boolean(6)?,
                        added_by_slot: entry.integer(7, 255)? as u8,
                    });
                }
                let mut ids: Vec<u32> = entries.iter().map(|e| e.entry_id).collect();
                ids.sort_unstable();
                ids.dedup();
                if ids.len() != entries.len() {
                    return Err(());
                }
                Ok(Self::Queue {
                    rev: fields.integer(1, u64::from(u32::MAX))? as u32,
                    entries,
                })
            }
            3 => {
                let fields = Fields::new(body, 5, None, None)?;
                Ok(Self::State(State {
                    queue_rev: fields.integer(1, u64::from(u32::MAX))? as u32,
                    entry_id: fields.integer(2, u64::from(u32::MAX))? as u32,
                    position_ms: fields.integer(3, 86_400_000)? as u32,
                    at_relay_ms: fields.integer(4, i64::MAX as u64)? as i64,
                    playing: fields.boolean(5)?,
                }))
            }
            4 => {
                let fields = Fields::new(body, 1, None, None)?;
                let reason = Refusal::from_wire(fields.integer(1, 255)? as u8).ok_or(())?;
                Ok(Self::Refused(reason))
            }
            10 => {
                let fields = Fields::new(body, 1, None, None)?;
                let name = fields.string(1)?;
                Ok(Self::Knock(Member::new(0, &name).name))
            }
            11 => {
                let fields = Fields::new(body, 9, None, None)?;
                let entry_id = fields.integer(1, u64::from(u32::MAX))? as u32;
                let tag = fields.choice(&[2, 3, 4, 5, 6, 7, 8, 9])?;
                let action = match tag {
                    4 => Action::Seek(fields.integer(4, 86_400_000)? as u32),
                    7 => Action::Jump(fields.integer(7, u64::from(u32::MAX))? as u32),
                    8 => {
                        let add = Fields::new(fields.bytes(8)?, 2, None, None)?;
                        let video_id = add.string(1)?;
                        if !crate::api::is_video_id(&video_id) {
                            return Err(());
                        }
                        Action::Add {
                            video_id,
                            next: add.boolean(2)?,
                        }
                    }
                    other => {
                        if !fields.boolean(other)? {
                            return Err(());
                        }
                        match other {
                            2 => Action::Play,
                            3 => Action::Pause,
                            5 => Action::Next,
                            6 => Action::Previous,
                            9 => Action::Resync,
                            _ => return Err(()),
                        }
                    }
                };
                Ok(Self::Request { entry_id, action })
            }
            _ => Err(()),
        }
    }
}

/// One decoded protobuf message: fields by number, rejecting what the schema
/// doesn't allow.
struct Fields<'a> {
    values: Vec<(u64, Value<'a>)>,
}

impl<'a> Fields<'a> {
    fn new(
        bytes: &'a [u8],
        through: u64,
        repeated: Option<u64>,
        skipping: Option<std::ops::RangeInclusive<u64>>,
    ) -> Result<Self, ()> {
        let known = |number: u64| {
            number <= through && !skipping.as_ref().is_some_and(|gap| gap.contains(&number))
        };
        let values = parse_fields(bytes).ok_or(())?;
        let mut seen: u64 = 0;
        for (number, value) in &values {
            if !known(*number) {
                continue;
            }
            if matches!(value, Value::Fixed32(_) | Value::Fixed64(_)) {
                return Err(());
            }
            if Some(*number) == repeated {
                continue;
            }
            let bit = 1u64.checked_shl(*number as u32).ok_or(())?;
            if seen & bit != 0 {
                return Err(());
            }
            seen |= bit;
        }
        Ok(Self { values })
    }

    fn has(&self, number: u64) -> bool {
        self.values.iter().any(|(n, _)| *n == number)
    }

    fn choice(&self, allowed: &[u64]) -> Result<u64, ()> {
        let mut selected = None;
        for (number, _) in &self.values {
            if allowed.contains(number) {
                if selected.is_some() {
                    return Err(());
                }
                selected = Some(*number);
            }
        }
        selected.ok_or(())
    }

    fn bytes(&self, number: u64) -> Result<&'a [u8], ()> {
        self.values
            .iter()
            .find(|(n, _)| *n == number)
            .and_then(|(_, value)| match value {
                Value::Bytes(bytes) => Some(*bytes),
                _ => None,
            })
            .ok_or(())
    }

    fn list(&self, number: u64, limit: usize) -> Result<Vec<&'a [u8]>, ()> {
        let mut out = Vec::new();
        for (n, value) in &self.values {
            if *n != number {
                continue;
            }
            if out.len() >= limit {
                return Err(());
            }
            match value {
                Value::Bytes(bytes) => out.push(*bytes),
                _ => return Err(()),
            }
        }
        Ok(out)
    }

    fn integer(&self, number: u64, max: u64) -> Result<u64, ()> {
        let value = self
            .values
            .iter()
            .find(|(n, _)| *n == number)
            .and_then(|(_, value)| match value {
                Value::Varint(value) => Some(*value),
                _ => None,
            })
            .ok_or(())?;
        (value <= max).then_some(value).ok_or(())
    }

    fn boolean(&self, number: u64) -> Result<bool, ()> {
        Ok(self.integer(number, 1)? == 1)
    }

    fn string(&self, number: u64) -> Result<String, ()> {
        String::from_utf8(self.bytes(number)?.to_vec()).map_err(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trips(message: Message) {
        let bytes = message.encode().unwrap();
        let decoded = Message::decode(&bytes).unwrap();
        if let Message::Knock(ref name) = message {
            assert_eq!(decoded, Message::Knock(Member::new(0, name).name));
        } else {
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn messages_round_trip() {
        let members = vec![
            Member::new(1, "Host"),
            Member::new(2, "Ana 🎵"),
            Member::new(3, "Bo"),
        ];
        round_trips(Message::Roster {
            members,
            permissions: Permissions(Permissions::ADD | Permissions::CONTROL),
            recipient: Some(2),
        });
        round_trips(Message::Roster {
            members: vec![Member::new(1, "Host")],
            permissions: Permissions(Permissions::CONTROL),
            recipient: None,
        });
        round_trips(Message::Queue {
            rev: 7,
            entries: vec![
                Entry::new(1, "dQw4w9WgXcQ", "Song", "Artist", 213, false, 1),
                Entry::new(2, "", "Local", "Somebody", 100, true, 2),
            ],
        });
        round_trips(Message::State(State {
            queue_rev: 7,
            entry_id: 1,
            position_ms: 42_000,
            at_relay_ms: 1_700_000_000_000,
            playing: true,
        }));
        round_trips(Message::Refused(Refusal::Stale));
        round_trips(Message::Knock("Ana".into()));
        for action in [
            Action::Play,
            Action::Pause,
            Action::Seek(12_345),
            Action::Next,
            Action::Previous,
            Action::Jump(9),
            Action::Add {
                video_id: "dQw4w9WgXcQ".into(),
                next: true,
            },
            Action::Resync,
        ] {
            round_trips(Message::Request {
                entry_id: 3,
                action,
            });
        }
    }

    #[test]
    fn names_and_titles_are_cleaned() {
        assert_eq!(plain("  Ana\u{200B} 🎵\u{0007} ", 64), "Ana 🎵");
        assert_eq!(Member::new(0, "\u{200B}\u{0000}").name, "Guest");
        assert_eq!(plain("abcdef", 3), "abc");
        // Family emoji keeps its joiners.
        assert_eq!(plain("👩\u{200D}👩", 64), "👩\u{200D}👩");
    }

    #[test]
    fn malformed_messages_are_refused() {
        assert!(Message::decode(&[]).is_err());
        // Two envelope fields at once.
        let mut both = Message::Knock("a".into()).encode().unwrap();
        both.extend_from_slice(&Message::Refused(Refusal::Stale).encode().unwrap());
        assert!(Message::decode(&both).is_err());
        // A queue entry with a bad video id.
        let bad = Message::Queue {
            rev: 1,
            entries: vec![Entry::new(1, "not an id", "t", "a", 10, false, 1)],
        };
        assert!(bad.encode().is_err());
        // A seek past a day.
        assert!(
            Message::Request {
                entry_id: 1,
                action: Action::Seek(86_400_001)
            }
            .encode()
            .is_err()
        );
        // Duplicate roster slots.
        let dup = Message::Roster {
            members: vec![Member::new(1, "a"), Member::new(1, "b")],
            permissions: Permissions(0),
            recipient: None,
        };
        assert!(Message::decode(&dup.encode().unwrap()).is_err());
    }
}
