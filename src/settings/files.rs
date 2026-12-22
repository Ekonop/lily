//! The data folder, and the writes that keep its files whole: each goes to
//! a temporary file renamed into place, and saves made off the UI thread are
//! numbered so a late one can't overwrite a newer.

use std::{
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::{Serialize, de::DeserializeOwned};

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Where the app folders sit: `%APPDATA%` on Windows, and the XDG data
/// directory everywhere else, so settings and caches outlive a reboot.
fn app_data() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata);
    }
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(xdg);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(home).join(".local/share");
    }
    std::env::temp_dir()
}

const DIR: &str = if cfg!(debug_assertions) {
    "Lily-dev"
} else {
    "Lily"
};

/// `%APPDATA%\Lily`, where settings and caches live.
pub fn data_dir() -> PathBuf {
    DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| app_data().join(DIR))
}

/// Moves the folder of the versions named ytm-native to `%APPDATA%\Lily`,
/// and off Windows carries a folder left in the temp directory to the XDG
/// data directory. Run once from `main` while holding the single-instance
/// lock, so no other copy has files open; should the move fail, the old
/// folder stays in use.
pub fn move_data_dir() {
    let new = app_data().join(DIR);
    let settled = if cfg!(debug_assertions) {
        new
    } else {
        moved_data_dir(app_data().join("ytm-native"), new)
    };
    #[cfg(not(windows))]
    let settled = moved_data_dir(std::env::temp_dir().join(DIR), settled);
    let _ = DATA_DIR.set(settled);
}

/// The folder `move_data_dir` settled on, handed to a helper process.
pub fn set_data_dir(dir: PathBuf) {
    let _ = DATA_DIR.set(dir);
}

fn old_in_use(old: &Path, new: &Path) -> bool {
    // Only a Lily folder holding nothing past a stamp gives way to the old one.
    old.exists()
        && match std::fs::read_dir(new) {
            Ok(mut entries) => {
                entries.all(|e| e.is_ok_and(|e| e.file_name() == crate::platform::jump_list::STAMP))
            }
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
}

fn moved_data_dir(old: PathBuf, new: PathBuf) -> PathBuf {
    if !old_in_use(&old, &new) {
        return new;
    }
    // An older jump-list helper could leave a Lily folder holding only its stamp.
    let _ = std::fs::remove_file(new.join(crate::platform::jump_list::STAMP));
    if new.exists() && std::fs::remove_dir(&new).is_err() {
        return old;
    }
    match move_tree(&old, &new) {
        Ok(()) => new,
        Err(e) => {
            log::warn!("could not move {} to {}: {e}", old.display(), new.display());
            old
        }
    }
}

/// Moves a folder, copying across filesystems: the old folder was off Windows
/// the temp directory, and a rename out of `tmpfs` onto the home disk fails
/// with `EXDEV`. A copy that fails part way is removed again, so the old
/// folder stays the one in use.
fn move_tree(old: &Path, new: &Path) -> io::Result<()> {
    match std::fs::rename(old, new) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_dir(old, new)?;
            std::fs::remove_dir_all(old)
        }
        Err(e) => Err(e),
    }
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    let copied = (|| {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let source = entry.path();
            let target = to.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                copy_dir(&source, &target)?;
            } else if kind.is_symlink() {
                let link = std::fs::read_link(&source)?;
                #[cfg(unix)]
                std::os::unix::fs::symlink(link, &target)?;
                #[cfg(windows)]
                if std::os::windows::fs::symlink_dir(&link, &target).is_err() {
                    std::os::windows::fs::symlink_file(&link, &target)?;
                }
            } else {
                std::fs::copy(&source, &target)?;
            }
        }
        Ok(())
    })();
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(to);
    }
    copied
}

/// Renames a temporary file over `path`, so a failed write leaves the old file
/// whole. Not flushed to disk (bar settings.json), as most saves run on the UI
/// thread. A temporary file per write, as any worker may save.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_parts(path, |file| io::Write::write_all(file, bytes))
}

