//! Artists a community list names as making AI-generated music, kept for a
//! day in the data folder. Nothing is fetched or read until `load` is called.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    http::{ConditionalReply, conditional_get, github_client},
    settings::{Listed, data_dir, read_etag, time_left, touch, write_atomic, write_etag},
};

const URL: &str =
    "https://raw.githubusercontent.com/CennoxX/spotify-ai-blocker/main/SpotifyAiArtists.csv";

/// A copy this old is asked for again.
pub const FRESH_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// Automatic refreshes defer this long while on a metered connection.
const METERED_DEFER: Duration = Duration::from_secs(60 * 60);

/// Caps a bad answer well past the list's size today.
const LIMIT: usize = 2 << 20;

/// Fewer is a cut-off or wrong answer, which never replaces a good copy.
const MIN_NAMES: usize = 100;

fn path() -> PathBuf {
    data_dir().join("ai-artists.csv")
}

// Uses the caller's held copy or reads disk first, then refreshes if stale or missing.
pub async fn load(held: Option<Listed>) -> Result<(Listed, Duration), String> {
    // Off Tokio's workers, as a sleeping disk can take a while.
    let due = tokio::task::spawn_blocking(kept_due).await.ok().flatten();
    if let Some(left) = due {
        if let Some(listed) = held {
            return Ok((listed, left));
        }
        if let Some(listed) = read_kept().await {
            return Ok((listed, left));
        }
    } else if held.is_none()
        && let Some(listed) = read_kept().await
    {
        return Ok((listed, Duration::ZERO));
    }
    // Skip automatic background refreshes on metered networks; first load still runs.
    let held = match held {
        Some(listed) if crate::platform::network::metered() => {
            return Ok((listed, METERED_DEFER));
        }
        held => held,
    };
    // Only send an ETag when holding a valid list so a corrupt file can't loop on 304.
    let etag = if held.is_some() {
        tokio::task::spawn_blocking(read_kept_etag)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let reply = fetch_conditional(etag.as_deref()).await?;
    let listed = tokio::task::spawn_blocking(move || apply_reply(&path(), reply, held))
        .await
        .map_err(|e| format!("the list of AI artists: {e}"))??;
    Ok((listed, FRESH_FOR))
}

/// When the copy kept is due, or none once it is.
fn kept_due() -> Option<Duration> {
    due_after(time_left(&path(), FRESH_FOR))
}

/// A copy within a minute of lapsing is due now, so the timer never wakes to
/// one still fresh.
fn due_after(left: Duration) -> Option<Duration> {
    (left > Duration::from_secs(60)).then_some(left)
}

async fn read_kept() -> Option<Listed> {
    tokio::task::spawn_blocking(|| parse_file(&path()))
        .await
        .ok()
        .flatten()
}

fn read_kept_etag() -> Option<String> {
    let path = path();
    std::fs::metadata(&path)
        .is_ok_and(|m| m.len() > 0)
        .then(|| read_etag(&path))
        .flatten()
}

// Reads the cached CSV with a hard cap so growing or oversized files are rejected.
fn parse_file(path: &Path) -> Option<Listed> {
    let file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > LIMIT as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > LIMIT {
        return None;
    }
    parse_reader(&bytes)
}

/// `artist,id` lines under a header, the ID Spotify's; split at the last
/// comma, as a name may hold one. Bytes that aren't UTF-8 give None.
fn parse_reader(bytes: &[u8]) -> Option<Listed> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    // Skip the CSV header line.
    lines.next()?;
    let mut builder = Listed::builder_with_capacity(bytes.len() / 32);
    for row in lines {
        if let Some((raw_name, _)) = row.rsplit_once(',') {
            let name = raw_name.trim();
            if !name.is_empty() {
                builder.push(name);
            }
        }
    }
    let listed = builder.finish();
    (listed.len() >= MIN_NAMES).then_some(listed)
}

async fn fetch_conditional(etag: Option<&str>) -> Result<ConditionalReply, String> {
    conditional_get(github_client().get(URL), etag, LIMIT)
        .await
        .map_err(|e| format!("the list of AI artists: {e}"))
}

