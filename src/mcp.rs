//! A local MCP server for Lily: any agent can list and search songs, ask
//! Lily to play one, pause, skip and queue songs by calling these tools.
//!
//! `lily --mcp` speaks the Model Context Protocol over stdio and forwards
//! every tool call to the running app through a Unix socket in
//! `$XDG_RUNTIME_DIR` (or the data folder), so no extra service is needed:
//! add `lily --mcp` to an agent as a stdio MCP server.

use std::{
    collections::VecDeque,
    io::{BufRead, Write},
    path::PathBuf,
    sync::{LazyLock, Mutex, OnceLock},
    time::Duration,
};

use serde_json::{Value, json};

use crate::app::App;

/// A tool call waiting for the UI thread.
pub struct Request {
    pub tool: String,
    pub args: Value,
}

pub struct Reply {
    pub ok: bool,
    pub text: String,
}

impl Reply {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            ok: true,
            text: text.into(),
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
        }
    }
}

type Pending = (Request, tokio::sync::oneshot::Sender<Reply>);
type ReplySender = tokio::sync::oneshot::Sender<Reply>;

static QUEUE: LazyLock<Mutex<VecDeque<Pending>>> = LazyLock::new(Default::default);
static LISTENING: OnceLock<()> = OnceLock::new();

/// The socket the app listens on and `--mcp` asks it through.
pub fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(crate::settings::data_dir)
        .join("lily-mcp.sock")
}

/// A tool call for the UI thread to run, if one is waiting.
pub fn next_request() -> Option<Pending> {
    QUEUE.lock().ok()?.pop_front()
}

/// Starts the Unix socket listener once, on the app's Tokio runtime. Every
/// call is queued for the UI thread, which answers it.
pub fn start_listener() {
    if LISTENING.set(()).is_err() {
        return;
    }
    let Some(rt) = crate::http::runtime() else {
        return;
    };
    rt.spawn(async {
        let path = socket_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(&path);
        let listener = match tokio::net::UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(e) => {
                log::warn!("could not open the MCP socket {}: {e}", path.display());
                return;
            }
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        log::info!("MCP listening on {}", path.display());
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let response = answer(&line).await;
                    let mut response = response;
                    response.push('\n');
                    if write.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

async fn answer(line: &str) -> String {
    let parsed: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(e) => {
            return serde_json::to_string(&json!({"ok": false, "error": format!("bad request: {e}")}))
                .unwrap_or_default();
        }
    };
    let tool = parsed
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let args = parsed.get("args").cloned().unwrap_or(Value::Null);
    let (tx, rx) = tokio::sync::oneshot::channel::<Reply>();
    if let Ok(mut queue) = QUEUE.lock() {
        queue.push_back((Request { tool, args }, tx));
    }
    let reply = match tokio::time::timeout(Duration::from_secs(45), rx).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(_)) => Reply::err("Lily dropped the request"),
        Err(_) => Reply::err("Lily did not answer in time"),
    };
    serde_json::to_string(&json!({"ok": reply.ok, "text": reply.text})).unwrap_or_default()
}

/// Runs the MCP server over stdio, for an agent that started `lily --mcp`.
pub fn serve_stdio() -> i32 {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Notifications have no id and get no answer.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let response = match method {
            "initialize" => result(
                id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "Lily", "version": env!("CARGO_PKG_VERSION")}
                }),
            ),
            "ping" => result(id, json!({})),
            "tools/list" => result(id, json!({"tools": tools()})),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                result(id, call_tool(name, &args))
            }
            other => error(id, -32601, &format!("unknown method {other}")),
        };
        if writeln!(stdout, "{response}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
    0
}

/// Sends one tool call to the running app and returns its answer.
fn call_tool(name: &str, args: &Value) -> Value {
    use std::io::{BufReader, Write};
    let text = |reply: Result<Reply, String>| match reply {
        Ok(reply) => json!({
            "content": [{"type": "text", "text": reply.text}],
            "isError": !reply.ok
        }),
        Err(error) => json!({
            "content": [{"type": "text", "text": error}],
            "isError": true
        }),
    };
    let answer = (|| -> Result<Reply, String> {
        let mut stream = std::os::unix::net::UnixStream::connect(socket_path())
            .map_err(|_| "Lily isn't running, or its MCP bridge isn't up yet".to_owned())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .ok();
        let request = serde_json::to_string(&json!({"tool": name, "args": args}))
            .map_err(|e| e.to_string())?;
        writeln!(stream, "{request}").map_err(|e| e.to_string())?;
        stream.flush().ok();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).map_err(|e| e.to_string())?;
        let value: Value =
            serde_json::from_str(&line).map_err(|e| format!("Lily sent an unreadable answer: {e}"))?;
        let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok(Reply { ok, text })
    })();
    text(answer)
}

fn result(id: Value, result: Value) -> String {
    serde_json::to_string(&json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap_or_default()
}

fn error(id: Value, code: i64, message: &str) -> String {
    serde_json::to_string(
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
    .unwrap_or_default()
}

fn tools() -> Value {
    json!([
        {
            "name": "lily_status",
            "description": "What Lily is playing, whether it is playing or paused, how far it is, the volume and how many songs are queued.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "lily_search",
            "description": "Searches YouTube Music through Lily and lists the matching songs with their ids, artists and lengths.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Song or artist to search for"},
                    "limit": {"type": "integer", "description": "How many songs to list (default 5)"}
                },
                "required": ["query"]
            }
        },
        {
            "name": "lily_play",
            "description": "Plays a song in Lily at once: the top match for a description, a YouTube video id, or a song link.",
            "inputSchema": {
                "type": "object",
                "properties": {"query": {"type": "string", "description": "What to play: song name, artist, video id or link"}},
                "required": ["query"]
            }
        },
        {
            "name": "lily_queue",
            "description": "Adds the best match for a description (or a video id) to Lily's queue, or right after the current song when next is true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Song name, artist or video id to add"},
                    "next": {"type": "boolean", "description": "Play it right after the current song (default false)"}
                },
                "required": ["query"]
            }
        },
        {
            "name": "lily_pause",
            "description": "Pauses what Lily is playing.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "lily_resume",
            "description": "Resumes what Lily had paused.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "lily_next",
            "description": "Skips to the next song in Lily's queue.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "lily_previous",
            "description": "Goes back to the previous song in Lily's queue.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "lily_seek",
            "description": "Seeks within the current song to a position in seconds.",
            "inputSchema": {
                "type": "object",
                "properties": {"seconds": {"type": "number", "description": "Position in the song, in seconds"}},
                "required": ["seconds"]
            }
        },
        {
            "name": "lily_volume",
            "description": "Sets Lily's volume.",
            "inputSchema": {
                "type": "object",
                "properties": {"level": {"type": "number", "description": "Volume from 0 to 100"}},
                "required": ["level"]
            }
        }
    ])
}
