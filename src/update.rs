//! Updates from GitHub releases: finds a newer version, downloads the
//! installer or the portable exe, checks it against the release's SHA-256
//! sums, and hands over to it once the app has closed.

use std::{
    fs,
    future::Future,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    http::{ConditionalReply, conditional_get},
    settings::{data_dir, read_json_within, save_json},
};

const LATEST: &str = "https://api.github.com/repos/Visxoz/lily/releases/latest";
/// GitHub's API and the hosts its release downloads redirect to.
const DOMAINS: &[&str] = &["api.github.com", "github.com", "githubusercontent.com"];
const SUMS: &str = "SHA256SUMS";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// Reuse cached release metadata for a day before revalidating with GitHub.
const CHECK_TTL_SECS: u64 = 24 * 60 * 60;
/// Reject timestamps more than an hour ahead of the current clock.
const CLOCK_SKEW_SECS: u64 = 3600;
/// Caps the release JSON response and its cached file on disk.
const RELEASE_LIMIT: usize = 1 << 20;
const MAX_CACHE_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Installed,
    Portable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<Asset>,
    /// The release notes, in Markdown.
    #[serde(default)]
    body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedRelease {
    etag: Option<String>,
    checked_at: u64,
    release: Option<Release>,
}

impl CachedRelease {
    fn is_fresh(&self, now: u64) -> bool {
        self.checked_at > 0
            && self.checked_at <= now.saturating_add(CLOCK_SKEW_SECS)
            && now.saturating_sub(self.checked_at) < CHECK_TTL_SECS
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    /// Its release notes, in Markdown.
    pub notes: String,
    kind: Kind,
    asset: Asset,
    sums: Asset,
}

impl Update {
    /// Whether it's an installer, which can wait in the data folder until quit.
    pub fn stages_quietly(&self) -> bool {
        self.kind == Kind::Installed
    }
}

/// A download that matched its checksum, and the hash it must still match.
#[derive(Debug, Clone)]
pub struct Staged {
    path: PathBuf,
    sha256: String,
}

impl Staged {
    /// Hashes the file again, deleting it on a mismatch.
    fn verified(&self) -> bool {
        let fine = file_sha256(&self.path).is_ok_and(|hash| hash == self.sha256);
        if !fine {
            let _ = fs::remove_file(&self.path);
        }
        fine
    }
}

/// What takes over once the app has closed, and the installer it runs, which
/// is checked again first.
struct Pending {
    command: Command,
    installer: Option<Staged>,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

// Owned short-lived client so rare update checks don't pin an idle pool forever.
fn client() -> reqwest::Client {
    crate::http::pooled(crate::http::proxied(reqwest::Client::builder()))
        // GitHub's API refuses requests without one.
        .user_agent(format!("Lily/{CURRENT}"))
        // Stall limits rather than a total one, so a slow link can still fetch the ~40 MB exe.
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(30))
        .redirect(crate::http::redirects(DOMAINS))
        .build()
        .expect("HTTP client builds")
}

/// An installed copy has Inno Setup's uninstaller beside it.
pub fn kind() -> Kind {
    static KIND: std::sync::OnceLock<Kind> = std::sync::OnceLock::new();
    *KIND.get_or_init(|| {
        let installed = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("unins000.exe")))
            .is_some_and(|uninstaller| uninstaller.exists());
        if installed {
            Kind::Installed
        } else {
            Kind::Portable
        }
    })
}

/// `x.y.z`, with or without a leading `v`; anything else, such as a
/// pre-release suffix, is no version to update to.
fn version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
    let mut next = || parts.next()?.parse().ok();
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

fn cache_path() -> PathBuf {
    data_dir().join("app-release.json")
}

fn staged_dir() -> PathBuf {
    data_dir().join("update")
}

const STAGED_PREFIX: &str = "lily-";
const STAGED_SUFFIX: &str = "-setup.exe";

