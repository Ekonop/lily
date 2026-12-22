//! Global shortcuts through the desktop portal, which is the only way a
//! Wayland app may hold a key of its own.
//!
//! The portal's `org.freedesktop.portal.GlobalShortcuts` takes a session and a
//! list of shortcuts (`BindShortcuts`), and reports each press as an
//! `Activated` signal on that session. Both are asynchronous: every method
//! answers with a request object whose `Response` signal carries the result.
//! So the work runs on threads of its own, and the UI thread only posts what
//! the shortcuts should be and reads back which of them the desktop took.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::Duration,
};

use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator},
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::platform::{hotkeys::Command, tray::{self, Action}};

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const OBJECT: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

/// How long a bind answer is awaited, so Settings never hangs on a desktop
/// that takes its time.
const REPLY_LIMIT: Duration = Duration::from_secs(2);

/// What the UI thread asks the portal thread to do.
enum Cmd {
    /// The shortcuts to hold: (id, description, trigger).
    Set(Vec<(String, String, String)>),
    /// Hold nothing: the app is capturing keys, or quitting.
    Clear,
}

struct Worker {
    cmd: Sender<Cmd>,
    reply: Mutex<Receiver<Vec<String>>>,
}

static WORKER: OnceLock<Option<Worker>> = OnceLock::new();
/// The ids the desktop is holding right now; an `Activated` for any other is
/// from a binding that has since been cleared or replaced.
static BOUND: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static TOKENS: AtomicU32 = AtomicU32::new(0);

/// Whether this desktop offers the GlobalShortcuts portal at all, read once by
/// asking for the interface's version property.
pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| match connect() {
        Ok(conn) => match conn.call_method(
            Some(DESTINATION),
            OBJECT,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.portal.GlobalShortcuts", "version"),
        ) {
            Ok(reply) => reply
                .body()
                .deserialize::<OwnedValue>()
                .is_ok_and(|v| u32::try_from(v).is_ok_and(|v| v >= 1)),
            Err(e) => {
                log::info!("this desktop has no GlobalShortcuts portal: {e}");
                false
            }
        },
        Err(e) => {
            log::info!("no session bus for global shortcuts: {e}");
            false
        }
    })
}

/// Replaces the held shortcuts and returns the ids the desktop bound.
///
/// The desktop answers on a thread of its own; this waits a moment for the
/// answer so Settings can mark the keys it refused, and takes the requested
/// set as bound if the answer is slower than that.
pub fn bind(shortcuts: &[(String, String, String)]) -> Vec<String> {
    let wanted: Vec<String> = shortcuts.iter().map(|(id, _, _)| id.clone()).collect();
    let Some(worker) = worker() else {
        return wanted;
    };
    if worker.cmd.send(Cmd::Set(shortcuts.to_vec())).is_err() {
        return wanted;
    }
    let reply = worker
        .reply
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match reply.recv_timeout(REPLY_LIMIT) {
        Ok(ids) => ids,
        Err(_) => wanted,
    }
}

/// Lets go of every shortcut without closing the session, so capturing keys in
/// the window does not fight the portal.
pub fn clear() {
    if let Ok(mut bound) = BOUND.lock() {
        *bound = None;
    }
    if let Some(Some(worker)) = WORKER.get() {
        let _ = worker.cmd.send(Cmd::Clear);
    }
}

fn worker() -> Option<&'static Worker> {
    WORKER
        .get_or_init(|| {
            let (cmd_tx, cmd_rx) = channel::<Cmd>();
            let (reply_tx, reply_rx) = channel::<Vec<String>>();
            thread::Builder::new()
                .name("lily-global-shortcuts".into())
                .spawn(move || {
                    if let Err(e) = run(cmd_rx, reply_tx) {
                        log::info!("the global-shortcuts portal thread stopped: {e}");
                    }
                })
                .ok()?;
            Some(Worker {
                cmd: cmd_tx,
                reply: Mutex::new(reply_rx),
            })
        })
        .as_ref()
}

fn connect() -> zbus::Result<Connection> {
    Connection::session()
}

/// The portal thread: one session for the life of the process, bound again
/// each time the shortcuts change.
fn run(cmd_rx: Receiver<Cmd>, reply_tx: Sender<Vec<String>>) -> zbus::Result<()> {
    let conn = connect()?;
    let session = new_session(&conn)?;
    spawn_listener(session.clone());

    while let Ok(cmd) = cmd_rx.recv() {
        let answer = match cmd {
            Cmd::Set(shortcuts) => {
                let ids = bind_shortcuts(&conn, &session, &shortcuts).unwrap_or_else(|e| {
                    let message = e.to_string();
                    if message.contains("An app id is required") {
                        log::info!(
                            "the desktop asked for an app id: global shortcuts work when Lily is                              started from its desktop entry, not from a terminal ({e})"
                        );
                    } else {
                        log::info!("the desktop refused the shortcuts: {e}");
                    }
                    Vec::new()
                });
                if let Ok(mut bound) = BOUND.lock() {
                    *bound = Some(ids.iter().cloned().collect());
                }
                ids
            }
            Cmd::Clear => {
                let _ = bind_shortcuts(&conn, &session, &[]);
                if let Ok(mut bound) = BOUND.lock() {
                    *bound = None;
                }
                Vec::new()
            }
        };
        let _ = reply_tx.send(answer);
    }
    Ok(())
}

/// A handle token no earlier request used, so the request paths never collide.
fn next_token() -> String {
    format!("lily_shortcuts_{}", TOKENS.fetch_add(1, Ordering::Relaxed))
}

/// The request object path the portal will answer on for `token`.
fn request_path(conn: &Connection, token: &str) -> String {
    let sender = conn.unique_name().map(|n| n.to_string()).unwrap_or_default();
    let sender = sender.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sender}/{token}")
}

