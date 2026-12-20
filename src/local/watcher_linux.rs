//! Watches the music folders for files added, removed, renamed or written
//! to, on a thread of its own, so Local files is scanned again as they
//! change.
//!
//! inotify watches one directory at a time, so every folder under a music
//! folder is watched, and a folder created later is watched as it appears.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};

use crate::local::roots;

/// A burst of changes, as an album copied in, is waited out this long...
const SETTLE: Duration = Duration::from_millis(500);
/// ...but no longer than this, so a folder written to all the time still shows.
const SETTLE_AT_MOST: Duration = Duration::from_secs(10);
/// How often a folder that couldn't be watched is tried again.
const RETRY_EVERY: Duration = Duration::from_secs(60);
/// Deep enough for any library, and a guard against a link loop.
const MAX_DEPTH: usize = 24;

/// Watches the folders for files added, removed, renamed or written to, until dropped.
pub struct Watcher(Arc<AtomicBool>);

impl Drop for Watcher {
    /// Not joined: the thread may be waiting on a sleeping share, and ends by
    /// itself once that answers or the next event arrives.
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs `changed` on a thread of its own once files in `folders` change, a
/// burst of changes at a time.
pub fn watch(folders: &[PathBuf], changed: impl Fn() + Send + 'static) -> Option<Watcher> {
    let roots = roots(folders);
    if roots.is_empty() {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let spawned = thread::Builder::new()
        .name("folder-watch".into())
        .stack_size(256 * 1024)
        .spawn(move || wait_for_changes(&stopping, &roots, changed));
    if let Err(e) = spawned {
        log::warn!("could not watch the music folders: {e}");
        return None;
    }
    Some(Watcher(stop))
}

/// What inotify reports, which is every change a rescan cares about.
fn mask() -> WatchMask {
    WatchMask::CREATE
        | WatchMask::DELETE
        | WatchMask::MODIFY
        | WatchMask::CLOSE_WRITE
        | WatchMask::MOVED_FROM
        | WatchMask::MOVED_TO
        | WatchMask::ATTRIB
        | WatchMask::DELETE_SELF
        | WatchMask::MOVE_SELF
}

fn wait_for_changes(stop: &AtomicBool, roots: &[PathBuf], changed: impl Fn()) {
    let mut inotify = match Inotify::init() {
        Ok(inotify) => inotify,
        Err(e) => {
            log::warn!("could not watch the music folders: {e}");
            return;
        }
    };
    let mut watched: HashMap<WatchDescriptor, PathBuf> = HashMap::new();
    // A folder that could not be watched, and when to try it again.
    let mut retry_at: Vec<(PathBuf, Instant)> = Vec::new();
    for root in roots {
        add_tree(&mut inotify, root, &mut watched, &mut retry_at);
    }
    if watched.is_empty() {
        log::warn!("none of the music folders could be watched");
        // Still waited on, so a share that comes back is picked up.
        retry_at.extend(roots.iter().map(|r| (r.clone(), Instant::now() + RETRY_EVERY)));
    }

    let mut buffer = [0u8; 16 * 1024];
    let mut settling: Option<(Instant, Instant)> = None;
    while !stop.load(Ordering::Relaxed) {
        let timeout = settling.map_or(Duration::from_millis(500), |(first, last)| {
            let due = last.min(first + SETTLE_AT_MOST);
            due.saturating_duration_since(Instant::now())
        });
        match inotify.read_events(&mut buffer) {
            Ok(events) => {
                let mut saw_change = false;
                for event in events {
                    saw_change = true;
                    // A folder was created inside a watched one: watch it too,
                    // or an album copied into a new folder would be missed.
                    if event.mask.contains(EventMask::CREATE)
                        && event.mask.contains(EventMask::ISDIR)
                        && let (Some(name), Some(dir)) =
                            (event.name, watched.get(&event.wd).cloned())
                    {
                        let created = dir.join(name);
                        add_tree(&mut inotify, &created, &mut watched, &mut retry_at);
                    }
                    if event.mask.intersects(
                        EventMask::MOVE_SELF | EventMask::DELETE_SELF | EventMask::IGNORED,
                    ) {
                        watched.remove(&event.wd);
                    }
                }
                if saw_change {
                    let now = Instant::now();
                    settling = Some(match settling {
                        Some((first, _)) => (first, now),
                        None => (now, now),
                    });
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => {
                log::debug!("the music folder watch failed: {e}");
                thread::sleep(Duration::from_millis(250));
            }
        }
        if let Some((first, last)) = settling
            && (last.elapsed() >= SETTLE || first.elapsed() >= SETTLE_AT_MOST || timeout.is_zero())
        {
            settling = None;
            changed();
        }
        // A folder that could not be watched, as a share that was asleep.
        if let Some(next) = retry_at.iter().map(|(_, at)| *at).min()
            && Instant::now() >= next
        {
            let pending = std::mem::take(&mut retry_at);
            for (path, at) in pending {
                if Instant::now() < at {
                    retry_at.push((path, at));
                    continue;
                }
                let before = watched.len();
                add_tree(&mut inotify, &path, &mut watched, &mut retry_at);
                if watched.len() == before {
                    retry_at.push((path, Instant::now() + RETRY_EVERY));
                }
            }
        }
    }
}

/// Watches `root` and every folder under it, collecting the ones it cannot.
fn add_tree(
    inotify: &mut Inotify,
    root: &Path,
    watched: &mut HashMap<WatchDescriptor, PathBuf>,
    retry_at: &mut Vec<(PathBuf, Instant)>,
) {
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = pending.pop() {
        match inotify.watches().add(&dir, mask()) {
            Ok(wd) => {
                watched.insert(wd, dir.clone());
            }
            Err(e) => {
                // A folder that is gone needs no watching; one that is asleep
                // is tried again later.
                if e.kind() != io::ErrorKind::NotFound {
                    log::debug!("could not watch {}: {e}", dir.display());
                    retry_at.push((dir.clone(), Instant::now() + RETRY_EVERY));
                }
                continue;
            }
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            // Links aren't followed, so a loop of them can't trap the walk.
            if kind.is_dir() {
                let path = entry.path();
                if !crate::platform::fs::hidden(&path) {
                    pending.push((path, depth + 1));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_file_says_a_folder_changed() {
        let dir = std::env::temp_dir().join(format!("lily-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let watcher = watch(&[dir.clone()], move || {
            let _ = tx.send(());
        })
        .expect("the folder is watched");
        // Enough for the watches to be added before the change.
        thread::sleep(Duration::from_millis(200));
        std::fs::write(dir.join("song.flac"), b"x").unwrap();
        let saw = rx.recv_timeout(Duration::from_secs(5));
        assert!(saw.is_ok(), "the change was reported");
        drop(watcher);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