/// Deletes staged installers `keep` turns down, and any not newer than this build.
fn sweep_staged(dir: &Path, keep: impl Fn((u64, u64, u64)) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let current = version(CURRENT);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let staged = name.to_str().and_then(|name| {
            version(
                name.strip_prefix(STAGED_PREFIX)?
                    .strip_suffix(STAGED_SUFFIX)?,
            )
        });
        if !staged.is_some_and(|v| Some(v) > current && keep(v)) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// This build's release notes, from the release cached when it was found.
pub fn installed_notes() -> Option<String> {
    let release = load_cached(&cache_path())?.release?;
    (version(&release.tag_name) == version(CURRENT) && !release.body.trim().is_empty())
        .then_some(release.body)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn load_cached(path: &Path) -> Option<CachedRelease> {
    read_json_within(path, MAX_CACHE_BYTES)
}

fn save_cached(path: &Path, cached: &CachedRelease) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    save_json(path, cached, "the latest release");
}

fn eval_cached(
    release: Option<&Release>,
    current: &str,
    kind: Kind,
) -> Result<Option<Update>, String> {
    match release {
        Some(release) => newer(release.clone(), current, kind),
        None => Ok(None),
    }
}

fn apply_reply(
    cached: Option<CachedRelease>,
    reply: ConditionalReply,
    now: u64,
) -> Result<CachedRelease, String> {
    match reply {
        ConditionalReply::NotModified { etag } => {
            let old_etag = cached.as_ref().and_then(|c| c.etag.clone());
            let release = cached.and_then(|c| c.release);
            Ok(CachedRelease {
                etag: etag.or(old_etag),
                checked_at: now,
                release,
            })
        }
        ConditionalReply::Modified { bytes, etag } => {
            let release: Release = serde_json::from_slice(&bytes)
                .map_err(|e| format!("unexpected release data: {e}"))?;
            Ok(CachedRelease {
                etag,
                checked_at: now,
                release: Some(release),
            })
        }
    }
}

async fn check_in<F, Fut>(
    path: &Path,
    force: bool,
    metered: bool,
    now: u64,
    current: &str,
    kind: Kind,
    fetch: F,
) -> Result<Option<Update>, String>
where
    F: FnOnce(Option<String>) -> Fut,
    Fut: Future<Output = Result<ConditionalReply, String>>,
{
    let read_path = path.to_path_buf();
    let cached = tokio::task::spawn_blocking(move || load_cached(&read_path))
        .await
        .ok()
        .flatten();
    if !force && (metered || cached.as_ref().is_some_and(|c| c.is_fresh(now))) {
        return eval_cached(
            cached.as_ref().and_then(|c| c.release.as_ref()),
            current,
            kind,
        );
    }
    // Only send If-None-Match when we have a cached release body to reuse on 304.
    let etag = cached
        .as_ref()
        .filter(|c| c.release.is_some())
        .and_then(|c| c.etag.clone());
    let reply = fetch(etag).await?;
    let updated = apply_reply(cached, reply, now)?;
    let to_save = updated.clone();
    let write_path = path.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || save_cached(&write_path, &to_save)).await;
    eval_cached(updated.release.as_ref(), current, kind)
}

/// The latest release, if newer than this build, using the 24-hour disk cache.
/// Fails while the repo is private, as GitHub then answers anonymous requests with not found.
pub async fn check() -> Result<Option<Update>, String> {
    check_with(false).await
}

type UpdateWaiter = tokio::sync::watch::Receiver<Option<Result<Option<Update>, String>>>;
type UpdateInflight = std::sync::Mutex<std::collections::HashMap<bool, UpdateWaiter>>;

/// Coalesces concurrent update checks keyed by `force` without dropping in-flight work.
static UPDATE_CHECKS: std::sync::LazyLock<UpdateInflight> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Drops its check's entry even if `run` panics, so later checks start afresh.
struct ClearCheck(bool, UpdateWaiter);

impl Drop for ClearCheck {
    fn drop(&mut self) {
        let mut inflight = UPDATE_CHECKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inflight
            .get(&self.0)
            .is_some_and(|rx| rx.same_channel(&self.1))
        {
            inflight.remove(&self.0);
        }
    }
}