/// `write_atomic` for bytes `write` puts in the file in parts, as a stream's
/// blocks, which are then never joined in memory.
pub fn write_atomic_parts(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let partial = partial(path, "tmp");
    // The file is closed by then, as Windows renames no open file.
    let result = File::create(&partial)
        .and_then(|mut file| write(&mut file))
        .and_then(|()| std::fs::rename(&partial, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

// Builds a unique temp path next to `path` tagged with PID so other processes can't collide.
pub fn partial(path: &Path, extension: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}-{n}.{extension}", std::process::id()))
}

// Tells I/O failures apart from oversized or corrupt JSON so healthy files aren't moved aside.
#[derive(Debug)]
pub enum ReadJsonError {
    Io(io::Error),
    TooLarge,
    Invalid,
}

/// Reads a file the next save must never wipe blind: `None` when missing, a
/// corrupt one renamed aside first, and an `Err` when it can't be read or moved.
pub(crate) fn read_or_set_aside<T: DeserializeOwned>(
    path: &Path,
    max: u64,
    what: &str,
) -> io::Result<Option<T>> {
    match try_read_json_within(path, max) {
        Ok(value) => return Ok(Some(value)),
        Err(ReadJsonError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(ReadJsonError::Io(e)) => return Err(e),
        Err(ReadJsonError::TooLarge | ReadJsonError::Invalid) => {}
    }
    // Named by the time, numbered past any taken, as rename replaces a file.
    let secs =
        (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)).map_or(0, |t| t.as_secs());
    let mut aside = path.with_extension(format!("unreadable-{secs}.json"));
    for n in 1.. {
        if !aside.exists() {
            break;
        }
        aside = path.with_extension(format!("unreadable-{secs}-{n}.json"));
    }
    std::fs::rename(path, aside)?;
    log::warn!("{what} wouldn't read, so it was set aside");
    Ok(None)
}

/// Keeps saves off a file a load found but couldn't read, so defaults never
/// go over it.
pub(crate) struct SaveHold {
    held: AtomicBool,
    warned: AtomicBool,
}

impl SaveHold {
    pub(crate) const fn new() -> Self {
        Self {
            held: AtomicBool::new(false),
            warned: AtomicBool::new(false),
        }
    }

    pub(crate) fn set(&self, held: bool) {
        self.warned.store(false, Ordering::Relaxed);
        self.held.store(held, Ordering::Release);
    }

    pub(crate) fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }

    /// Whether a save may go over `path`, read as the load read it: one gone
    /// or set aside lifts the hold, but one that reads now still wasn't loaded.
    pub(crate) fn allows<T: DeserializeOwned>(&self, path: &Path, max: u64, what: &str) -> bool {
        if !self.held.load(Ordering::Acquire) {
            return true;
        }
        if let Ok(None) = read_or_set_aside::<T>(path, max, what) {
            self.held.store(false, Ordering::Release);
            return true;
        }
        if !self.warned.swap(true, Ordering::Relaxed) {
            log::warn!("{what} wasn't loaded, so nothing is saved over it until Lily restarts");
        }
        false
    }
}

fn save_in_dir(path: &Path, value: &impl Serialize, what: &str) -> bool {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        log::warn!("could not save {what}: {e}");
        return false;
    }
    save_json(path, value, what)
}

/// One JSON file's load hold, save order and size cap.
pub(super) struct Store<'a> {
    hold: &'a SaveHold,
    saves: &'a Saves,
    max: u64,
    file_name: &'static str,
    what: &'static str,
}

impl<'a> Store<'a> {
    pub(super) const fn new(
        hold: &'a SaveHold,
        saves: &'a Saves,
        max: u64,
        file_name: &'static str,
        what: &'static str,
    ) -> Self {
        Self {
            hold,
            saves,
            max,
            file_name,
            what,
        }
    }

    pub(super) fn load<T: DeserializeOwned + Default>(&self, path: &Path) -> T {
        let read: io::Result<Option<T>> = read_or_set_aside(path, self.max, self.file_name);
        self.hold.set(read.is_err());
        read.unwrap_or_else(|e| {
            log::warn!(
                "{} could not be read ({e}); not saving over it",
                self.file_name
            );
            None
        })
        .unwrap_or_default()
    }

