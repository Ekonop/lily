//! A Jam session: one loop that holds the relay socket, the host's or guest's
//! keys, the outbox and the reconnect logic, and posts its events to the app.

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as Ws;
use x25519_dalek::{PublicKey, StaticSecret};

use super::{
    clock::JamClock,
    crypto::{Cipher, Sequence},
    frame::{Close, Command as Wire, Frame},
    host::{Decision, Host},
    invite::Invite,
    message::{Member, Message, Refusal},
    outbox::{Outbox, Step},
    random,
    transport::{Socket, connect},
};

/// The relay's room timeout and the pace of its `TIME` and pings.
const PING_EVERY: Duration = Duration::from_secs(50);
const TIME_EVERY: Duration = Duration::from_secs(15);
const TICK: Duration = Duration::from_millis(40);

/// What the session tells the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Hosting(Invite),
    Waiting,
    Joined(Member),
    Knock(Member),
    Away(u8),
    Left(u8),
    Locked(bool),
    HostAway,
    HostBack,
    Message { from: u8, message: Message },
    Closed(Close),
    Reconnecting,
}

/// What the app tells the session.
pub enum To {
    Approve(u8),
    Deny(u8),
    Kick(u8),
    Lock(bool),
    Send { message: Message, to: Option<u8> },
    End,
}

pub struct Session {
    pub invite: Invite,
    pub role_host: bool,
    events: mpsc::UnboundedReceiver<Event>,
    commands: mpsc::UnboundedSender<To>,
}

impl Session {
    /// Opens a room; the invite is ready at once, the relay a moment later.
    pub fn host() -> Self {
        let host = Host::new();
        let invite = host.invite.clone();
        let (events_tx, events) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        tokio::spawn(run(Role::Host(Box::new(host)), invite.clone(), events_tx, commands_rx));
        Self {
            invite,
            role_host: true,
            events,
            commands,
        }
    }

    pub fn join(invite: Invite, name: String) -> Self {
        let secret = StaticSecret::from(random::<32>());
        let cipher = Cipher::new(&invite, &secret, None).ok();
        let guest = Guest {
            name,
            secret,
            cipher,
            token: None,
            authenticated: false,
            host_away: false,
            slot: None,
        };
        let (events_tx, events) = mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::unbounded_channel();
        tokio::spawn(run(Role::Guest(guest), invite.clone(), events_tx, commands_rx));
        Self {
            invite,
            role_host: false,
            events,
            commands,
        }
    }

    pub fn poll(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    fn send(&self, command: To) {
        let _ = self.commands.send(command);
    }

    pub fn approve(&self, slot: u8) {
        self.send(To::Approve(slot));
    }

    pub fn deny(&self, slot: u8) {
        self.send(To::Deny(slot));
    }

    pub fn kick(&self, slot: u8) {
        self.send(To::Kick(slot));
    }

    pub fn lock(&self, on: bool) {
        self.send(To::Lock(on));
    }

    pub fn publish(&self, message: Message, to: Option<u8>) {
        self.send(To::Send { message, to });
    }

    pub fn end(&self) {
        self.send(To::End);
    }
}

struct Guest {
    name: String,
    secret: StaticSecret,
    token: Option<[u8; 16]>,    cipher: Option<Cipher>,
    authenticated: bool,
    host_away: bool,
    slot: Option<u8>,
}

enum Role {
    Host(Box<Host>),
    Guest(Guest),
}

impl Role {
    fn host(&mut self) -> Option<&mut Host> {
        match self {
            Self::Host(host) => Some(host),
            Self::Guest(_) => None,
        }
    }

