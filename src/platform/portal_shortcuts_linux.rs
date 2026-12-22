//! Global shortcuts through the desktop portal, which is the only way a
//! Wayland app may hold a key of its own.
//!
//! The portal's `org.freedesktop.portal.GlobalShortcuts` takes a session and a
//! list of shortcuts (`BindShortcuts`), and reports each press as an
//! `Activated` signal on that session's object. Both are asynchronous: every
//! method answers with a request object whose `Response` signal carries the
//! result, and the `Activated` signal is addressed to the connection that
//! opened the session. So the whole of it — session, binds and presses — runs
//! as one task on the app's runtime, over one connection.
//!
//! The UI thread only posts what the shortcuts should be and reads back which
//! of them the desktop took.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex, OnceLock,
        mpsc::{Receiver, Sender, channel},
    },
    time::Duration,
};

use futures_util::StreamExt;
use zbus::{
    MatchRule, MessageStream,
    message::Type,
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

use crate::platform::{hotkeys::Command, tray::{self, Action}};

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const OBJECT: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

/// How long a bind answer is awaited on the UI thread, so Settings never hangs
/// on a desktop that takes its time.
const REPLY_LIMIT: Duration = Duration::from_secs(2);

/// What the UI thread asks the portal task to do.
enum Cmd {
    /// The shortcuts to hold: (id, description, trigger).
    Set(Vec<(String, String, String)>),
    /// Hold nothing: the app is capturing keys, or quitting.
    Clear,
}

static CMD: OnceLock<Option<tokio::sync::mpsc::Sender<Cmd>>> = OnceLock::new();
static REPLY: Mutex<Option<Receiver<Vec<String>>>> = Mutex::new(None);
/// The ids the desktop is holding right now; an `Activated` for any other is
/// from a binding that has since been cleared or replaced.
static BOUND: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Whether this desktop offers the GlobalShortcuts portal at all, read once by
/// asking for the interface's version property.
pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let Some(handle) = crate::http::runtime() else {
            return false;
        };
        let probed = handle.block_on(async {
            let conn = zbus::Connection::session().await?;
            let reply = conn
                .call_method(
                    Some(DESTINATION),
                    OBJECT,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.portal.GlobalShortcuts", "version"),
                )
                .await?;
            let version = reply.body().deserialize::<OwnedValue>()?;
            zbus::Result::Ok(u32::try_from(version).is_ok_and(|v| v >= 1))
        });
        match probed {
            Ok(true) => true,
            Ok(false) => {
                log::info!("this desktop's GlobalShortcuts portal is too old (no version 1)");
                false
            }
            Err(e) => {
                log::info!("this desktop has no GlobalShortcuts portal: {e}");
                false
            }
        }
    })
}

/// Replaces the held shortcuts and returns the ids the desktop bound.
///
/// The desktop answers on the app's runtime; this waits a moment for the
/// answer so Settings can mark the keys it refused, and takes the requested
/// set as bound if the answer is slower than that.
pub fn bind(shortcuts: &[(String, String, String)]) -> Vec<String> {
    let wanted: Vec<String> = shortcuts.iter().map(|(id, _, _)| id.clone()).collect();
    let Some(sender) = worker() else {
        return wanted;
    };
    if sender.blocking_send(Cmd::Set(shortcuts.to_vec())).is_err() {
        return wanted;
    }
    let reply = REPLY.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(reply) = reply.as_ref() else {
        return wanted;
    };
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
    if let Some(Some(sender)) = CMD.get() {
        let _ = sender.try_send(Cmd::Clear);
    }
}

/// The channel to the portal task, started on first use.
fn worker() -> Option<&'static tokio::sync::mpsc::Sender<Cmd>> {
    CMD.get_or_init(|| {
        let handle = crate::http::runtime()?;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<Cmd>(8);
        let (reply_tx, reply_rx) = channel::<Vec<String>>();
        if let Ok(mut slot) = REPLY.lock() {
            *slot = Some(reply_rx);
        }
        handle.spawn(async move {
            if let Err(e) = run(cmd_rx, reply_tx).await {
                log::info!("the global-shortcuts portal stopped: {e}");
            }
        });
        Some(cmd_tx)
    })
    .as_ref()
}

/// The portal task: one session for the life of the process, bound again each
/// time the shortcuts change, and the `Activated` signals that come back.
async fn run(
    mut cmd_rx: tokio::sync::mpsc::Receiver<Cmd>,
    reply: Sender<Vec<String>>,
) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let session = new_session(&conn).await?;
    log::debug!("portal shortcut session {session}");
    let mut activated = activated_stream(&conn).await?;

    loop {
        tokio::select! {
            // A shortcut the desktop fired.
            signal = activated.next() => {
                let Some(Ok(message)) = signal else {
                    log::info!("the desktop closed the global-shortcuts session");
                    return Ok(());
                };
                log::debug!("portal signal {}", message.header().member().map(|m| m.to_string()).unwrap_or_default());
                if let Some(action) = action_from(&message, &session) {
                    tray::post_action(action);
                }
            }
            // The app asking for a new set.
            command = cmd_rx.recv() => {
                let answer = match command {
                    Some(Cmd::Set(shortcuts)) => {
                        let ids = bind_shortcuts(&conn, &session, &shortcuts).await
                            .unwrap_or_else(|e| {
                                report_refusal(&e);
                                Vec::new()
                            });
                        if let Ok(mut bound) = BOUND.lock() {
                            *bound = Some(ids.iter().cloned().collect());
                        }
                        ids
                    }
                    Some(Cmd::Clear) => {
                        let _ = bind_shortcuts(&conn, &session, &[]).await;
                        if let Ok(mut bound) = BOUND.lock() {
                            *bound = None;
                        }
                        Vec::new()
                    }
                    None => return Ok(()),
                };
                let _ = reply.send(answer);
            }
        }
    }
}