    pub(super) fn save<T: Serialize + DeserializeOwned>(
        &self,
        ticket: u64,
        path: &Path,
        value: &T,
    ) -> bool {
        self.saves.save_with(ticket, || {
            self.hold.allows::<T>(path, self.max, self.file_name)
                && save_in_dir(path, value, self.what)
        })
    }

    pub(super) fn save_restored<T: Serialize>(&self, ticket: u64, path: &Path, value: &T) -> bool {
        save_restored_with(self.hold, self.saves, ticket, || {
            save_in_dir(path, value, self.what)
        })
    }
}

/// Writes a restore the user confirmed over whatever is there, lifting the
/// load's hold only once it's written.
pub(super) fn save_restored_with(
    hold: &SaveHold,
    saves: &Saves,
    ticket: u64,
    write: impl FnOnce() -> bool,
) -> bool {
    saves.save_with(ticket, || {
        let saved = write();
        if saved {
            hold.set(false);
        }
        saved
    })
}

// Reads bounded bytes (transparently inflating gzip and stripping UTF-8 BOM) and parses via `from_slice`.
pub fn try_read_json_within<T: DeserializeOwned>(
    path: &Path,
    max: u64,
) -> Result<T, ReadJsonError> {
    let file = File::open(path).map_err(ReadJsonError::Io)?;
    let len = file.metadata().map_err(ReadJsonError::Io)?.len();
    if len > max {
        return Err(ReadJsonError::TooLarge);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(ReadJsonError::Io)?;
    if bytes.len() as u64 > max {
        return Err(ReadJsonError::TooLarge);
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        let mut inflated = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .take(max.saturating_add(1))
            .read_to_end(&mut inflated)
            .map_err(|_| ReadJsonError::Invalid)?;
        if inflated.len() as u64 > max {
            return Err(ReadJsonError::TooLarge);
        }
        bytes = inflated;
    }
    let slice = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    serde_json::from_slice(slice).map_err(|_| ReadJsonError::Invalid)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    try_read_json_within(path, u64::MAX).ok()
}

// Same as `read_json`, returning `None` for files larger than `max` bytes.
pub(crate) fn read_json_within<T: DeserializeOwned>(path: &Path, max: u64) -> Option<T> {
    try_read_json_within(path, max).ok()
}

// Serde writes one punctuation mark, name or string fragment at a time.
// Batch those calls before deflate, without building a second copy of the JSON.
pub(super) fn gzip_json<W: Write, T: Serialize + ?Sized>(out: W, value: &T) -> io::Result<W> {
    let encoder = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
    let mut input = BufWriter::new(encoder);
    serde_json::to_writer(&mut input, value).map_err(io::Error::other)?;
    // into_inner drains the buffer without asking deflate for a sync flush.
    input.into_inner().map_err(|e| e.into_error())?.finish()
}

// Writes compact gzip-compressed JSON atomically via a buffered temp file.
pub(crate) fn try_write_json_gz<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic_parts(path, |file| gzip_json(BufWriter::new(file), value)?.flush())
}

/// Small lists stay plain JSON; bigger ones go gzipped, as their field names
/// and artwork hosts repeat. Position-only updates never reach the gzip.
pub(super) fn save_track_list(
    path: &Path,
    value: &impl Serialize,
    tracks: usize,
    what: &str,
) -> bool {
    if tracks < 32 {
        return save_json(path, value, what);
    }
    let written = try_write_json_gz(path, value);
    if let Err(e) = &written {
        log::warn!("could not save {what}: {e}");
    }
    written.is_ok()
}

pub(super) fn try_write_json<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    pretty: bool,
) -> io::Result<()> {
    write_atomic_parts(path, |file| {
        let mut writer = BufWriter::new(file);
        let written = if pretty {
            serde_json::to_writer_pretty(&mut writer, value)
        } else {
            serde_json::to_writer(&mut writer, value)
        };
        written.map_err(io::Error::other)?;
        writer.flush()?;
        // Pretty is only settings.json: tiny, and a power cut mustn't leave it zero-filled.
        if pretty {
            writer.get_ref().sync_all()?;
        }
        Ok(())
    })
}

