//! Names as a match compares them, shared by Apple's, Spotify's and Tidal's
//! lookups: a wrong clip is worse than none, so only names that surely agree
//! match.

use std::collections::HashSet;

use icu_normalizer::DecomposingNormalizerBorrowed;

/// A song as a catalogue's search answers it, by the ID that catalogue asks
/// for next.
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub seconds: Option<f64>,
}

/// The IDs of the candidates that surely are the song, its album's first,
/// each once.
pub fn sure(
    candidates: &[Candidate],
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration: Option<u32>,
) -> Vec<String> {
    let title = normalised(title);
    let artist = normalised(artist);
    // A name of only symbols would match every other such name.
    if title.is_empty() || artist.is_empty() {
        return Vec::new();
    }
    let sure: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| {
            normalised(&candidate.name) == title
                && candidate
                    .artists
                    .iter()
                    .any(|name| credits(name).contains(&artist))
                && duration.is_none_or(|duration| {
                    candidate
                        .seconds
                        .is_some_and(|seconds| (seconds - f64::from(duration)).abs() <= 3.0)
                })
        })
        .collect();
    let album = album.map(self::album).filter(|album| !album.is_empty());
    let mut seen = HashSet::new();
    // On-album first; `seen` drops their second copy and the search's own repeats.
    sure.iter()
        .filter(|candidate| candidate.album.as_deref().map(self::album) == album)
        .chain(&sure)
        .filter(|candidate| seen.insert(candidate.id.as_str()))
        .map(|candidate| candidate.id.clone())
        .collect()
}

/// Lowercase, without accents, without Apple's " - Single" or " - EP", and
/// only letters and digits.
pub fn normalised(name: &str) -> String {
    let stripped = strip_release_suffix(name);
    if stripped.is_ascii() {
        let mut out = String::with_capacity(stripped.len());
        for b in stripped.bytes() {
            if b.is_ascii_alphanumeric() {
                out.push(b.to_ascii_lowercase() as char);
            }
        }
        return out;
    }
    // Decomposed, an accent is a mark of its own, which we drop here.
    let decomposed = DecomposingNormalizerBorrowed::new_nfd().normalize(stripped);
    let mut out = String::with_capacity(decomposed.len());
    for ch in decomposed.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            out.push(ch);
        }
    }
    out
}

/// An album's name as a match compares it; one of only symbols stays itself,
/// so "÷" matches only "÷".
pub fn album(name: &str) -> String {
    let stripped = strip_release_suffix(name);
    if stripped.is_ascii() {
        let mut plain = String::with_capacity(stripped.len());
        for b in stripped.bytes() {
            if b.is_ascii_alphanumeric() {
                plain.push(b.to_ascii_lowercase() as char);
            }
        }
        if plain.is_empty() {
            plain.extend(
                stripped
                    .trim()
                    .bytes()
                    .map(|b| b.to_ascii_lowercase() as char),
            );
        }
        return plain;
    }
    let folded = folded_unicode(stripped);
    let plain = alphanumeric(&folded);
    if plain.is_empty() {
        folded.trim().to_owned()
    } else {
        plain
    }
}

fn strip_release_suffix(name: &str) -> &str {
    let mut name = name.trim();
    for suffix in [" - Single", " - EP"] {
        if let Some(split) = name.len().checked_sub(suffix.len())
            && name.is_char_boundary(split)
            && name[split..].eq_ignore_ascii_case(suffix)
        {
            name = &name[..split];
        }
    }
    name
}

fn alphanumeric(folded: &str) -> String {
    folded.chars().filter(|c| c.is_alphanumeric()).collect()
}

fn folded_unicode(name: &str) -> String {
    // Decomposed, an accent is a mark of its own, which `normalised` drops.
    DecomposingNormalizerBorrowed::new_nfd()
        .normalize(name)
        .chars()
        .flat_map(char::to_lowercase)
        .collect()
}

/// The whole credit and each name it joins, never part of one, as "Low" in
/// "Flowers".
pub fn credits(name: &str) -> Vec<String> {
    std::iter::once(normalised(name))
        .chain(name.split([',', '&']).map(normalised))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_case_accents_and_symbols() {
        assert_eq!(normalised("Beyoncé"), "beyonce");
        assert_eq!(normalised("AC/DC"), "acdc");
        assert_eq!(normalised("Midnights - Single"), "midnights");
        assert_eq!(normalised("Midnights - single"), "midnights");
        assert_eq!(normalised("Red - EP"), "red");
        assert_eq!(normalised("Red - ep"), "red");
        assert_eq!(normalised("÷"), "");
        assert_eq!(album("÷"), "÷");
        assert_eq!(album(" ÷ - Single "), "÷");
        assert_eq!(album(" ÷ - single "), "÷");
        assert_eq!(album("★"), "★");
        assert_eq!(album("+"), "+");
        assert_eq!(album(" + - EP "), "+");
        assert_eq!(album("   "), "");
        assert_ne!(album("÷ (Deluxe)"), album("÷"));
    }

    #[test]
    fn credits_split_only_at_joins() {
        let credits = credits("Simon & Garfunkel, Low");
        assert!(credits.contains(&"simongarfunkellow".to_owned()));
        assert!(credits.contains(&"simon".to_owned()));
        assert!(credits.contains(&"garfunkel".to_owned()));
        assert!(credits.contains(&"low".to_owned()));
        assert!(!super::credits("Flowers").contains(&"low".to_owned()));
    }

    #[test]
    fn matches_only_the_song_its_album_first() {
        let remaster = "Song - Remastered 2009";
        let candidate = |id: &str, name: &str, artist: &str, album: &str, seconds| Candidate {
            id: id.into(),
            name: name.into(),
            artists: vec!["Guest".into(), artist.into()],
            album: Some(album.into()),
            seconds: Some(seconds),
        };
        let original = "Original Album";
        let found = [
            candidate(
                "compilation",
                "Song (Remastered 2009)",
                "The Band",
                "Greatest Hits",
                200.4,
            ),
            candidate("wrong-artist", remaster, "Other Band", original, 200.0),
            candidate("album", remaster, "The Band & Friend", original, 198.0),
            candidate("long", remaster, "The Band", original, 205.0),
            candidate("album", remaster, "The Band", original, 198.0),
            candidate("other-song", "Other Song", "The Band", original, 200.0),
        ];
        let on_album = sure(&found, remaster, "The Band", Some(original), Some(200));
        assert_eq!(on_album, ["album", "compilation"]);
        let any = sure(&found, remaster, "The Band", None, None);
        assert_eq!(any, ["compilation", "album", "long"]);
        assert!(sure(&found, "!!!", "The Band", None, None).is_empty());
    }
}