fn report_refusal(e: &zbus::Error) {
    let message = e.to_string();
    if message.contains("An app id is required") {
        log::info!(
            "the desktop asked for an app id: global shortcuts work when Lily is started \
             from its desktop entry, not from a terminal ({message})"
        );
    } else {
        log::info!("the desktop refused the shortcuts: {message}");
    }
}

/// The `Activated` signals of the portal, as a stream.
///
/// The signal's object path is the portal's own object: the session it belongs
/// to is the first argument, so the session is checked when the message is
/// read rather than in the match rule.
async fn activated_stream(conn: &zbus::Connection) -> zbus::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(INTERFACE)?
        .member("Activated")?
        .path(OBJECT)?
        .build();
    Ok(MessageStream::for_match_rule(rule, conn, Some(32)).await?)
}

/// A handle token no earlier request used, so request paths never collide.
fn next_token() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static TOKENS: AtomicU32 = AtomicU32::new(0);
    format!("lily_shortcuts_{}", TOKENS.fetch_add(1, Ordering::Relaxed))
}

/// Subscribes to a request's `Response` before the request is made, so a fast
/// answer is never missed.
async fn response_stream(
    conn: &zbus::Connection,
    token: &str,
) -> zbus::Result<MessageStream> {
    let sender = conn.unique_name().map(|n| n.to_string()).unwrap_or_default();
    let sender = sender.trim_start_matches(':').replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(REQUEST_INTERFACE)?
        .member("Response")?
        .path(path.as_str())?
        .build();
    MessageStream::for_match_rule(rule, conn, Some(4)).await
}

/// Reads a request's `Response` signal: its result dictionary, or the portal's
/// refusal.
async fn await_response(
    responses: &mut MessageStream,
    method: &str,
) -> zbus::Result<HashMap<String, OwnedValue>> {
    let signal = responses
        .next()
        .await
        .ok_or_else(|| zbus::Error::Failure(format!("the portal closed the {method} request")))??
        ;
    let (code, results): (u32, HashMap<String, OwnedValue>) = signal.body().deserialize()?;
    if code != 0 {
        return Err(zbus::Error::Failure(format!(
            "the portal answered {code} to {method}"
        )));
    }
    Ok(results)
}

/// Creates the session and returns its object path.
async fn new_session(conn: &zbus::Connection) -> zbus::Result<String> {
    let token = next_token();
    let mut responses = response_stream(conn, &token).await?;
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
    )
    .await?;
    let results = await_response(&mut responses, "CreateSession").await?;
    results
        .get("session_handle")
        .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
        .ok_or_else(|| zbus::Error::Failure("no session handle in the portal's answer".into()))
}

/// Binds the shortcuts to the session; returns the ids the desktop took.
async fn bind_shortcuts(
    conn: &zbus::Connection,
    session: &str,
    shortcuts: &[(String, String, String)],
) -> zbus::Result<Vec<String>> {
    let token = next_token();
    let mut responses = response_stream(conn, &token).await?;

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
    let session = ObjectPath::try_from(session)?;
    conn.call_method(
        Some(DESTINATION),
        OBJECT,
        Some(INTERFACE),
        "BindShortcuts",
        &(&session, entries, "", options),
    )
    .await?;
    let results = await_response(&mut responses, "BindShortcuts").await?;
    let bound: Vec<(String, HashMap<String, OwnedValue>)> = results
        .get("shortcuts")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<(String, HashMap<String, OwnedValue>)>::try_from(v).ok())
        .unwrap_or_default();
    Ok(bound.into_iter().map(|(id, _)| id).collect())
}

/// The action an `Activated` message stands for, if its id is one this app
/// asked for and still holds.
fn action_from(message: &zbus::Message, session: &str) -> Option<Action> {
    let (fired, id, _timestamp, _options): (
        OwnedObjectPath,
        String,
        u64,
        HashMap<String, OwnedValue>,
    ) = message.body().deserialize().ok()?;
    if fired.as_str() != session {
        return None;
    }
    let held = BOUND
        .lock()
        .ok()
        .is_some_and(|bound| bound.as_ref().is_some_and(|ids| ids.contains(&id)));
    log::debug!("portal shortcut {id} activated (held: {held})");
    if held { action_for(&id) } else { None }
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