// Writes compact JSON atomically via a buffered temp file and logs a warning if it fails.
pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T, what: &str) -> bool {
    let written = try_write_json(path, value, false);
    if let Err(e) = &written {
        log::warn!("could not save {what}: {e}");
    }
    written.is_ok()
}

// Writes pretty JSON atomically, flushed to disk first, and logs a warning if it fails.
pub fn write_json_pretty<T: Serialize + ?Sized>(path: &Path, value: &T, what: &str) -> bool {
    let written = try_write_json(path, value, true);
    if let Err(e) = &written {
        log::warn!("could not save {what}: {e}");
    }
    written.is_ok()
}

/// Returns whether it was saved; `what` names it in the warning.
pub(crate) fn save_json(path: &Path, value: &impl Serialize, what: &str) -> bool {
    write_json(path, value, what)
}

/// Deletes through `remove` the files in `dir` that `counts` takes, first any
/// last changed over `max_age` ago, then the oldest until the rest fit
/// `budget`; one `remove` keeps, returning false, still counts toward it.
pub fn prune(
    dir: &Path,
    budget: u64,
    max_age: Option<Duration>,
    remove: impl Fn(&Path) -> bool,
    counts: impl Fn(&Path) -> bool,
) {
    let _ = prune_total(dir, budget, max_age, remove, counts);
}

/// Like `prune`, returning the total byte size of the remaining counted files.
pub(super) fn prune_total(
    dir: &Path,
    budget: u64,
    max_age: Option<Duration>,
    remove: impl Fn(&Path) -> bool,
    counts: impl Fn(&Path) -> bool,
) -> u64 {
    let mut files: Vec<_> = scan(dir, counts).collect();
    files.sort_unstable_by_key(|(modified, ..)| *modified);
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    let now = SystemTime::now();
    for (modified, size, path) in files {
        let old =
            max_age.is_some_and(|max| now.duration_since(modified).is_ok_and(|age| age > max));
        if !old && total <= budget {
            // Sorted oldest first, so none after is old either.
            break;
        }
        if remove(&path) {
            total -= size;
        }
    }
    total
}

/// Deletes all but the newest `max` files in `dir` that `counts` takes,
/// returning whether every excess file was removed.
pub fn prune_count(dir: &Path, max: usize, counts: impl Fn(&Path) -> bool) -> bool {
    let mut files: Vec<_> = scan(dir, counts).collect();
    let Some(excess) = files.len().checked_sub(max).filter(|&n| n > 0) else {
        return true;
    };
    files.select_nth_unstable_by_key(excess - 1, |(modified, ..)| *modified);
    let mut all_removed = true;
    for (.., path) in &files[..excess] {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != io::ErrorKind::NotFound
        {
            all_removed = false;
        }
    }
    all_removed
}

/// The bytes the files in `dir` that `counts` takes hold. Blocking.
pub fn size(dir: &Path, counts: impl Fn(&Path) -> bool) -> u64 {
    scan(dir, counts).map(|(_, size, _)| size).sum()
}

fn scan(
    dir: &Path,
    counts: impl Fn(&Path) -> bool,
) -> impl Iterator<Item = (SystemTime, u64, PathBuf)> {
    let entries = std::fs::read_dir(dir).into_iter().flatten();
    entries.filter_map(move |e| {
        let e = e.ok()?;
        // Skip directories and reparse points so prunes never follow links or count folders.
        if !e.file_type().is_ok_and(|t| t.is_file()) {
            return None;
        }
        let path = e.path();
        if !counts(&path) {
            return None;
        }
        let meta = e.metadata().ok()?;
        Some((meta.modified().ok()?, meta.len(), path))
    })
}

