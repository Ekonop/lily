//! Keeps `WEB_REMIX`'s client version current, read from music.youtube.com's
//! ytcfg at most once a week, as YouTube turns away versions that fall far behind.

use std::{
    cmp::Ordering,
    sync::{PoisonError, RwLock},
    time::{Duration, Instant},
};

use super::REMIX;

const CHECK_EVERY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// A failed check, say while offline, tries again this soon.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// Keeps the check well clear of start-up's own requests.
const CHECK_DELAY: Duration = Duration::from_secs(60);
/// The ytcfg sits in the page's head, far inside this.
pub(super) const PAGE_LIMIT: usize = 2 << 20;
const KEY: &[u8] = b"\"INNERTUBE_CLIENT_VERSION\":\"";
const MAX_LEN: usize = 24;

struct State {
    /// Newer than the built-in one. Leaked, as requests take `&'static str`;
    /// YouTube bumps it a few times a week, so that's a few bytes a time.
    fresh: Option<&'static str>,
    /// When the next check's due; none means now.
    due: Option<Instant>,
    checking: bool,
}

static STATE: RwLock<State> = RwLock::new(State {
    fresh: None,
    due: None,
    checking: false,
});

pub(super) fn current() -> &'static str {
    read().fresh.unwrap_or(REMIX.version)
}

/// Takes the version the last run saved and how old its file is.
pub fn seed(saved: Option<(String, Duration)>) {
    let Some((saved, age)) = saved else {
        return;
    };
    let mut state = write();
    adopt(&mut state, &saved);
    state.due = Some(next_check(age));
}

/// A week after the last check; counted forward, as `Instant` restarts at boot.
fn next_check(since_last: Duration) -> Instant {
    Instant::now() + CHECK_EVERY.saturating_sub(since_last)
}

/// Starts a background check when the last is a week old; never blocks the caller.
pub(super) fn check_if_due() {
    let due = |s: &State| !s.checking && s.due.is_none_or(|t| Instant::now() >= t);
    if !due(&read()) {
        return;
    }
    let mut state = write();
    if !due(&state) {
        return;
    }
    state.checking = true;
    drop(state);
    tokio::spawn(async {
        tokio::time::sleep(CHECK_DELAY).await;
        // The visitor fallback's page may have answered it meanwhile.
        if read().checking {
            learn(fetch().await.as_deref());
        }
    });
}

/// Keeps `found` if it's newer, ending this check either way.
pub(super) fn learn(found: Option<&str>) {
    let mut state = write();
    state.checking = false;
    let Some(found) = found else {
        // Unsaved, so the next launch tries again too; a later check isn't pulled forward.
        state.due = state.due.max(Some(Instant::now() + RETRY_AFTER));
        return;
    };
    state.due = Some(next_check(Duration::ZERO));
    adopt(&mut state, found);
    let saved = state.fresh.unwrap_or(REMIX.version);
    drop(state);
    // Saved even when unchanged, so the file's time marks the check.
    tokio::task::spawn_blocking(move || crate::settings::save_client_version(saved));
}

/// Reads the page only as far as the version, as it sits near the top.
async fn fetch() -> Option<String> {
    let response = super::home_page()
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .ok()?;
    let mut found = None;
    super::scan_page(response, PAGE_LIMIT, KEY.len() + MAX_LEN, |text| {
        found = find(text.as_bytes()).map(str::to_owned);
        found.is_some()
    })
    .await
    .ok()?;
    found
}

/// The ytcfg's `INNERTUBE_CLIENT_VERSION`, once its closing quote is in.
pub(super) fn find(page: &[u8]) -> Option<&str> {
    let start = page.windows(KEY.len()).position(|w| w == KEY)? + KEY.len();
    let rest = &page[start..page.len().min(start + MAX_LEN + 1)];
    let end = rest.iter().position(|&b| b == b'"')?;
    std::str::from_utf8(&rest[..end]).ok()
}

/// Four dotted runs of digits with the built-in's major, so nothing odd ever
/// lands in a header.
fn valid(version: &str) -> bool {
    let major = REMIX.version.split('.').next();
    (7..=MAX_LEN).contains(&version.len())
        && version.split('.').count() == 4
        && version
            .split('.')
            .all(|p| (1..=10).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        && version.split('.').next() == major
}

/// Compared part by part as numbers, so `.10` beats `.9`.
fn newer(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> impl Iterator<Item = u64> + '_ {
        v.split('.').map(|p| p.parse().unwrap_or(0))
    }
    parts(a).cmp(parts(b)) == Ordering::Greater
}

fn adopt(state: &mut State, found: &str) {
    if valid(found) && newer(found, state.fresh.unwrap_or(REMIX.version)) {
        state.fresh = Some(Box::leak(found.into()));
    }
}

fn read() -> std::sync::RwLockReadGuard<'static, State> {
    STATE.read().unwrap_or_else(PoisonError::into_inner)
}

fn write() -> std::sync::RwLockWriteGuard<'static, State> {
    STATE.write().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_version_in_the_page() {
        let page = br#"<script>ytcfg.set({"INNERTUBE_API_KEY":"x","INNERTUBE_CLIENT_VERSION":"1.20261201.01.00","GL":"GB"});"#;
        assert_eq!(find(page), Some("1.20261201.01.00"));
        assert_eq!(find(&page[..80]), None, "the value isn't all in yet");
        assert_eq!(find(b"no config here"), None);
        let endless = [KEY, &[b'1'; 64][..], b"\""].concat();
        assert_eq!(find(&endless), None, "too long to be one");
    }

    #[test]
    fn takes_only_plausible_versions() {
        assert!(valid("1.20261201.01.00"));
        assert!(!valid("2.20261201.01.00"), "another client's");
        assert!(!valid("1.20261201.01"));
        assert!(!valid("1.20261201.01.00.0"));
        assert!(!valid("1.2026120a.01.00"));
        assert!(!valid("1..01.00"));
        assert!(!valid("1.20261201.01.00\r\n"));
        assert!(!valid(""));
        assert!(!valid("1.123456789012345.1.1"));
    }

    #[test]
    fn checks_a_week_after_the_last_whatever_the_uptime() {
        let hour = Duration::from_secs(60 * 60);
        let now = Instant::now();
        let soon = next_check(7 * 24 * hour - hour);
        assert!(soon > now && soon <= Instant::now() + hour);
        assert!(next_check(8 * 24 * hour) <= Instant::now(), "overdue");
        assert!(next_check(Duration::ZERO) >= now + CHECK_EVERY);
    }

    #[test]
    fn only_moves_forward() {
        let mut state = State {
            fresh: None,
            due: None,
            checking: false,
        };
        adopt(&mut state, "1.20200101.01.00");
        assert_eq!(state.fresh, None, "older than built in");
        adopt(&mut state, "1.29991231.10.00");
        assert_eq!(state.fresh, Some("1.29991231.10.00"));
        adopt(&mut state, "1.29991231.9.00");
        assert_eq!(state.fresh, Some("1.29991231.10.00"), "compared as numbers");
        adopt(&mut state, "junk");
        assert_eq!(state.fresh, Some("1.29991231.10.00"));
    }
}
