//! Keeps one copy of the app running; a second launch asks the first for its
//! window, handing it its arguments.

use std::{
    fs,
    io::{self, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
};

use crate::launch::{Command, MAX_LEN};

/// The name this copy listens on, under the session's runtime directory.
const SOCKET_NAME: &str = "lily-single-instance.sock";

/// The socket's path: `$XDG_RUNTIME_DIR` is per user and cleared at logout,
/// so a stale file never outlives the session that made it.
fn socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join(SOCKET_NAME)
}

/// Held for as long as this copy runs; dropping it removes the socket, so the
/// next launch binds afresh.
pub struct Guard {
    path: PathBuf,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Returns `None` if another instance is running, after handing it
/// `arguments` (`launch::arguments`) and asking for its window.
pub fn acquire(_window_class: &str, arguments: &str) -> Option<Guard> {
    acquire_at(&socket_path(), arguments)
}

fn acquire_at(path: &PathBuf, arguments: &str) -> Option<Guard> {
    if let Some(guard) = bind(path) {
        return Some(guard);
    }
    // A copy holds it: hand the arguments over and let that copy act.
    match UnixStream::connect(path) {
        Ok(mut stream) => {
            if !arguments.is_empty() && arguments.len() <= MAX_LEN {
                let _ = stream.write_all(arguments.as_bytes());
                let _ = stream.flush();
            }
            // Half-close, so the other copy reads the arguments as complete.
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
        Err(e) => {
            // The file is there but nothing listens: a copy that died hard.
            log::warn!("a stale single-instance socket was found: {e}");
            let _ = fs::remove_file(path);
            if let Some(guard) = bind(path) {
                return Some(guard);
            }
        }
    }
    None
}

/// Binds the socket and starts listening on it, or `None` when another copy
/// holds it.
fn bind(path: &PathBuf) -> Option<Guard> {
    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return None,
        Err(e) => {
            log::warn!("could not listen for a second launch: {e}");
            return None;
        }
    };
    let guard = Guard { path: path.clone() };
    std::thread::Builder::new()
        .name("lily-handover".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut arguments = String::new();
                let mut buf = [0u8; 512];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if arguments.len() + n > MAX_LEN {
                                break;
                            }
                            arguments.push_str(&String::from_utf8_lossy(&buf[..n]));
                        }
                        Err(_) => break,
                    }
                }
                match Command::parse(&arguments) {
                    Some(command) => crate::platform::tray::launch(command),
                    // No arguments, or none Lily knows: just come to the front.
                    None => crate::platform::tray::show_self(),
                }
            }
        })
        .ok()?;
    Some(guard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_instance_is_refused() {
        let path = std::env::temp_dir().join(format!("lily-single-test-{}", std::process::id()));
        let _ = fs::remove_file(&path);
        let first = acquire_at(&path, "");
        assert!(first.is_some(), "the first instance runs");
        assert!(acquire_at(&path, "--play").is_none(), "a second stops");
        drop(first);
        assert!(
            acquire_at(&path, "").is_some(),
            "a new copy runs once the first lets go"
        );
        let _ = fs::remove_file(&path);
    }
}