async fn coalesce_check<F, Fut>(force: bool, run: F) -> Result<Option<Update>, String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<Option<Update>, String>> + Send,
{
    let mut rx = {
        let mut inflight = UPDATE_CHECKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = inflight.get(&force) {
            existing.clone()
        } else {
            let (tx, rx) = tokio::sync::watch::channel(None);
            inflight.insert(force, rx.clone());
            let own = rx.clone();
            // Built inside the task, as a runtime shutting down drops it while we hold the lock.
            tokio::spawn(async move {
                let _clear = ClearCheck(force, own);
                let _ = tx.send(Some(run().await));
            });
            rx
        }
    };
    loop {
        if let Some(result) = rx.borrow().clone() {
            return result;
        }
        if rx.changed().await.is_err() {
            return Err("update check cancelled".to_owned());
        }
    }
}

/// Checks GitHub releases; when `force` is false, reuses fresh cached metadata
/// within 24 hours and skips network calls on metered connections.
pub async fn check_with(force: bool) -> Result<Option<Update>, String> {
    coalesce_check(force, move || async move {
        let path = cache_path();
        let metered = crate::platform::network::metered();
        let found = check_in(
            &path,
            force,
            metered,
            unix_now(),
            CURRENT,
            kind(),
            |etag| async move {
                let request = client()
                    .get(LATEST)
                    .header(reqwest::header::ACCEPT, "application/vnd.github+json");
                conditional_get(request, etag.as_deref(), RELEASE_LIMIT)
                    .await
                    .map_err(|e| format!("could not check for updates: {e}"))
            },
        )
        .await?;
        // A staged installer for anything but the newest is no use now.
        let newest = found.as_ref().and_then(|update| version(&update.version));
        let _ = tokio::task::spawn_blocking(move || {
            sweep_staged(&staged_dir(), |staged| Some(staged) == newest);
        })
        .await;
        Ok(found)
    })
    .await
}

fn newer(release: Release, current: &str, kind: Kind) -> Result<Option<Update>, String> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let (Some(latest), Some(current)) = (version(&release.tag_name), version(current)) else {
        return Ok(None);
    };
    if latest <= current {
        return Ok(None);
    }
    let suffix = match kind {
        Kind::Installed => "_x64-setup.exe",
        Kind::Portable => "_x64-portable.exe",
    };
    // The redirect policy checks only redirects, and the name becomes a path.
    let sound = |a: &Asset| {
        !a.name.contains(['/', '\\', ':'])
            && url::Url::parse(&a.browser_download_url)
                .is_ok_and(|url| crate::http::within(&url, DOMAINS))
    };
    let find = |matches: &dyn Fn(&str) -> bool| {
        release
            .assets
            .iter()
            .find(|a| matches(&a.name) && sound(a))
            .cloned()
    };
    let asset =
        find(&|name| name.ends_with(suffix)).ok_or("the release has no build for this copy")?;
    let sums = find(&|name| name == SUMS).ok_or("the release has no checksums")?;
    Ok(Some(Update {
        version: format!("{}.{}.{}", latest.0, latest.1, latest.2),
        notes: release.body,
        kind,
        asset,
        sums,
    }))
}

/// Beside the exe for a portable copy, to be renamed into place; in the data
/// folder by version for an installer, which may wait there until quit.
fn download_path(update: &Update) -> Result<PathBuf, String> {
    match update.kind {
        Kind::Installed => {
            Ok(staged_dir().join(format!("{STAGED_PREFIX}{}{STAGED_SUFFIX}", update.version)))
        }
        Kind::Portable => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            Ok(exe.with_extension("exe.new"))
        }
    }
}