/// Marks a kept file as just used, for the prune's order; false when there
/// is none.
pub fn touch(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Attributes only, which a decoder's open of the same file shares.
        return std::fs::File::options()
            .access_mode(windows_sys::Win32::Storage::FileSystem::FILE_WRITE_ATTRIBUTES)
            .open(path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .is_ok();
    }
    // Unix sets the times on an open handle, which an owner may do on a file
    // it opened only for reading.
    #[cfg(not(windows))]
    {
        std::fs::File::open(path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .is_ok()
    }
}

/// Numbers one file's saves, which run off the UI thread and can finish
/// out of order, so an older one finishing late can't overwrite a newer.
pub struct Saves {
    issued: AtomicU64,
    written: Mutex<u64>,
}

impl Saves {
    pub(crate) const fn new() -> Self {
        Self {
            issued: AtomicU64::new(0),
            written: Mutex::new(0),
        }
    }

    /// Taken on the UI thread, in the order the saves are asked for.
    pub fn ticket(&self) -> u64 {
        self.issued.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Saves `value` unless a later ticket's save has been written, which
    /// counts as saved. Returns whether it was saved.
    pub(crate) fn save(
        &self,
        ticket: u64,
        path: &Path,
        value: &impl Serialize,
        what: &str,
    ) -> bool {
        self.save_with(ticket, || save_json(path, value, what))
    }

    /// `save` with its own write, which returns whether it wrote.
    pub(crate) fn save_with(&self, ticket: u64, write: impl FnOnce() -> bool) -> bool {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if ticket < *written {
            return true;
        }
        let saved = write();
        if saved {
            *written = ticket;
        }
        saved
    }
}

pub static SETTINGS_SAVES: Saves = Saves::new();
pub static SESSION_SAVES: Saves = Saves::new();
pub static HISTORY_SAVES: Saves = Saves::new();
pub static LYRICS_PICKS_SAVES: Saves = Saves::new();
pub static EPISODES_SAVES: Saves = Saves::new();
pub static LOCAL_MATCHES_SAVES: Saves = Saves::new();
pub static SEGMENTS_SAVES: Saves = Saves::new();
pub static AUTOMIX_SAVES: Saves = Saves::new();
pub static LOCAL_LIBRARY_SAVES: Saves = Saves::new();
pub static VERSIONS_SAVES: Saves = Saves::new();
pub static SONG_VERSIONS_SAVES: Saves = Saves::new();
pub static LIBRARY_ARTISTS_SAVES: Saves = Saves::new();
pub static LOCALE_SAVES: Saves = Saves::new();
pub static SCROBBLES_SAVES: Saves = Saves::new();
pub static LISTENS_SAVES: Saves = Saves::new();

pub const MAX_ETAG_BYTES: usize = 4096;

/// Rejects control chars and oversized values so an ETag never injects HTTP headers.
pub fn etag_is_valid(etag: &str) -> bool {
    !etag.is_empty()
        && etag.len() <= MAX_ETAG_BYTES
        && !etag.bytes().any(|b| (b < 0x20 && b != 0x09) || b == 0x7F)
}

fn etag_sidecar_path(path: &Path) -> Option<PathBuf> {
    let mut name = path.file_name()?.to_os_string();
    name.push(".etag");
    Some(path.with_file_name(name))
}

/// Reads the cached HTTP ETag sidecar for `path`, if present and valid.
pub fn read_etag(path: &Path) -> Option<String> {
    let sidecar = etag_sidecar_path(path)?;
    let mut bytes = Vec::new();
    std::fs::File::open(&sidecar)
        .ok()?
        .take(MAX_ETAG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let etag = String::from_utf8(bytes).ok()?;
    etag_is_valid(&etag).then_some(etag)
}

/// Saves a valid HTTP ETag sidecar for `path`, or removes any stale sidecar on `None`.
pub fn write_etag(path: &Path, etag: Option<&str>) {
    let Some(sidecar) = etag_sidecar_path(path) else {
        return;
    };
    if let Some(tag) = etag.filter(|e| etag_is_valid(e)) {
        if let Err(e) = write_atomic(&sidecar, tag.as_bytes()) {
            log::warn!("could not save etag for {}: {e}", path.display());
        }
    } else {
        let _ = std::fs::remove_file(sidecar);
    }
}

/// Older versions kept a second copy of the session cookie for Premium,
/// which would go stale now that the cookie is renewed.
pub fn remove_old_cookie() {
    let dir = data_dir();
    let _ = std::fs::remove_file(dir.join("cookie.bin"));
    let _ = std::fs::remove_file(dir.join("cookie"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_settingless_new_folder_still_gets_the_old_one_moved_in() {
        let root = std::env::temp_dir().join(format!("lily-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (old, new) = (root.join("ytm-native"), root.join("Lily"));
        assert!(!old_in_use(&old, &new), "neither there yet");
        std::fs::create_dir_all(&old).unwrap();
        assert!(old_in_use(&old, &new));
        std::fs::write(old.join("settings.json"), b"{}").unwrap();
        // Lily data without settings.json (one set aside) keeps Lily, every launch.
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("history.json"), b"[]").unwrap();
        assert_eq!(moved_data_dir(old.clone(), new.clone()), new);
        assert_eq!(moved_data_dir(old.clone(), new.clone()), new);
        assert!(
            old.join("settings.json").exists(),
            "the old folder is left be"
        );
        std::fs::remove_file(new.join("history.json")).unwrap();
        // A lone stamp from an older helper counts as empty.
        std::fs::write(new.join(crate::platform::jump_list::STAMP), b"").unwrap();
        assert_eq!(moved_data_dir(old.clone(), new.clone()), new);
        assert!(new.join("settings.json").exists() && !old.exists());
        assert!(!old_in_use(&old, &new));
        assert_eq!(moved_data_dir(old, new.clone()), new);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn set_asides_never_replace_each_other() {
        let dir = std::env::temp_dir().join(format!("lily-aside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("locals.json");
        for _ in 0..3 {
            std::fs::write(&path, b"{").unwrap();
            assert!(matches!(
                read_or_set_aside::<u8>(&path, 64, "a test"),
                Ok(None)
            ));
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn a_hold_lifts_only_once_the_file_is_gone() {
        let dir = std::env::temp_dir().join(format!("lily-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // A folder in its place opens with an error other than NotFound.
        let path = dir.join("settings.json");
        std::fs::create_dir_all(&path).unwrap();
        let hold = SaveHold::new();
        assert!(!hold.is_held());
        hold.set(true);
        assert!(hold.is_held());
        assert!(!hold.allows::<u8>(&path, 64, "a test"));
        assert!(hold.is_held());
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, b"1").unwrap();
        assert!(
            !hold.allows::<u8>(&path, 64, "a test"),
            "it reads, unloaded"
        );
        assert!(hold.is_held());
        std::fs::remove_file(&path).unwrap();
        assert!(hold.allows::<u8>(&path, 64, "a test"));
        assert!(!hold.is_held());
        assert!(hold.allows::<u8>(&path, 64, "a test"), "lifted for good");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn store_blocks_saves_while_held_until_save_restored_lifts_it() {
        let dir = std::env::temp_dir().join(format!("lily-store-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("store.json");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("block"), b"1").unwrap();
        let hold = SaveHold::new();
        let saves = Saves::new();
        let store = Store::new(&hold, &saves, 1024, "store.json", "test store");

        assert_eq!(store.load::<u32>(&path), 0);
        assert!(hold.is_held());

        // a failed restore leaves the load hold in place
        assert!(!store.save_restored(saves.ticket(), &path, &42u32));
        assert!(hold.is_held());

        // replace the directory with a readable file that was never loaded
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::write(&path, b"7").unwrap();
        let stale = saves.ticket();
        assert!(!store.save(saves.ticket(), &path, &99u32));
        assert!(hold.is_held());
        assert_eq!(read_json::<u32>(&path), Some(7));

        assert!(store.save_restored(saves.ticket(), &path, &42u32));
        assert!(!hold.is_held());
        assert_eq!(read_json::<u32>(&path), Some(42));

        // an older ticket arriving after restore cannot overwrite the restored file
        assert!(store.save(stale, &path, &1u32));
        assert_eq!(read_json::<u32>(&path), Some(42));

        assert!(store.save(saves.ticket(), &path, &100u32));
        assert_eq!(read_json::<u32>(&path), Some(100));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_late_older_save_does_not_overwrite_a_newer_one() {
        let saves = Saves::new();
        let path = std::env::temp_dir().join(format!("ytm-saves-{}.json", std::process::id()));
        let (older, newer) = (saves.ticket(), saves.ticket());
        assert!(saves.save(newer, &path, &"newer", "a test"));
        assert!(saves.save(older, &path, &"older", "a test"));
        assert_eq!(read_json::<String>(&path).as_deref(), Some("newer"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn replaces_files_whole() {
        let dir = std::env::temp_dir().join(format!("ytm-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.json");
        write_atomic(&path, b"[1]").unwrap();
        write_atomic(&path, b"[1,2]").unwrap();
        assert_eq!(read_json::<Vec<u8>>(&path), Some(vec![1, 2]));
        assert_eq!(read_json_within::<Vec<u8>>(&path, 5), Some(vec![1, 2]));
        assert_eq!(read_json_within::<Vec<u8>>(&path, 4), None, "too large");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "the partial files are renamed into place"
        );
        assert_eq!(read_json::<Vec<u8>>(&dir.join("missing.json")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn transparently_reads_gzip_and_caps_inflated_size() {
        let dir = std::env::temp_dir().join(format!("lily-gz-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("data.json");

        let payload = vec!["hello world".to_owned(); 50];
        try_write_json_gz(&path, &payload).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(&[0x1F, 0x8B]), "written as gzip");
        assert_eq!(read_json::<Vec<String>>(&path), Some(payload.clone()));
        assert_eq!(read_json_within::<Vec<String>>(&path, 4096), Some(payload));
        // Compressed size is small (~80 B), but inflated JSON exceeds 128 B.
        assert!(matches!(
            try_read_json_within::<Vec<String>>(&path, 128),
            Err(ReadJsonError::TooLarge)
        ));

        // Corrupt gzip header yields Invalid, not Io.
        std::fs::write(&path, [0x1F, 0x8B, 0x08, 0xFF, 0x00]).unwrap();
        assert!(matches!(
            try_read_json_within::<Vec<String>>(&path, 4096),
            Err(ReadJsonError::Invalid)
        ));

        // UTF-8 BOM on plain JSON still reads cleanly.
        std::fs::write(&path, b"\xEF\xBB\xBF[1,2,3]").unwrap();
        assert_eq!(read_json::<Vec<u8>>(&path), Some(vec![1, 2, 3]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_count_skips_directories_removes_oldest_and_reports_locked_victims() {
        use std::time::UNIX_EPOCH;

        let dir = std::env::temp_dir().join(format!("lily-prune-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder.json")).unwrap();

        let make = |name: &str, secs: u64| {
            let p = dir.join(name);
            std::fs::write(&p, b"x").unwrap();
            let file = std::fs::File::options().write(true).open(&p).unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
            p
        };
        let f1 = make("1.json", 1_700_000_010);
        let f2 = make("2.json", 1_700_000_020);
        let f3 = make("3.json", 1_700_000_030);
        let f4 = make("4.json", 1_700_000_040);
        let is_json = |p: &Path| p.extension().is_some_and(|e| e == "json");

        assert_eq!(scan(&dir, is_json).count(), 4, "directories are skipped");

        // One over the cap, so only the oldest goes.
        assert!(prune_count(&dir, 3, is_json));
        assert!(!f1.exists());
        assert!(f2.exists() && f3.exists() && f4.exists());
        assert!(dir.join("folder.json").is_dir());

        // Windows refuses to delete a file another handle holds open, so this
        // checks the prune moves on to the next victim; Unix unlinks it and
        // has nothing to move on from.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&f2)
                .unwrap();
            assert!(!prune_count(&dir, 1, is_json));
            assert!(f2.exists(), "locked victim stayed");
            assert!(!f3.exists(), "unlocked victim still deleted");
            assert!(f4.exists(), "newest kept");
            drop(lock);
        }
        assert!(prune_count(&dir, 1, is_json));
        assert!(!f2.exists() && f4.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