    fn guest(&mut self) -> Option<&mut Guest> {
        match self {
            Self::Host(_) => None,
            Self::Guest(guest) => Some(guest),
        }
    }
}

async fn read_next(socket: &mut Option<Socket>) -> Option<Result<Ws, tokio_tungstenite::tungstenite::Error>> {
    match socket {
        Some(socket) => socket.next().await,
        None => std::future::pending().await,
    }
}

async fn run(
    mut role: Role,
    invite: Invite,
    events: mpsc::UnboundedSender<Event>,
    mut commands: mpsc::UnboundedReceiver<To>,
) {
    let room = invite.room();
    let mut seq = Sequence::default();
    let mut clock = JamClock::default();
    let mut outbox = Outbox::default();
    let mut socket: Option<Socket> = None;
    let mut welcomed = false;
    let mut established = false;
    let mut attempts: u32 = 0;
    let mut opened_at = Instant::now();
    let mut last_ping = Instant::now();
    let mut last_time = Instant::now();
    let mut awaiting_pong = false;
    let mut pending_time: Option<i64> = None;
    let mut retry_at: Option<Instant> = None;
    let mut ticker = tokio::time::interval(TICK);
    let emit = |event: Event| {
        let _ = events.send(event);
    };

    loop {
        // Reconnect when the backoff has elapsed.
        if socket.is_none()
            && retry_at.is_none_or(|at| Instant::now() >= at)
        {
            retry_at = None;
            if seq.reconnect().is_err() {
                emit(Event::Closed(Close::Unavailable));
                return;
            }
            match connect(room).await {
                Ok(ws) => {
                    socket = Some(ws);
                    opened_at = Instant::now();
                    welcomed = false;
                    awaiting_pong = false;
                    let command = match &mut role {
                        Role::Host(host) => Wire::Open {
                            key: host.invite.host_key,
                            token: host.token, },
                        Role::Guest(guest) => {
                            match guest.cipher.as_mut().and_then(|cipher| {
                                let bytes = Message::Knock(guest.name.clone()).encode().ok()?;
                                cipher.seal(&bytes, &mut seq).ok()
                            }) {
                                Some(sealed) => Wire::Knock {
                                    key: PublicKey::from(&guest.secret).to_bytes(),
                                    sealed,
                                },
                                None => Wire::Knock {
                                    key: PublicKey::from(&guest.secret).to_bytes(),
                                    sealed: Vec::new(),
                                },
                            }
                        }
                    };
                    if let Some(ws) = socket.as_mut()
                        && ws.send(Ws::Binary(command.data().into())).await.is_err()
                    {
                        socket = None;
                    }
                }
                Err(e) => {
                    log::debug!("jam: could not reach the relay: {e}");
                    attempts = attempts.saturating_add(1);
                    let wait = Duration::from_secs(u64::from((1u32 << attempts.min(4)).min(15)));
                    retry_at = Some(Instant::now() + wait);
                }
            }
        }

        tokio::select! {
            incoming = read_next(&mut socket) => {
                match incoming {
                    Some(Ok(Ws::Binary(bytes))) => {
                        let Some(frame) = Frame::parse(&bytes) else {
                            log::debug!("jam: the relay sent a frame we could not read");
                            continue;
                        };
                                                match frame {
                            Frame::Welcome { slot, relay, token, flags } => {
                                let now = clock.ticks();
                                clock.reset(Some(relay), now);
                                let returning = established;
                                welcomed = true;
                                established = true;
                                attempts = 0;
                                match &mut role {
                                    Role::Host(host) => {
                                        if returning {
                                            host.begin_replay();
                                        }
                                        if flags & 2 != 0 {
                                            host.set_locked(true);
                                        }
                                        emit(Event::Hosting(invite.clone()));
                                        if host.locked {
                                            emit(Event::Locked(true));
                                        }
                                    }
                                    Role::Guest(guest) => {
                                        guest.token = Some(token);
                                        guest.slot = Some(slot);
                                    }
                                }
                            }
                            Frame::Wait => {
                                // A guest's knock is in the relay's queue.
                                welcomed = true;
                                if role.guest().is_some() {
                                    emit(Event::Waiting);
                                }
                            }
                            Frame::Knocked { slot, guest_key, sealed } => {
                                if let Some(host) = role.host() {
                                    match host.knock(slot, guest_key, &sealed) {
                                        Decision::Ask(member) => emit(Event::Knock(member)),
                                        Decision::Approve => { outbox.enqueue(Wire::Approve(slot)); }
                                        Decision::Deny => { outbox.enqueue(Wire::Deny(slot)); }
                                        Decision::Ignore => {}
                                    }
                                }
                            }
                            Frame::Joined { slot, guest_key } => match &mut role {
                                Role::Host(host) => {
                                    if let Some(member) = host.joined(slot, guest_key) {
                                        emit(Event::Joined(member));
                                    }
                                }
                                Role::Guest(guest) => {
                                    let own = PublicKey::from(&guest.secret).to_bytes();
                                    if guest_key == own && !guest.authenticated {
                                        guest.authenticated = true;
                                        guest.slot = Some(slot);
                                        emit(Event::Joined(Member::new(slot, &guest.name)));
                                    }
                                }
                            },
                            Frame::Away(slot) => {
                                if let Some(host) = role.host()
                                    && host.away(slot)
                                {
                                    emit(Event::Away(slot));
                                }
                            }
                            Frame::Left(slot) => {
                                if let Some(host) = role.host()
                                    && host.remove(slot)
                                {
                                    outbox.discard(slot);
                                    emit(Event::Left(slot));
                                }
                            }
                            Frame::HostAway => {
                                if let Some(guest) = role.guest() {
                                    guest.host_away = true;
                                    if let Some(cipher) = guest.cipher.as_mut() {
                                        cipher.host_went_away();
                                    }
                                    emit(Event::HostAway);
                                }
                            }
                            Frame::HostBack => {
                                if let Some(guest) = role.guest() {
                                    guest.host_away = false;
                                    emit(Event::HostBack);
                                }
                            }
                            Frame::Locked => emit(Event::Locked(true)),
                            Frame::Closed(reason) => {
                                emit(Event::Closed(reason));
                                return;
                            }
                            Frame::From { slot, sealed } => {
                                if let Some(host) = role.host() {
                                    match host.request(&sealed, slot, clock.ticks()) {
                                        Ok(Some(Message::Request { entry_id, action })) => {
                                            emit(Event::Message {
                                                from: slot,
                                                message: Message::Request { entry_id, action },
                                            });
                                        }
                                        Ok(Some(Message::Knock(_))) | Ok(Some(_)) | Ok(None) => {
                                            outbox.enqueue(Wire::ToSlot {
                                                slot,
                                                sealed: Message::Refused(Refusal::Permission).encode().unwrap_or_default(),
                                            });
                                        }
                                        Err(()) => {
                                            log::debug!("jam: a guest sent frames we could not read");
                                        }
                                    }
                                }
                            }
                            Frame::FromHost(sealed) => {
                                if let Some(guest) = role.guest()
                                    && let Some(cipher) = guest.cipher.as_mut()
                                {
                                    match cipher.open(&sealed).map(|bytes| Message::decode(&bytes)) {
                                        Ok(Ok(message)) => {
                                            if !guest.authenticated {
                                                guest.authenticated = true;
                                                if let Some(slot) = guest.slot {
                                                    emit(Event::Joined(Member::new(slot, &guest.name)));
                                                }
                                            }
                                            emit(Event::Message { from: 0, message });
                                        }
                                        _ => log::debug!("jam: the host's message could not be read"),
                                    }
                                }
                            }
                            Frame::Time { relay, sent } => {
                                if pending_time == Some(sent) {
                                    pending_time = None;
                                    let now = clock.ticks();
                                    clock.sample(sent, now, relay);
                                }
                            }
                        }
                    }
                    Some(Ok(Ws::Ping(payload))) => {
                        if let Some(ws) = socket.as_mut() {
                            let _ = ws.send(Ws::Pong(payload)).await;
                        }
                    }
                    Some(Ok(Ws::Pong(_))) => awaiting_pong = false,
                    _ => {
                        // Connection lost: the tick below reconnects with backoff.
                        socket = None;
                    }
                }
            }
            _ = ticker.tick() => {
                // Commands from the app, then timers and the outbox.
                loop {
                    match commands.try_recv() {
                        Ok(To::Approve(slot)) => {
                            if role.host().is_some_and(|host| host.approve(slot)) {
                                outbox.enqueue(Wire::Approve(slot));
                            }
                        }
                        Ok(To::Deny(slot)) => {
                            if let Some(host) = role.host() {
                                host.remove(slot);
                            }
                            outbox.enqueue(Wire::Deny(slot));
                        }
                        Ok(To::Kick(slot)) => {
                            if let Some(host) = role.host() {
                                host.remove(slot);
                            }
                            outbox.enqueue(Wire::Kick(slot));
                        }
                        Ok(To::Lock(on)) => {
                            if let Some(host) = role.host() {
                                host.set_locked(on);
                            }
                            outbox.enqueue(Wire::Lock(on));
                        }
                        Ok(To::Send { message, to }) => match &mut role {
                            Role::Host(host) => {
                                let slots = match to {
                                    Some(slot) => vec![slot],
                                    None => host.recipients(),
                                };
                                if let Err(()) = outbox.publish(&message, &slots) {
                                    log::debug!("jam: a message could not be encoded");
                                }
                            }
                            Role::Guest(guest) => {
                                if let (Some(cipher), Ok(bytes)) = (guest.cipher.as_mut(), message.encode()) {
                                    if let Ok(sealed) = cipher.seal(&bytes, &mut seq) {
                                        outbox.enqueue(Wire::ToHost(sealed));
                                    }
                                }
                            }
                        },
                        Ok(To::End) => {
                            let command = match &role {
                                Role::Host(_) => Wire::End,
                                Role::Guest(_) => Wire::Leave,
                            };
                            if let Some(ws) = socket.as_mut() {
                                let _ = ws.send(Ws::Binary(command.data().into())).await;
                            }
                            return;
                        }
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => return,
                    }
                }

                if socket.is_none() {
                    continue;
                }
                // Give up on an opening that never got its welcome.
                if !welcomed && opened_at.elapsed() > Duration::from_secs(15) {
                    socket = None;
                    established = false;
                    if retry_at.is_none() {
                        retry_at = Some(Instant::now() + Duration::from_secs(1));
                        attempts = attempts.saturating_add(1);
                        emit(Event::Reconnecting);
                    }
                    continue;
                }
                // Flush a few frames from the outbox each tick.
                for _ in 0..8 {
                    let host = role.host().map(|host| &*host);
                    match outbox.next(host, &mut seq, clock.ticks()) {
                        Ok(Some(Step::Send(bytes))) => {
                            if let Some(ws) = socket.as_mut()
                                && ws.send(Ws::Binary(bytes.into())).await.is_err()
                            {
                                socket = None;
                                break;
                            }
                        }
                        Ok(Some(Step::Wait)) => break,
                        Ok(None) => break,
                        Err(()) => {
                            log::debug!("jam: could not seal a message");
                            break;
                        }
                    }
                }
                // Pings keep a quiet socket alive; a silent one is dropped.
                if opened_at.elapsed() > Duration::from_secs(15) && welcomed {
                    if last_ping.elapsed() >= PING_EVERY {
                        if awaiting_pong {
                            socket = None;
                            established = false;
                            emit(Event::Reconnecting);
                            continue;
                        }
                        last_ping = Instant::now();
                        awaiting_pong = true;
                        if let Some(ws) = socket.as_mut() {
                            let _ = ws.send(Ws::Ping(Vec::new())).await;
                        }
                    }
                    if last_time.elapsed() >= TIME_EVERY && pending_time.is_none() {
                        last_time = Instant::now();
                        let sent = clock.ticks();
                        pending_time = Some(sent);
                        outbox.enqueue(Wire::Time(sent));
                    }
                }
                if socket.is_some() && retry_at.is_some() {
                    retry_at = None;
                }
                if socket.is_none() && retry_at.is_none() && established {
                    established = false;
                    attempts = attempts.saturating_add(1);
                    let wait = Duration::from_secs(u64::from((1u32 << attempts.min(4)).min(15)));
                    retry_at = Some(Instant::now() + wait);
                    emit(Event::Reconnecting);
                    if let Some(guest) = role.guest() {
                        guest.authenticated = false;
                        guest.slot = None;
                    }
                    outbox.clear();
                }
            }
        }

    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jam::message::{Action, Permissions, State};
    use std::time::Duration;

    async fn wait_for(session: &mut Session, what: &str) -> Event {
        match tokio::time::timeout(Duration::from_secs(20), session.next()).await {
            Ok(Some(event)) => event,
            Ok(None) => panic!("{what}: the session closed"),
            Err(_) => panic!("{what}: no answer in time"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the live relay"]
    async fn hosts_and_guests_meet_through_the_relay() {
        let mut host = Session::host();
        let invite = host.invite.clone();
        assert_eq!(wait_for(&mut host, "host open").await, Event::Hosting(invite.clone()));

        let mut guest = Session::join(invite, "Ana".into());
        assert_eq!(wait_for(&mut guest, "guest knocked").await, Event::Waiting);

        let slot = match wait_for(&mut host, "host knocked").await {
            Event::Knock(member) => {
                assert_eq!(member.name, "Ana");
                host.approve(member.slot);
                member.slot
            }
            other => panic!("expected a knock, got {other:?}"),
        };
        match wait_for(&mut host, "host joined").await {
            Event::Joined(member) => assert_eq!(member.slot, slot),
            other => panic!("expected a join, got {other:?}"),
        }
        let roster = Message::Roster {
            members: vec![Member::new(0, "Host"), Member::new(slot, "Ana")],
            permissions: Permissions(Permissions::ADD | Permissions::CONTROL),
            recipient: None,
        };
        host.publish(roster.clone(), Some(slot));
        // The guest's first sealed message from the host is what makes it joined.
        let joined = loop {
            match wait_for(&mut guest, "guest joined").await {
                Event::Waiting => continue,
                other => break other,
            }
        };
        assert_eq!(joined, Event::Joined(Member::new(slot, "Ana")));
        match wait_for(&mut guest, "guest roster").await {
            Event::Message { from: 0, message } => match message {
                Message::Roster { members, .. } => assert_eq!(members.len(), 2),
                other => panic!("expected a roster, got {other:?}"),
            },
            other => panic!("expected a message, got {other:?}"),
        }

        host.publish(
            Message::State(State {
                queue_rev: 1,
                entry_id: 9,
                position_ms: 1_000,
                at_relay_ms: 1,
                playing: true,
            }),
            Some(slot),
        );
        assert!(matches!(
            wait_for(&mut guest, "guest state").await,
            Event::Message { message: Message::State(State { entry_id: 9, .. }), .. }
        ));

        let request = Message::Request {
            entry_id: 9,
            action: Action::Pause,
        };
        guest.publish(request.clone(), None);
        match wait_for(&mut host, "host request").await {
            Event::Message { from, message } => {
                assert_eq!(from, slot);
                assert_eq!(message, request);
            }
            other => panic!("expected a request, got {other:?}"),
        }

        guest.end();
        host.end();
    }
}