fn expected_hash(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

fn file_sha256(path: &Path) -> io::Result<String> {
    let mut hasher = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

/// `progress` gets the fraction done. An installer an earlier run staged is
/// kept if it still matches.
pub async fn download(update: &Update, progress: impl Fn(f32)) -> Result<Staged, String> {
    let fail = |e: reqwest::Error| format!("the download failed: {}", e.without_url());
    let http = client();
    let sums = crate::http::text(
        http.get(&update.sums.browser_download_url),
        "the download failed",
    )
    .await?;
    let staged = Staged {
        path: download_path(update)?,
        sha256: expected_hash(&sums, &update.asset.name)
            .ok_or("the release has no checksum for it")?,
    };
    if update.kind == Kind::Installed {
        let earlier = staged.clone();
        if tokio::task::spawn_blocking(move || earlier.verified())
            .await
            .unwrap_or(false)
        {
            return Ok(staged);
        }
    }

    let path = staged.path.clone();
    let mut response = http
        .get(&update.asset.browser_download_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(fail)?;
    let size = update.asset.size;
    // Disk work on a blocking thread, so a slow disk never stalls a runtime worker.
    let (chunks, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(16);
    let writer = tokio::task::spawn_blocking({
        let path = path.clone();
        move || write_download(&path, size, rx)
    });
    let mismatch = || "the download did not match its checksum".to_owned();
    // Owns `chunks`, so its end closes the channel and the writer closes the file.
    let streamed = async move {
        let mut done = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(fail)? {
            done += chunk.len() as u64;
            if done > size {
                return Err(mismatch());
            }
            // Fails only once the writer has quit, and its join below says why.
            if chunks.send(chunk).await.is_err() {
                break;
            }
            progress((done as f32 / size.max(1) as f32).min(1.0));
        }
        Ok(done)
    }
    .await;
    let written = writer
        .await
        .unwrap_or_else(|e| Err(e.into()))
        .map_err(|e| format!("could not save the update: {e}"));
    let checked = streamed.and_then(|done| {
        (written? == staged.sha256 && done == size)
            .then_some(())
            .ok_or_else(mismatch)
    });
    if let Err(e) = checked {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(staged)
}

/// Writes `chunks` to `path`, returning their hash. Removes the file should
/// it fail or end short of `size`, as when the download is stopped.
fn write_download(
    path: &Path,
    size: u64,
    mut chunks: tokio::sync::mpsc::Receiver<bytes::Bytes>,
) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let written = (|| {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = fs::File::create(path)?;
        let mut written = 0u64;
        while let Some(chunk) = chunks.blocking_recv() {
            hasher.update(&chunk);
            file.write_all(&chunk)?;
            written += chunk.len() as u64;
        }
        Ok(written)
    })();
    match written {
        Ok(n) if n == size => Ok(format!("{:x}", hasher.finalize())),
        short => {
            let _ = fs::remove_file(path);
            short.and(Err(io::Error::other("the download stopped short")))
        }
    }
}

/// Sets the update to take over on exit; `relaunch` opens the new version
/// once an installer is done, as a portable copy always does.
pub fn stage(update: &Update, staged: Staged, relaunch: bool) -> Result<(), String> {
    let pending = match update.kind {
        Kind::Installed => {
            let mut command = Command::new(&staged.path);
            command.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]);
            if relaunch {
                command.arg("/relaunch=1");
            }
            Pending {
                command,
                installer: Some(staged),
            }
        }
        Kind::Portable => {
            // A running exe can be renamed, though not overwritten.
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let old = exe.with_extension("exe.old");
            let _ = fs::remove_file(&old);
            fs::rename(&exe, &old).map_err(|e| format!("could not replace the app: {e}"))?;
            if let Err(e) = fs::rename(&staged.path, &exe) {
                let _ = fs::rename(&old, &exe);
                return Err(format!("could not replace the app: {e}"));
            }
            Pending {
                command: Command::new(&exe),
                installer: None,
            }
        }
    };
    *PENDING.lock().unwrap() = Some(pending);
    Ok(())
}

/// Starts a staged update. Called as the app exits, after it has let go of
/// its single-instance lock, which the new copy needs.
pub fn launch_pending() {
    let Some(Pending {
        mut command,
        installer,
    }) = PENDING.lock().unwrap().take()
    else {
        return;
    };
    // It sat on disk since it was checked, so it's checked again.
    if installer.is_some_and(|staged| !staged.verified()) {
        log::warn!("the staged update no longer matched its checksum");
        return;
    }
    if let Err(e) = command.spawn() {
        log::warn!("could not start the update: {e}");
    }
}

/// Keeps a staged update from starting, as Windows is ending the session and
/// would cut an install short.
pub fn cancel_pending() {
    PENDING.lock().unwrap().take();
}

/// Removes the exe a portable update replaced, and staged installers this
/// build has made old.
pub fn clean_up() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = fs::remove_file(exe.with_extension("exe.old"));
    }
    sweep_staged(&staged_dir(), |_| true);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, names: &[&str]) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: names
                .iter()
                .map(|name| Asset {
                    name: (*name).into(),
                    browser_download_url: format!("https://github.com/x/{name}"),
                    size: 1,
                })
                .collect(),
            body: "## Notes".into(),
        }
    }

    const ASSETS: &[&str] = &[
        "lily_0.2.0_x64-portable.exe",
        "lily_0.2.0_x64-setup.exe",
        "SHA256SUMS",
    ];

    #[test]
    fn a_download_stopped_short_leaves_no_file() {
        let dir = std::env::temp_dir().join(format!("lily-download-{}", std::process::id()));
        let path = dir.join("setup.exe");
        let write = |sent: &[&'static [u8]]| {
            let (chunks, rx) = tokio::sync::mpsc::channel(4);
            for chunk in sent {
                chunks.try_send(bytes::Bytes::from_static(chunk)).unwrap();
            }
            // Dropped, as an abort drops the stream.
            drop(chunks);
            write_download(&path, 6, rx)
        };
        assert!(write(&[b"abc"]).is_err());
        assert!(!path.exists(), "a partial installer is removed");
        let whole = write(&[b"abc", b"def"]).unwrap();
        assert_eq!(whole, file_sha256(&path).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_versions() {
        assert_eq!(version("v0.1.2"), Some((0, 1, 2)));
        assert_eq!(version("1.10.0"), Some((1, 10, 0)));
        assert_eq!(version("v1.3.0-rc.8"), None);
        assert_eq!(version("v1.2"), None);
        assert_eq!(version("v1.2.3.4"), None);
    }

    #[test]
    fn offers_only_newer_releases() {
        assert!(
            newer(release("v0.1.2", ASSETS), "0.1.2", Kind::Portable)
                .unwrap()
                .is_none()
        );
        assert!(
            newer(release("v0.1.1", ASSETS), "0.1.2", Kind::Portable)
                .unwrap()
                .is_none()
        );
        let update = newer(release("v0.2.0", ASSETS), "0.1.2", Kind::Portable)
            .unwrap()
            .unwrap();
        assert_eq!(update.version, "0.2.0");
        assert_eq!(update.notes, "## Notes");
        assert_eq!(update.asset.name, "lily_0.2.0_x64-portable.exe");
        let mut draft = release("v0.2.0", ASSETS);
        draft.prerelease = true;
        assert!(newer(draft, "0.1.2", Kind::Portable).unwrap().is_none());
    }

    #[test]
    fn picks_the_build_for_this_copy() {
        let update = newer(release("v0.2.0", ASSETS), "0.1.2", Kind::Installed)
            .unwrap()
            .unwrap();
        assert_eq!(update.asset.name, "lily_0.2.0_x64-setup.exe");
        assert!(
            newer(release("v0.2.0", &ASSETS[..2]), "0.1.2", Kind::Installed).is_err(),
            "no checksums, no update"
        );
        let mut elsewhere = release("v0.2.0", ASSETS);
        elsewhere.assets[1].browser_download_url = "https://example.com/setup.exe".into();
        assert!(newer(elsewhere, "0.1.2", Kind::Installed).is_err());
        let mut escaping = release("v0.2.0", ASSETS);
        escaping.assets[1].name = r"..\lily_0.2.0_x64-setup.exe".into();
        assert!(newer(escaping, "0.1.2", Kind::Installed).is_err());
    }

    #[test]
    fn finds_the_checksum() {
        let sums = "ABC123  lily_0.2.0_x64-setup.exe\ndef456 *lily_0.2.0_x64-portable.exe\n";
        assert_eq!(
            expected_hash(sums, "lily_0.2.0_x64-setup.exe").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            expected_hash(sums, "lily_0.2.0_x64-portable.exe").as_deref(),
            Some("def456")
        );
        assert_eq!(expected_hash(sums, "other.exe"), None);
    }

    #[test]
    fn keeps_only_the_newest_staged_installer() {
        let dir = std::env::temp_dir().join(format!("lily-upd-staged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let newer = |minor: u64| format!("{STAGED_PREFIX}9999.{minor}.0{STAGED_SUFFIX}");
        for name in [
            newer(1),
            newer(2),
            format!("{STAGED_PREFIX}{CURRENT}{STAGED_SUFFIX}"),
            "stray.exe".into(),
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let left = || {
            let mut names: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        sweep_staged(&dir, |_| true);
        assert_eq!(left(), [newer(1), newer(2)], "this build's and strays go");
        sweep_staged(&dir, |v| v == (9999, 2, 0));
        assert_eq!(left(), [newer(2)]);
        sweep_staged(&dir, |_| false);
        assert!(left().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_no_installer_that_changed() {
        let dir = std::env::temp_dir().join(format!("lily-upd-verify-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("setup.exe");
        fs::write(&path, b"lily").unwrap();
        let staged = Staged {
            sha256: file_sha256(&path).unwrap(),
            path: path.clone(),
        };
        assert!(staged.verified());
        fs::write(&path, b"evil").unwrap();
        assert!(!staged.verified());
        assert!(!path.exists(), "a mismatch is deleted");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_talks_to_github() {
        let allowed = |url: &str| crate::http::within(&url::Url::parse(url).unwrap(), DOMAINS);
        assert!(allowed(LATEST));
        assert!(allowed(
            "https://github.com/Visxoz/lily/releases/download/v1/a.exe"
        ));
        assert!(allowed("https://release-assets.githubusercontent.com/x"));
        assert!(!allowed("https://github.com.evil.com/"));
        assert!(!allowed("https://www.youtube.com/"));
        assert!(!allowed("http://github.com/"));
    }

    #[tokio::test]
    async fn cached_release_skips_network_within_24h() {
        let dir = std::env::temp_dir().join(format!("lily-upd-fresh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let now = 1_700_000_000u64;
        save_cached(
            &path,
            &CachedRelease {
                etag: Some("\"r1\"".into()),
                checked_at: now - (CHECK_TTL_SECS - 60),
                release: Some(release("v0.2.0", ASSETS)),
            },
        );
        let found = check_in(
            &path,
            false,
            false,
            now,
            "0.1.2",
            Kind::Portable,
            |_| async { panic!("fresh cache must not hit the network") },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.version, "0.2.0");

        // Stale cache on a metered connection returns cached release without network.
        let metered = check_in(
            &path,
            false,
            true,
            now + CHECK_TTL_SECS,
            "0.1.2",
            Kind::Portable,
            |_| async { panic!("metered automatic check must not hit the network") },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(metered.version, "0.2.0");

        // Force check bypasses both TTL and metered skip.
        let mut called = false;
        let forced = check_in(&path, true, true, now, "0.1.2", Kind::Portable, |etag| {
            called = true;
            async move {
                assert_eq!(etag.as_deref(), Some("\"r1\""));
                Ok(ConditionalReply::NotModified { etag: None })
            }
        })
        .await
        .unwrap()
        .unwrap();
        assert!(called);
        assert_eq!(forced.version, "0.2.0");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handles_304_preserving_or_updating_etag() {
        let dir = std::env::temp_dir().join(format!("lily-upd-304-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let base = 1_700_000_000u64;
        save_cached(
            &path,
            &CachedRelease {
                etag: Some("\"v1\"".into()),
                checked_at: base,
                release: Some(release("v0.2.0", ASSETS)),
            },
        );

        // 304 with no ETag preserves the old ETag and refreshes checked_at.
        let t1 = base + CHECK_TTL_SECS + 10;
        let _ = check_in(
            &path,
            false,
            false,
            t1,
            "0.1.2",
            Kind::Portable,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"v1\""));
                Ok(ConditionalReply::NotModified { etag: None })
            },
        )
        .await
        .unwrap();
        let saved = load_cached(&path).unwrap();
        assert_eq!(saved.etag.as_deref(), Some("\"v1\""));
        assert_eq!(saved.checked_at, t1);

        // 304 with a new ETag updates the stored ETag.
        let t2 = t1 + CHECK_TTL_SECS + 10;
        let _ = check_in(
            &path,
            false,
            false,
            t2,
            "0.1.2",
            Kind::Portable,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"v1\""));
                Ok(ConditionalReply::NotModified {
                    etag: Some("\"v2\"".into()),
                })
            },
        )
        .await
        .unwrap();
        let saved = load_cached(&path).unwrap();
        assert_eq!(saved.etag.as_deref(), Some("\"v2\""));
        assert_eq!(saved.checked_at, t2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handles_200_clearing_omitted_etag() {
        let dir = std::env::temp_dir().join(format!("lily-upd-200-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let base = 1_700_000_000u64;
        save_cached(
            &path,
            &CachedRelease {
                etag: Some("\"stale\"".into()),
                checked_at: base,
                release: Some(release("v0.1.5", ASSETS)),
            },
        );
        let bytes = serde_json::to_vec(&release("v0.2.0", ASSETS)).unwrap();
        let t1 = base + CHECK_TTL_SECS + 5;
        let found = check_in(
            &path,
            false,
            false,
            t1,
            "0.1.2",
            Kind::Portable,
            |etag| async move {
                assert_eq!(etag.as_deref(), Some("\"stale\""));
                Ok(ConditionalReply::Modified { bytes, etag: None })
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.version, "0.2.0");
        let saved = load_cached(&path).unwrap();
        assert_eq!(saved.etag, None, "200 without ETag clears stale ETag");
        assert_eq!(saved.checked_at, t1);
        assert_eq!(saved.release.unwrap().tag_name, "v0.2.0");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clock_skew_future_timestamp_revalidates() {
        let dir = std::env::temp_dir().join(format!("lily-upd-skew-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app-release.json");
        let now = 1_700_000_000u64;
        let cached = CachedRelease {
            etag: Some("\"fut\"".into()),
            checked_at: now + CLOCK_SKEW_SECS + 1,
            release: Some(release("v0.2.0", ASSETS)),
        };
        assert!(!cached.is_fresh(now));
        save_cached(&path, &cached);

        let mut revalidated = false;
        let _ = check_in(&path, false, false, now, "0.1.2", Kind::Portable, |_| {
            revalidated = true;
            async { Ok(ConditionalReply::NotModified { etag: None }) }
        })
        .await
        .unwrap();
        assert!(
            revalidated,
            "future timestamp past skew guard must revalidate"
        );
        assert_eq!(load_cached(&path).unwrap().checked_at, now);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn coalesce_check_shares_single_inflight_run() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let gate_rx = Arc::new(tokio::sync::Mutex::new(Some(gate_rx)));
        let run = {
            let calls = Arc::clone(&calls);
            let gate_rx = Arc::clone(&gate_rx);
            move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if let Some(rx) = gate_rx.lock().await.take() {
                    let _ = rx.await;
                }
                Ok(None)
            }
        };
        let f1 = tokio::spawn(coalesce_check(true, run));
        tokio::task::yield_now().await;
        let f2 = tokio::spawn(coalesce_check(true, || async {
            panic!("second caller must coalesce into the first")
        }));
        let _ = gate_tx.send(());
        assert_eq!(f1.await.unwrap(), Ok(None));
        assert_eq!(f2.await.unwrap(), Ok(None));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
