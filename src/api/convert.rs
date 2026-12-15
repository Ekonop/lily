use std::{borrow::Cow, fmt::Write, ptr};

use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError},
    Globalization::{
        LCMAP_SORTKEY, LCMapStringEx, LINGUISTIC_IGNORECASE, LINGUISTIC_IGNOREDIACRITIC,
        LOCALE_NAME_INVARIANT, NORM_IGNOREWIDTH, SORT_DIGITSASNUMBERS,
    },
};

use super::{
    ArtistRef, Card, CardKind, CardLayout, QueueMode, Section, Track, format::year, parse::DOT,
};

pub const ROW_THUMB: u32 = 120;
pub const CARD_THUMB: u32 = 240;
pub const HEADER_THUMB: u32 = 544;

// Canonical square artwork tiers, keeping row and card tiers under Windows' 508 KiB heap cliff.
pub const SMALL_TIER: u32 = 64;
pub const CARD_TIER: u32 = 192;
pub const PLAYER_TIER: u32 = 640;
pub const ARTWORK_TIERS: [u32; 6] = [SMALL_TIER, 96, CARD_TIER, 256, 384, PLAYER_TIER];

/// Quality 80 trims high-edge wire bytes sharply with no visible loss.
const FIFE_QUALITY: &str = "l80";
const BANNER_STEP: u32 = 64;
const BANNER_MAX: u32 = 2048;

/// Snaps a physical square pixel edge to one of our six canonical artwork tiers.
pub fn snap_artwork_tier(physical_px: u32) -> u32 {
    match physical_px {
        0..=64 => SMALL_TIER,
        65..=112 => 96,
        113..=208 => CARD_TIER,
        209..=288 => 256,
        289..=416 => 384,
        _ => PLAYER_TIER,
    }
}

fn quantise_banner(pixels: u32) -> u32 {
    pixels.clamp(BANNER_STEP, BANNER_MAX).div_ceil(BANNER_STEP) * BANNER_STEP
}

fn normalise_scheme(url: &str) -> Cow<'_, str> {
    if url.starts_with("//") {
        Cow::Owned(format!("https:{url}"))
    } else {
        Cow::Borrowed(url)
    }
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    if host.len() < domain.len() {
        return false;
    }
    let split = host.len() - domain.len();
    host.is_char_boundary(split)
        && host[split..].eq_ignore_ascii_case(domain)
        && (split == 0 || (split > 1 && host.as_bytes()[split - 1] == b'.'))
}

fn is_fife_host(host: &str) -> bool {
    host_matches_domain(host, "googleusercontent.com") || host_matches_domain(host, "ggpht.com")
}

/// Byte index of the trailing `=...` FIFE suffix in the final path segment on an HTTPS Google host.
fn fife_index(url: &str) -> Option<usize> {
    let bytes = url.as_bytes();
    let eq = {
        let mut idx = bytes.len();
        let mut found = None;
        while idx > 0 {
            idx -= 1;
            match bytes[idx] {
                b'=' => {
                    found = Some(idx);
                    break;
                }
                b'/' | b'?' | b'#' => return None,
                _ => {}
            }
        }
        found?
    };
    if eq + 1 >= bytes.len() {
        return None;
    }
    let scheme = url.get(..8)?;
    if !scheme.eq_ignore_ascii_case("https://") {
        return None;
    }
    let authority_end = (8..eq).find(|&i| matches!(bytes[i], b'/' | b'?' | b'#'))?;
    if bytes[authority_end] != b'/' {
        return None;
    }
    let authority = &url[8..authority_end];
    if authority.contains('@') {
        return None;
    }
    let host = authority.split(':').next()?;
    if host.is_empty() || !is_fife_host(host) {
        return None;
    }
    if bytes[authority_end..eq]
        .iter()
        .any(|&b| b == b'?' || b == b'#')
    {
        return None;
    }
    Some(eq)
}

fn has_crop_flag(suffix: &str) -> bool {
    suffix.split('-').any(|token| token == "c")
}