/// Subscribes to the `Response` of a request before it is made, so a fast
/// answer is never missed.
fn response_stream(conn: &Connection, token: &str) -> zbus::Result<MessageIterator> {
    let path = request_path(conn, token);
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(REQUEST_INTERFACE)?
        .member("Response")?
        .path(path.as_str())?
        .build();
    MessageIterator::for_match_rule(rule, conn, Some(1))
}

/// Reads a request's `Response` signal: the result dictionary, or the portal's
/// refusal.
fn await_response(responses: &mut MessageIterator, method: &str) -> zbus::Result<HashMap<String, OwnedValue>> {
    let signal = responses
        .next()
        .ok_or_else(|| zbus::Error::Failure(format!("the portal closed the {method} request")))??;
    let (code, results): (u32, HashMap<String, OwnedValue>) = signal.body().deserialize()?;
    if code != 0 {
        return Err(zbus::Error::Failure(format!(
            "the portal answered {code} to {method}"
        )));
    }
    Ok(results)
}

/// Creates the session and returns its object path.
fn new_session(conn: &Connection) -> zbus::Result<String> {
    let token = next_token();
    let mut responses = response_stream(conn, &token)?;
    let mut options: HashMap<String, Value> = HashMap::new();
    options.insert("handle_token".into(), Value::from(token));
    options.insert(
        "session_handle_token".into(),
        Value::from("lily_shortcuts_session".to_owned()),
    );
    conn.call_method(
        Some(DESTINATION),
        OBJECT,
        Some(INTERFACE),
        "CreateSession",
        &options,
    )?;
    let results = await_response(&mut responses, "CreateSession")?;
    results
        .get("session_handle")
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .ok_or_else(|| zbus::Error::Failure("no session handle in the portal's answer".into()))
}

/// Binds the shortcuts to the session; returns the ids the desktop took.
fn bind_shortcuts(
    conn: &Connection,
    session: &str,
    shortcuts: &[(String, String, String)],
) -> zbus::Result<Vec<String>> {
    let token = next_token();
    let mut responses = response_stream(conn, &token)?;

    let mut entries: Vec<(String, HashMap<String, Value>)> = Vec::new();
    for (id, description, trigger) in shortcuts {
        let mut props: HashMap<String, Value> = HashMap::new();
        props.insert("description".into(), Value::from(description.clone()));
        if !trigger.is_empty() {
            props.insert("preferred_trigger".into(), Value::from(trigger.clone()));
        }
        entries.push((id.clone(), props));
    }
    let mut options: HashMap<String, Value> = HashMap::new();
    options.insert("handle_token".into(), Value::from(token));

    // The portal's signature is `oa(sa{sv})sa{sv}`: the session is an object
    // path, not the string `CreateSession` handed back.
    let session = zbus::zvariant::ObjectPath::try_from(session)?;
    conn.call_method(
        Some(DESTINATION),
        OBJECT,
        Some(INTERFACE),
        "BindShortcuts",
        &(&session, entries, "", options),
    )?;
    let results = await_response(&mut responses, "BindShortcuts")?;
    let bound: Vec<(String, HashMap<String, OwnedValue>)> = results
        .get("shortcuts")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<(String, HashMap<String, OwnedValue>)>::try_from(v).ok())
        .unwrap_or_default();
    Ok(bound.into_iter().map(|(id, _)| id).collect())
}

/// Listens for `Activated` on the session, on a connection and thread of its
/// own so the portal thread stays free to bind again.
fn spawn_listener(session: String) {
    let _ = thread::Builder::new()
        .name("lily-global-shortcuts-listener".into())
        .spawn(move || {
            let Ok(conn) = Connection::session() else {
                return;
            };
            let Ok(rule) = (|| -> zbus::Result<_> {
                Ok(MatchRule::builder()
                    .msg_type(Type::Signal)
                    .interface(INTERFACE)?
                    .member("Activated")?
                    .path(session.as_str())?
                    .build())
            })() else {
                return;
            };
            let Ok(iterator) = MessageIterator::for_match_rule(rule, &conn, Some(32)) else {
                return;
            };
            for message in iterator.flatten() {
                let Ok((_session, id, _timestamp, _options)): zbus::Result<(
                    OwnedObjectPath,
                    String,
                    u64,
                    HashMap<String, OwnedValue>,
                )> = message.body().deserialize()
                else {
                    continue;
                };
                let held = BOUND
                    .lock()
                    .ok()
                    .is_some_and(|bound| bound.as_ref().is_some_and(|ids| ids.contains(&id)));
                if held && let Some(action) = action_for(&id) {
                    tray::post_action(action);
                }
            }
        });
}

/// The id a shortcut is bound under: `cmd` and the command's place in
/// `Command::ALL`.
pub fn id_for(command: Command) -> String {
    format!("cmd{}", command as usize)
}

fn action_for(id: &str) -> Option<Action> {
    let index: usize = id.strip_prefix("cmd")?.parse().ok()?;
    Some(match Command::at(index)? {
        Command::PlayPause => Action::PlayPause,
        Command::Next => Action::Next,
        Command::Previous => Action::Previous,
        Command::VolumeUp => Action::Volume(true),
        Command::VolumeDown => Action::Volume(false),
        Command::ShowHide => Action::ShowHide,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_to_actions() {
        assert_eq!(id_for(Command::PlayPause), "cmd0");
        assert!(matches!(action_for("cmd0"), Some(Action::PlayPause)));
        assert!(matches!(action_for("cmd3"), Some(Action::Volume(true))));
        assert!(matches!(action_for("cmd4"), Some(Action::Volume(false))));
        assert!(action_for("cmd9").is_none());
        assert!(action_for("other").is_none());
    }
}