fn apply_reply(
    path: &Path,
    reply: ConditionalReply,
    existing: Option<Listed>,
) -> Result<Listed, String> {
    match reply {
        ConditionalReply::NotModified { etag } => {
            let Some(listed) = existing else {
                write_etag(path, None);
                return Err("the list of AI artists returned 304 without a cached copy".to_owned());
            };
            if !touch(path) {
                write_etag(path, None);
            } else if let Some(tag) = etag {
                write_etag(path, Some(&tag));
            }
            Ok(listed)
        }
        ConditionalReply::Modified { bytes, etag } => {
            // Validate UTF-8 and CSV rows before touching the copy on disk.
            let listed = parse_reader(bytes.as_slice())
                .ok_or_else(|| "the list of AI artists did not read".to_owned())?;
            match write_atomic(path, &bytes) {
                Ok(()) => write_etag(path, etag.as_deref()),
                Err(e) => log::warn!("could not save the list of AI artists: {e}"),
            }
            Ok(listed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_names_but_never_a_short_list() {
        let tricky = "artist,id\n Aria Vale\u{3000},1a\nSmith, Jones,2b\n,3c\nno id\r\nLast,4d\n";
        assert!(
            parse_reader(tricky.as_bytes()).is_none(),
            "too few to trust"
        );
        let filler: Vec<String> = (0..MIN_NAMES).map(|n| format!("Artist {n}")).collect();
        let csv: String = std::iter::once(tricky.to_owned())
            .chain(filler.iter().map(|name| format!("{name},{name}\n")))
            .collect();
        let expected: Listed = ["Aria Vale", "Smith, Jones", "Last"]
            .into_iter()
            .chain(filler.iter().map(String::as_str))
            .collect();
        assert_eq!(parse_reader(csv.as_bytes()), Some(expected));
        let not_utf8 = [csv.as_bytes(), b"\xff,1\n".as_slice()].concat();
        assert!(parse_reader(not_utf8.as_slice()).is_none());
    }

    #[test]
    fn a_kept_copy_is_due_within_a_minute_of_lapsing() {
        let hour = Duration::from_secs(60 * 60);
        assert_eq!(due_after(hour), Some(hour));
        assert_eq!(due_after(Duration::from_secs(30)), None);
        assert_eq!(due_after(Duration::ZERO), None, "lapsed or missing");
    }

    #[test]
    fn conditional_reply_validates_before_writing_and_handles_304() {
        use std::time::UNIX_EPOCH;

        let dir = std::env::temp_dir().join(format!("lily-ai-artists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ai-artists.csv");

        let make_csv = |prefix: &str| -> String {
            std::iter::once("artist,id\n".to_owned())
                .chain((0..MIN_NAMES).map(|n| format!("{prefix} {n},{n}\n")))
                .collect()
        };
        let csv1 = make_csv("Bot");
        let csv2 = make_csv("Synth");

        let listed = apply_reply(
            &path,
            ConditionalReply::Modified {
                bytes: csv1.clone().into_bytes(),
                etag: Some("\"v1\"".into()),
            },
            None,
        )
        .unwrap();
        assert_eq!(listed.len(), MIN_NAMES);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), csv1);
        assert_eq!(read_etag(&path).as_deref(), Some("\"v1\""));

        // Invalid payload must not replace the valid file or sidecar ETag.
        assert!(
            apply_reply(
                &path,
                ConditionalReply::Modified {
                    bytes: b"artist,id\nToo Short,1\n".to_vec(),
                    etag: Some("\"bad\"".into()),
                },
                Some(listed.clone()),
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), csv1);
        assert_eq!(read_etag(&path).as_deref(), Some("\"v1\""));

        // 304 touches mtime and keeps existing ETag when server omits one.
        let old = UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let same = apply_reply(
            &path,
            ConditionalReply::NotModified { etag: None },
            Some(listed.clone()),
        )
        .unwrap();
        assert_eq!(same.len(), MIN_NAMES);
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > old);
        assert_eq!(read_etag(&path).as_deref(), Some("\"v1\""));

        // 304 with a new ETag updates the sidecar.
        let _ = apply_reply(
            &path,
            ConditionalReply::NotModified {
                etag: Some("\"v2\"".into()),
            },
            Some(listed.clone()),
        )
        .unwrap();
        assert_eq!(read_etag(&path).as_deref(), Some("\"v2\""));

        // 200 without an ETag clears any stale sidecar.
        let _ = apply_reply(
            &path,
            ConditionalReply::Modified {
                bytes: csv2.clone().into_bytes(),
                etag: None,
            },
            Some(listed),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), csv2);
        assert_eq!(read_etag(&path), None);

        // 304 without a cached list fails cleanly.
        assert!(apply_reply(&path, ConditionalReply::NotModified { etag: None }, None).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cargo test --locked live_list_still_reads -- --ignored`
    #[tokio::test]
    #[ignore = "fetches the list from GitHub"]
    async fn live_list_still_reads() {
        let ConditionalReply::Modified { bytes, .. } = fetch_conditional(None).await.unwrap()
        else {
            panic!("unexpected 304 without an ETag");
        };
        let listed = parse_reader(bytes.as_slice()).unwrap();
        assert!(listed.len() > 1_000, "{} names", listed.len());
    }
}