pub fn join_artists(artists: &[ArtistRef]) -> String {
    let mut names = String::new();
    for (i, artist) in artists.iter().enumerate() {
        if i > 0 {
            names.push_str(", ");
        }
        names.push_str(&artist.name);
    }
    names
}

/// Of thumbnails given as (width, URL), the smallest at least `edge`
/// pixels wide, else the largest, sized to `edge`.
pub fn fit_thumb<'a>(thumbs: impl Iterator<Item = (u32, &'a str)>, edge: u32) -> Option<String> {
    let mut smallest_ge: Option<(u32, &'a str)> = None;
    let mut largest: Option<(u32, &'a str)> = None;
    for (width, url) in thumbs {
        if width >= edge {
            if smallest_ge.is_none_or(|(best, _)| width < best) {
                smallest_ge = Some((width, url));
            }
        } else if largest.is_none_or(|(best, _)| width >= best) {
            largest = Some((width, url));
        }
    }
    let (_, url) = smallest_ge.or(largest)?;
    Some(resize_thumb(url, edge))
}

fn resizable_fife_index(url: &str) -> Option<usize> {
    let eq = fife_index(url)?;
    match &url.as_bytes()[eq + 1..] {
        [b'w' | b'h' | b's', b'0'..=b'9', ..] => Some(eq),
        _ => None,
    }
}

pub(crate) fn is_fife_rewritable(url: &str) -> bool {
    resizable_fife_index(&normalise_scheme(url)).is_some()
}

/// Rewrites Google FIFE thumbs to `edge` at quality 80, keeping `-c`.
pub fn resize_thumb(url: &str, edge: u32) -> String {
    let url = normalise_scheme(url);
    let Some(eq) = resizable_fife_index(&url) else {
        return url.into_owned();
    };
    let suffix = &url[eq + 1..];
    let crop = suffix.starts_with('s') || has_crop_flag(suffix);
    let mut out = String::with_capacity(eq + 28);
    out.push_str(&url[..eq]);
    if crop {
        let _ = write!(out, "=w{edge}-h{edge}-c-{FIFE_QUALITY}-rj");
    } else {
        let _ = write!(out, "=w{edge}-h{edge}-{FIFE_QUALITY}-rj");
    }
    out
}

/// Rewrites a Google FIFE thumbnail to a face-aware crop quantised to 64 px steps (max 2048).
pub fn cropped(url: &str, width: u32, height: u32) -> String {
    let url = normalise_scheme(url);
    let Some(eq) = resizable_fife_index(&url) else {
        return url.into_owned();
    };
    let w = quantise_banner(width);
    let h = quantise_banner(height);
    format!("{}=w{w}-h{h}-p-{FIFE_QUALITY}-rj", &url[..eq])
}

/// An artist's picture cut to the shape of their page's banner.
pub fn banner_thumb(url: &str) -> String {
    cropped(url, 1440, 600)
}

/// Normalises `//` and strips the FIFE suffix on Google hosts so all size tiers share one identity.
pub fn canonical_key(url: &str) -> String {
    let url = normalise_scheme(url);
    match fife_index(&url) {
        Some(eq) => url[..eq].to_owned(),
        None => url.into_owned(),
    }
}

/// Library's cards of `kind`. Each kind only ever has one section there.
pub(super) fn library_list(sections: &mut [Section], kind: CardKind) -> Option<&mut Vec<Card>> {
    sections.iter_mut().find_map(|s| match s {
        Section::Cards { cards, .. } if cards.first().is_some_and(|c| c.kind == kind) => {
            Some(cards)
        }
        _ => None,
    })
}

/// Library's albums by artist, then title, as Windows sorts the user's
/// language; those by no one named last, ties as they came.
pub fn sort_by_artist(sections: &mut [Section]) {
    if let Some(cards) = library_list(sections, CardKind::Album) {
        cards.sort_by_cached_key(|c| {
            let artist = album_artist(&c.subtitle);
            (artist.is_empty(), sort_key(artist), sort_key(&c.title))
        });
    }
}

/// `text`'s sort key for the user's language, whose bytes compare as Windows
/// compares the text; empty should Windows refuse it.
pub fn sort_key(text: &str) -> Vec<u8> {
    let flags = LCMAP_SORTKEY
        | LINGUISTIC_IGNORECASE
        | LINGUISTIC_IGNOREDIACRITIC
        | NORM_IGNOREWIDTH
        | SORT_DIGITSASNUMBERS;
    map_string(text, flags, false)
}

/// What `map_string` fills: a sort key's bytes, or UTF-16 units.
pub(super) trait MapUnit: Copy + Default {}
impl MapUnit for u8 {}
impl MapUnit for u16 {}

/// `text` mapped by Windows with `flags`, for the invariant locale or the
/// user's; empty should Windows refuse it.
pub(super) fn map_string<T: MapUnit>(text: &str, flags: u32, invariant: bool) -> Vec<T> {
    const STACK_IN: usize = 128;
    const STACK_OUT: usize = 256;
    if text.is_empty() {
        return Vec::new();
    }
    let mut stack_wide = [0u16; STACK_IN];
    let mut heap_wide = Vec::new();
    let mut wide_len = 0usize;
    for u in text.encode_utf16() {
        if wide_len < STACK_IN {
            stack_wide[wide_len] = u;
            wide_len += 1;
        } else {
            if heap_wide.is_empty() {
                heap_wide.reserve(text.len());
                heap_wide.extend_from_slice(&stack_wide);
            }
            heap_wide.push(u);
        }
    }
    let wide: &[u16] = if heap_wide.is_empty() {
        &stack_wide[..wide_len]
    } else {
        &heap_wide
    };
    let Ok(len) = i32::try_from(wide.len()) else {
        return Vec::new();
    };
    let locale = if invariant {
        LOCALE_NAME_INVARIANT
    } else {
        ptr::null()
    };
    let unit = if flags & LCMAP_SORTKEY == 0 { 2 } else { 1 };
    let map = |out: &mut [T]| {
        let Ok(capacity) = i32::try_from(size_of_val(out) / unit) else {
            return 0;
        };
        // SAFETY: Both buffers live through the call. Lengths use the units required by the flags
        // (bytes for sort keys). The locale is null or a static null-terminated string.
        unsafe {
            LCMapStringEx(
                locale,
                flags,
                wide.as_ptr(),
                len,
                out.as_mut_ptr().cast(),
                capacity,
                ptr::null(),
                ptr::null(),
                0,
            )
        }
    };
    if heap_wide.is_empty() {
        let mut stack_out = [T::default(); STACK_OUT];
        let written = map(&mut stack_out);
        if written > 0 {
            let written = written as usize;
            return if written <= stack_out.len() {
                stack_out[..written].to_vec()
            } else {
                Vec::new()
            };
        }
        // SAFETY: `GetLastError` reads the calling thread's last-error code set by `LCMapStringEx`.
        let err = unsafe { GetLastError() };
        if err != ERROR_INSUFFICIENT_BUFFER {
            return Vec::new();
        }
    }
    let needed = usize::try_from(map(&mut [])).unwrap_or(0);
    if needed == 0 {
        return Vec::new();
    }
    let mut out = vec![T::default(); needed];
    let written = usize::try_from(map(&mut out)).unwrap_or(0);
    if written > out.len() {
        return Vec::new();
    }
    out.truncate(written);
    out
}

/// The artist in an album card's "Album • Artist • 2024", between type and year.
// shortcut: a four-digit artist without a year reads as one; Card has no artist.
pub fn album_artist(subtitle: &str) -> &str {
    let Some((_, rest)) = subtitle.split_once(DOT) else {
        return "";
    };
    match rest.rsplit_once(DOT) {
        Some((artist, tail)) if year(tail).is_some() => artist,
        None if year(rest).is_some() => "",
        _ => rest,
    }
}

pub fn track_section(title: &str, tracks: Vec<Track>, mode: QueueMode) -> Option<Section> {
    (!tracks.is_empty()).then(|| Section::Tracks {
        title: title.to_owned(),
        tracks,
        mode,
        numbered: false,
    })
}

pub fn card_section(title: &str, cards: Vec<Card>, layout: CardLayout) -> Option<Section> {
    (!cards.is_empty()).then(|| Section::Cards {
        title: title.to_owned(),
        cards,
        layout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_smallest_sufficient_thumbnail() {
        let thumbs = [(60, "a"), (226, "b"), (544, "c")];
        assert_eq!(fit_thumb(thumbs.into_iter(), 120).as_deref(), Some("b"));
        assert_eq!(fit_thumb(thumbs.into_iter(), 1000).as_deref(), Some("c"));
        assert_eq!(fit_thumb([].into_iter(), 120), None);
    }

    #[test]
    fn resizes_googleusercontent_and_ggpht_at_l80() {
        assert_eq!(
            resize_thumb("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj", 360),
            "https://lh3.googleusercontent.com/abc=w360-h360-l80-rj"
        );
        assert_eq!(
            resize_thumb("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj", 544),
            "https://lh3.googleusercontent.com/abc=w544-h544-l80-rj"
        );
        assert_eq!(
            resize_thumb("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj", 1080),
            "https://lh3.googleusercontent.com/abc=w1080-h1080-l80-rj"
        );
        assert_eq!(
            resize_thumb("https://yt3.ggpht.com/abc=s88", 512),
            "https://yt3.ggpht.com/abc=w512-h512-c-l80-rj"
        );
        assert_eq!(
            resize_thumb(
                "https://lh3.googleusercontent.com/abc=w120-h120-c-l90-rj",
                384
            ),
            "https://lh3.googleusercontent.com/abc=w384-h384-c-l80-rj"
        );
        assert_eq!(
            resize_thumb("https://lh3.googleusercontent.com/abc=h1200", 256),
            "https://lh3.googleusercontent.com/abc=w256-h256-l80-rj"
        );
        assert_eq!(
            resize_thumb("https://lh3.googleusercontent.com/abc=h2000-c", 640),
            "https://lh3.googleusercontent.com/abc=w640-h640-c-l80-rj"
        );
        assert_eq!(
            resize_thumb("//yt3.googleusercontent.com/abc=w60-h60-l90-rj", 128),
            "https://yt3.googleusercontent.com/abc=w128-h128-l80-rj"
        );
        assert!(is_fife_rewritable(
            "//yt3.googleusercontent.com/abc=w60-h60-l90-rj"
        ));
        assert!(is_fife_rewritable("https://yt3.ggpht.com/abc=s88"));
        for unchanged in [
            "https://i.ytimg.com/vi/x/hqdefault.jpg",
            "http://lh3.googleusercontent.com/abc=w60-h60",
            "https://evilgoogleusercontent.com/abc=w60-h60",
            "https://evilggpht.com/abc=s88",
            "https://lh3.googleusercontent.com/abc?size=w60",
            "https://lh3.googleusercontent.com/abc#frag=w60",
            "https://lh3.googleusercontent.com/abc=wide",
            "https://lh3.googleusercontent.com/abc=high",
        ] {
            assert!(!is_fife_rewritable(unchanged));
            assert_eq!(resize_thumb(unchanged, 360), unchanged);
            assert_eq!(cropped(unchanged, 360, 180), unchanged);
        }
    }

    #[test]
    fn sort_key_handles_stack_fast_path_and_long_fallback() {
        assert!(sort_key("").is_empty());
        assert!(sort_key("alpha") < sort_key("beta"));
        // 120 chars overflows the 256-byte sort-key stack buffer, exercising ERROR_INSUFFICIENT_BUFFER.
        let med_a = format!("{}a", "x".repeat(120));
        let med_b = format!("{}b", "x".repeat(120));
        assert!(sort_key(&med_a) < sort_key(&med_b));
        // > 128 UTF-16 code units exercises the heap UTF-16 input fallback.
        let long_a = format!("{}a", "y".repeat(160));
        let long_b = format!("{}b", "y".repeat(160));
        assert!(sort_key(&long_a) < sort_key(&long_b));
    }

    #[test]
    fn canonical_key_strips_fife_suffix_only_on_fife_hosts() {
        assert_eq!(
            canonical_key("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj"),
            "https://lh3.googleusercontent.com/abc"
        );
        assert_eq!(
            canonical_key("//yt3.ggpht.com/abc=s88-c-k-no"),
            "https://yt3.ggpht.com/abc"
        );
        assert_eq!(
            canonical_key("https://i.ytimg.com/vi/x/hqdefault.jpg?sqp=abc=1"),
            "https://i.ytimg.com/vi/x/hqdefault.jpg?sqp=abc=1"
        );
        assert_eq!(
            canonical_key("https://lh3.googleusercontent.com/abc?q=1"),
            "https://lh3.googleusercontent.com/abc?q=1"
        );
    }

    #[test]
    fn cropped_quantises_to_64px_max_2048_and_tiers_snap_cleanly() {
        assert_eq!(
            cropped(
                "https://yt3.googleusercontent.com/x=w120-h120-p-l90-rj",
                1440,
                600
            ),
            "https://yt3.googleusercontent.com/x=w1472-h640-p-l80-rj"
        );
        assert_eq!(
            cropped("https://yt3.ggpht.com/x=s176", 10, 5000),
            "https://yt3.ggpht.com/x=w64-h2048-p-l80-rj"
        );
        assert_eq!(
            cropped("https://lh3.googleusercontent.com/x=h500", 640, 256),
            "https://lh3.googleusercontent.com/x=w640-h256-p-l80-rj"
        );
        assert_eq!(snap_artwork_tier(48), SMALL_TIER);
        assert_eq!(snap_artwork_tier(64), SMALL_TIER);
        assert_eq!(snap_artwork_tier(65), 96);
        assert_eq!(snap_artwork_tier(112), 96);
        assert_eq!(snap_artwork_tier(113), CARD_TIER);
        assert_eq!(snap_artwork_tier(208), CARD_TIER);
        assert_eq!(snap_artwork_tier(209), 256);
        assert_eq!(snap_artwork_tier(288), 256);
        assert_eq!(snap_artwork_tier(289), 384);
        assert_eq!(snap_artwork_tier(416), 384);
        assert_eq!(snap_artwork_tier(417), PLAYER_TIER);
    }

    #[test]
    fn orders_albums_by_artist_then_title() {
        let card = |kind, id: &str, title: &str, subtitle: &str| Card {
            subtitle: subtitle.to_owned(),
            ..Card::bare(kind, id, title)
        };
        let album =
            |id: &str, subtitle: &str| card(CardKind::Album, id, &format!("Album {id}"), subtitle);
        fn ids(section: &Section) -> Vec<&str> {
            match section {
                Section::Cards { cards, .. } => cards.iter().map(|c| c.id.as_str()).collect(),
                Section::Tracks { .. } => Vec::new(),
            }
        }
        let others = card_section(
            "Albums for you",
            vec![album("z", "Album • Zed"), album("y", "Album • Abba")],
            CardLayout::Grid,
        );
        let albums = card_section(
            "Albums",
            vec![
                album("c", "Album • 2015"),
                album("d", "EP • Tame Impala • 2019"),
                album("a", "Single • Beck"),
                card(CardKind::Album, "j", "Vol 10", "Album • Beck"),
                card(CardKind::Album, "i", "Vol 2", "Album • Beck"),
                album("b", "Album • Tame Impala • 2015"),
                album("e", "Album • air • 1998"),
                card(CardKind::Playlist, "p", "Mix", "Playlist • Zed"),
                card(CardKind::Album, "g", "lemonade", "Album • BEYONCE"),
                card(CardKind::Album, "f", "Lemonade", "Album • Beyoncé • 2016"),
                album("h", "Album • Tyler, The Creator & Kali Uchis • 2017"),
            ],
            CardLayout::Grid,
        );
        let mut sections: Vec<Section> = albums.into_iter().chain(others).collect();
        sort_by_artist(&mut sections);
        assert_eq!(
            ids(&sections[1]),
            ["z", "y"],
            "only the first list of albums"
        );
        assert_eq!(
            ids(&sections[0]),
            ["e", "a", "i", "j", "g", "f", "b", "d", "h", "p", "c"],
            "by artist whatever the case or accents, then title with numbers by value, ties as \
             they came, a stray card too, and no artist last"
        );
    }
}
