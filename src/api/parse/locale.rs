//! Localised YouTube Music labels, counts, shelf titles and relative dates
//! across all 12 supported content languages.

use std::borrow::Cow;

use crate::i18n::{self, tr_noop};

/// A release's kind, independent of whichever language YouTube worded it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlbumType {
    Album,
    Ep,
    Single,
    Audiobook,
    Show,
}

impl AlbumType {
    /// English key for catalogue lookup.
    pub fn key(self) -> &'static str {
        match self {
            Self::Album => tr_noop!("Album"),
            Self::Ep => tr_noop!("EP"),
            Self::Single => tr_noop!("Single"),
            Self::Audiobook => tr_noop!("Audiobook"),
            Self::Show => tr_noop!("Podcast"),
        }
    }

    /// Label in the active app language.
    pub fn label(self) -> &'static str {
        i18n::text(self.key())
    }

    pub fn is_single_or_ep(self) -> bool {
        matches!(self, Self::Single | Self::Ep)
    }
}

/// Compact count decimal separator and unit exponents for a language.
#[derive(Debug, Clone, Copy)]
pub struct CompactNumberRule {
    pub decimal: char,
    pub units: &'static [(&'static str, u32)],
}

/// Unit of a relative episode age string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelativeUnit {
    Hour,
    Day,
    Week,
    Month,
    Year,
}

const SINGLES_SHELF_FRAGMENTS: &[&str] = &[
    "single",
    "シングル",
    "싱글",
    "单曲",
    "單曲",
    "sencillo",
    "singol",
    "сингл",
];

const SONG_COUNT_ASCII_SUBSTRINGS: &[&str] = &[];
const SONG_COUNT_NON_ASCII_SUBSTRINGS: &[&str] = &["曲", "곡", "首歌", "трек", "композиц"];
const VIEW_COUNT_ASCII_SUBSTRINGS: &[&str] = &["aufruf", "visualizza"];
const VIEW_COUNT_NON_ASCII_SUBSTRINGS: &[&str] = &[
    "回視聴",
    "조회수",
    "次观看",
    "觀看次數",
    "visualizaç",
    "просмотр",
    "görüntüleme",
];

const DEFAULT_UNITS: &[(&str, u32)] = &[("k", 3), ("m", 6), ("b", 9)];
const JA_UNITS: &[(&str, u32)] = &[("k", 3), ("m", 6), ("b", 9), ("万", 4), ("億", 8)];
const KO_UNITS: &[(&str, u32)] = &[
    ("k", 3),
    ("m", 6),
    ("b", 9),
    ("천", 3),
    ("만", 4),
    ("억", 8),
];
const ZH_HANS_UNITS: &[(&str, u32)] = &[("k", 3), ("m", 6), ("b", 9), ("万", 4), ("亿", 8)];
const ZH_HANT_UNITS: &[(&str, u32)] = &[("k", 3), ("m", 6), ("b", 9), ("萬", 4), ("億", 8)];
const ES_UNITS: &[(&str, u32)] = &[("k", 3), ("m", 6), ("b", 9), ("mil", 3)];
const DE_UNITS: &[(&str, u32)] = &[("tsd", 3), ("mio", 6), ("mrd", 9), ("k", 3), ("m", 6)];
const FR_UNITS: &[(&str, u32)] = &[("k", 3), ("m", 6), ("md", 9)];
const IT_UNITS: &[(&str, u32)] = &[("k", 3), ("mln", 6), ("mld", 9), ("mrd", 9)];
const PT_UNITS: &[(&str, u32)] = &[("mil", 3), ("mi", 6), ("bi", 9)];
const RU_UNITS: &[(&str, u32)] = &[("тыс", 3), ("млн", 6), ("млрд", 9)];
const TR_UNITS: &[(&str, u32)] = &[("b", 3), ("mn", 6), ("mr", 9)];

fn match_album_type(norm: &str) -> Option<AlbumType> {
    Some(match norm {
        "album" | "albums" | "アルバム" | "앨범" | "专辑" | "專輯" | "alben" | "álbum"
        | "álbumes" | "álbuns" | "альбом" | "альбомы" | "albüm" | "albümler" => {
            AlbumType::Album
        }
        "ep" | "eps" | "ep'ler" => AlbumType::Ep,
        "single" | "singles" | "シングル" | "싱글" | "单曲" | "單曲" | "sencillo" | "sencillos"
        | "singolo" | "singoli" | "сингл" | "синглы" | "single'lar" => AlbumType::Single,
        "audiobook"
        | "audiobooks"
        | "オーディオブック"
        | "오디오북"
        | "有声书"
        | "有聲書"
        | "hörbuch"
        | "hörbücher"
        | "audiolibro"
        | "audiolibros"
        | "livre audio"
        | "livres audio"
        | "audiolibri"
        | "audiolivro"
        | "audiolivros"
        | "аудиокнига"
        | "аудиокниги"
        | "sesli kitap"
        | "sesli kitaplar" => AlbumType::Audiobook,
        "show" | "shows" | "番組" | "프로그램" | "节目" | "節目" | "sendung" | "programa"
        | "émission" | "programma" | "шоу" | "program" => AlbumType::Show,
        _ => return None,
    })
}

fn is_extra_type_label(norm: &str) -> bool {
    matches!(
        norm,
        "song"
            | "video"
            | "episode"
            | "podcast"
            | "playlist"
            | "artist"
            | "profile"
            | "曲"
            | "動画"
            | "エピソード"
            | "ポッドキャスト"
            | "プレイリスト"
            | "アーティスト"
            | "プロフィール"
            | "노래"
            | "동영상"
            | "에피소드"
            | "팟캐스트"
            | "재생목록"
            | "아티스트"
            | "프로필"
            | "歌曲"
            | "视频"
            | "分集"
            | "播客"
            | "播放列表"
            | "音乐人"
            | "个人资料"
            | "影片"
            | "單集"
            | "播放清單"
            | "藝人"
            | "個人檔案"
            | "titel"
            | "folge"
            | "künstler"
            | "profil"
            | "canción"
            | "episodio"
            | "lista"
            | "artista"
            | "perfil"
            | "titre"
            | "chanson"
            | "vidéo"
            | "épisode"
            | "artiste"
            | "brano"
            | "profilo"
            | "música"
            | "vídeo"
            | "episódio"
            | "трек"
            | "песня"
            | "видео"
            | "выпуск"
            | "подкаст"
            | "плейлист"
            | "исполнитель"
            | "профиль"
            | "şarkı"
            | "parça"
            | "bölüm"
            | "oynatma listesi"
            | "sanatçı"
    )
}

fn is_song_count_word(word: &str) -> bool {
    matches!(
        word,
        "song"
            | "songs"
            | "track"
            | "tracks"
            | "titel"
            | "canción"
            | "canciones"
            | "titre"
            | "titres"
            | "brano"
            | "brani"
            | "música"
            | "músicas"
            | "şarkı"
            | "parça"
    )
}

fn is_view_count_word(word: &str) -> bool {
    matches!(word, "view" | "views" | "vista" | "vistas" | "vue" | "vues")
}

/// Release type from a label, using the strict English fast-path when `language == "en"`.
pub fn album_type(label: &str, language: &str) -> Option<AlbumType> {
    if language == "en" {
        let trimmed = label.trim();
        return if trimmed.eq_ignore_ascii_case("album") || trimmed.eq_ignore_ascii_case("albums") {
            Some(AlbumType::Album)
        } else if trimmed.eq_ignore_ascii_case("ep") {
            Some(AlbumType::Ep)
        } else if trimmed.eq_ignore_ascii_case("single") || trimmed.eq_ignore_ascii_case("singles")
        {
            Some(AlbumType::Single)
        } else if trimmed.eq_ignore_ascii_case("audiobook") {
            Some(AlbumType::Audiobook)
        } else if trimmed.eq_ignore_ascii_case("show") {
            Some(AlbumType::Show)
        } else {
            None
        };
    }
    match_album_type(&normalise(label))
}

/// Whether `text` is a type badge; strict and case-sensitive in English.
pub fn is_type_label(text: &str, language: &str) -> bool {
    if language == "en" {
        return matches!(
            text,
            "Song"
                | "Video"
                | "Episode"
                | "Podcast"
                | "Album"
                | "Single"
                | "EP"
                | "Playlist"
                | "Artist"
                | "Profile"
        );
    }
    let norm = normalise(text);
    is_extra_type_label(&norm) || match_album_type(&norm).is_some()
}

pub fn is_various_artists(name: &str) -> bool {
    matches!(
        normalise(name).as_ref(),
        "various artists"
            | "群星"
            | "オムニバス"
            | "ヴァリアス・アーティスト"
            | "varios artistas"
            | "artistes divers"
            | "artisti vari"
            | "vários artistas"
            | "разные исполнители"
            | "çeşitli sanatçılar"
    )
}

pub fn is_other_versions(title: &str) -> bool {
    matches!(
        normalise(title).as_ref(),
        "other versions"
            | "他のバージョン"
            | "다른 버전"
            | "其他版本"
            | "weitere versionen"
            | "otras versiones"
            | "autres versions"
            | "altre versioni"
            | "outras versões"
            | "другие версии"
            | "diğer versiyonlar"
    )
}

pub fn is_singles_shelf(title: &str) -> bool {
    let norm = normalise(title);
    SINGLES_SHELF_FRAGMENTS
        .iter()
        .any(|frag| norm.contains(frag))
}

/// Maps localised Home shelf titles back to Windows' canonical English slot names.
pub fn home_shelf_title(title: &str) -> Option<&'static str> {
    Some(match normalise(title).as_ref() {
        "listen again"
        | "speed dial"
        | "もう一度聴く"
        | "クイックアクセス"
        | "다시 듣기"
        | "스피드 다이얼"
        | "바로 듣기"
        | "再听一遍"
        | "再次收听"
        | "快速拨号"
        | "快捷播放"
        | "再聽一遍"
        | "再次收聽"
        | "快速撥號"
        | "nochmal anhören"
        | "noch einmal anhören"
        | "wieder anhören"
        | "kurzwahl"
        | "schnellzugriff"
        | "volver a escuchar"
        | "escuchar de nuevo"
        | "acceso rápido"
        | "réécouter"
        | "écouter à nouveau"
        | "accès rapide"
        | "riascolta"
        | "selezione rapida"
        | "accesso rapido"
        | "ouvir de novo"
        | "acesso rápido"
        | "послушать снова"
        | "быстрый доступ"
        | "tekrar dinle"
        | "hızlı erişim" => "Listen again",
        "song mixes"
        | "quick picks"
        | "start radio from a song"
        | "曲のミックス"
        | "クイックピック"
        | "曲からラジオを開始"
        | "노래 믹스"
        | "빠른 선곡"
        | "歌曲合辑"
        | "快速点播"
        | "歌曲合輯"
        | "快速點播"
        | "titel-mixe"
        | "song-mixe"
        | "kurzauswahl"
        | "mixes de canciones"
        | "selección rápida"
        | "mix de morceaux"
        | "sélection rapide"
        | "mix di brani"
        | "scelte rapide"
        | "mixes de músicas"
        | "escolhas rápidas"
        | "миксы песен"
        | "быстрые подборки"
        | "parça mixleri"
        | "hızlı seçimler" => "Song mixes",
        "forgotten favorites"
        | "懐かしのお気に入り"
        | "久しぶりのお気に入り"
        | "忘れかけていたお気に入り"
        | "懐かしいお気に入り"
        | "잊고 있던 애청곡"
        | "잊고 있던 즐겨찾기"
        | "久违的最爱"
        | "遗忘的挚爱"
        | "曾经的最爱"
        | "久違的最愛"
        | "遺忘的摯愛"
        | "曾經的最愛"
        | "vergessene favoriten"
        | "alte favoriten"
        | "favoritos olvidados"
        | "favoris oubliés"
        | "preferiti dimenticati"
        | "favoritos esquecidos"
        | "давно не слушали"
        | "забытые треки"
        | "unutulan favoriler" => "Forgotten favorites",
        "trending songs for you"
        | "おすすめの話題の曲"
        | "あなた向けの急上昇の曲"
        | "맞춤 인기 급상승 노래"
        | "为你推荐的流行歌曲"
        | "為你推薦的熱門歌曲"
        | "angesagte titel für dich"
        | "canciones en tendencia para ti"
        | "titres tendance pour vous"
        | "brani di tendenza per te"
        | "músicas em alta para você"
        | "песни в тренде для вас"
        | "size özel trend parçalar" => "Trending songs for you",
        "mixed for you"
        | "おすすめのミックス"
        | "あなたへのおすすめミックス"
        | "맞춤 믹스"
        | "为你打造的合辑"
        | "為你打造的合輯"
        | "für dich gemixt"
        | "mixes para ti"
        | "mixé pour vous"
        | "mix per te"
        | "mixes para você"
        | "миксы для вас"
        | "size özel mixler" => "Mixed for you",
        "fresh finds, old favorites"
        | "新しい発見とお気に入り"
        | "新着と定番"
        | "새로운 발견, 오랜 애청곡"
        | "新发现，老最爱"
        | "新發現，老最愛"
        | "neue funde, alte favoriten"
        | "nuevos hallazgos, viejos favoritos"
        | "découvertes et favoris"
        | "nuove scoperte, vecchi preferiti"
        | "novas descobertas, velhos favoritos"
        | "новое и любимое"
        | "yeni keşifler, eski favoriler" => "Fresh finds, old favorites",
        _ => return None,
    })
}

pub fn compact_number_rule(language: &str) -> CompactNumberRule {
    let (decimal, units) = match language {
        "ja" => ('.', JA_UNITS),
        "ko" => ('.', KO_UNITS),
        "zh-Hans" => ('.', ZH_HANS_UNITS),
        "zh-Hant" => ('.', ZH_HANT_UNITS),
        "es-419" => ('.', ES_UNITS),
        "de" => (',', DE_UNITS),
        "fr" => (',', FR_UNITS),
        "it" => (',', IT_UNITS),
        "pt" => (',', PT_UNITS),
        "ru" => (',', RU_UNITS),
        "tr" => (',', TR_UNITS),
        _ => ('.', DEFAULT_UNITS),
    };
    CompactNumberRule { decimal, units }
}

pub fn is_song_count(text: &str) -> bool {
    if !text.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let lowered = normalise(text);
    matches_count(
        &lowered,
        is_song_count_word,
        SONG_COUNT_ASCII_SUBSTRINGS,
        SONG_COUNT_NON_ASCII_SUBSTRINGS,
        false,
    ) && !matches_count(
        &lowered,
        is_view_count_word,
        VIEW_COUNT_ASCII_SUBSTRINGS,
        VIEW_COUNT_NON_ASCII_SUBSTRINGS,
        true,
    )
}

pub fn is_view_count(text: &str) -> bool {
    if !text.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let lowered = normalise(text);
    matches_count(
        &lowered,
        is_view_count_word,
        VIEW_COUNT_ASCII_SUBSTRINGS,
        VIEW_COUNT_NON_ASCII_SUBSTRINGS,
        true,
    )
}

/// Parses a localised relative age such as `"2d ago"`, `"4 日前"`, `"5 YIL ÖNCE"`.
pub fn relative_unit(text: &str, language: &str) -> Option<(u32, RelativeUnit)> {
    type UnitLookup = fn(&str) -> Option<RelativeUnit>;
    let (prefix, suffix, unit_kind): (Option<&str>, Option<&str>, UnitLookup) = match language {
        "en" => (None, Some(" ago"), |u| {
            Some(match u {
                "h" | "hr" | "hrs" | "hour" | "hours" => RelativeUnit::Hour,
                "d" | "day" | "days" => RelativeUnit::Day,
                "w" | "wk" | "wks" | "week" | "weeks" => RelativeUnit::Week,
                "mo" | "mos" | "month" | "months" => RelativeUnit::Month,
                "y" | "yr" | "yrs" | "year" | "years" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "ja" | "zh-Hans" | "zh-Hant" => (None, Some("前"), |u| {
            Some(match u {
                "時間" | "小时" | "小時" => RelativeUnit::Hour,
                "日" | "天" => RelativeUnit::Day,
                "週間" | "周" | "週" => RelativeUnit::Week,
                "か月" | "ヶ月" | "カ月" | "箇月" | "个月" | "個月" => {
                    RelativeUnit::Month
                }
                "年" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "ko" => (None, Some("전"), |u| {
            Some(match u {
                "시간" => RelativeUnit::Hour,
                "일" => RelativeUnit::Day,
                "주" | "주일" => RelativeUnit::Week,
                "개월" => RelativeUnit::Month,
                "년" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "de" => (Some("vor "), None, |u| {
            Some(match u {
                "std" | "stunde" | "stunden" => RelativeUnit::Hour,
                "tg" | "tag" | "tage" | "tagen" => RelativeUnit::Day,
                "wo" | "woche" | "wochen" => RelativeUnit::Week,
                "mon" | "monat" | "monate" | "monaten" => RelativeUnit::Month,
                "j" | "jahr" | "jahre" | "jahren" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "es-419" => (Some("hace "), None, |u| {
            Some(match u {
                "h" | "hora" | "horas" => RelativeUnit::Hour,
                "d" | "día" | "días" => RelativeUnit::Day,
                "sem" | "semana" | "semanas" => RelativeUnit::Week,
                "mes" | "meses" => RelativeUnit::Month,
                "año" | "años" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "fr" => (Some("il y a "), None, |u| {
            Some(match u {
                "h" | "heure" | "heures" => RelativeUnit::Hour,
                "j" | "jour" | "jours" => RelativeUnit::Day,
                "sem" | "semaine" | "semaines" => RelativeUnit::Week,
                "mois" => RelativeUnit::Month,
                "an" | "ans" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "it" => (None, Some(" fa"), |u| {
            Some(match u {
                "h" | "ora" | "ore" => RelativeUnit::Hour,
                "g" | "gg" | "giorno" | "giorni" => RelativeUnit::Day,
                "sett" | "settimana" | "settimane" => RelativeUnit::Week,
                "mese" | "mesi" => RelativeUnit::Month,
                "anno" | "anni" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "pt" => (Some("há "), None, |u| {
            Some(match u {
                "h" | "hora" | "horas" => RelativeUnit::Hour,
                "d" | "dia" | "dias" => RelativeUnit::Day,
                "sem" | "semana" | "semanas" => RelativeUnit::Week,
                "mês" | "meses" => RelativeUnit::Month,
                "ano" | "anos" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "ru" => (None, Some(" назад"), |u| {
            Some(match u {
                "ч" | "час" | "часа" | "часов" => RelativeUnit::Hour,
                "дн" | "день" | "дня" | "дней" => RelativeUnit::Day,
                "нед" | "неделя" | "неделю" | "недели" | "недель" => {
                    RelativeUnit::Week
                }
                "мес" | "месяц" | "месяца" | "месяцев" => RelativeUnit::Month,
                "г" | "год" | "года" | "лет" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        "tr" => (None, Some(" önce"), |u| {
            Some(match u {
                "sa" | "saat" => RelativeUnit::Hour,
                "gün" => RelativeUnit::Day,
                "hf" | "hafta" => RelativeUnit::Week,
                "ay" => RelativeUnit::Month,
                "yıl" | "sene" => RelativeUnit::Year,
                _ => return None,
            })
        }),
        _ => return None,
    };
    if !text.bytes().any(|b| b.is_ascii_digit()) {
        return None;
    }
    let lowered = normalise_in(text, language);
    if lowered.is_empty() {
        return None;
    }
    let plain = plain_spaces(&lowered);
    let mut rest = plain.as_ref();
    if let Some(prefix) = prefix {
        rest = rest.strip_prefix(prefix)?;
    }
    if let Some(suffix) = suffix {
        rest = rest.strip_suffix(suffix)?;
    }
    rest = rest.trim_matches(' ');
    let digit_end = rest
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if digit_end == 0 || digit_end > 4 {
        return None;
    }
    let amount: u32 = rest[..digit_end].parse().ok()?;
    let unit = rest[digit_end..]
        .trim_start_matches(' ')
        .trim_end_matches([' ', '.']);
    Some((amount, unit_kind(unit)?))
}

fn matches_count(
    lowered: &str,
    is_exact_word: fn(&str) -> bool,
    ascii_substrings: &[&str],
    non_ascii_substrings: &[&str],
    exact_after_digit: bool,
) -> bool {
    let first_digit = exact_after_digit
        .then(|| lowered.bytes().position(|b| b.is_ascii_digit()))
        .flatten();
    let mut chars = lowered.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if !c.is_alphabetic() {
            continue;
        }
        let mut end = start + c.len_utf8();
        while let Some(&(idx, next)) = chars.peek() {
            if !next.is_alphabetic() {
                break;
            }
            end = idx + next.len_utf8();
            chars.next();
        }
        let after_digit = !exact_after_digit || first_digit.is_some_and(|d| d < start);
        if after_digit && is_exact_word(&lowered[start..end]) {
            return true;
        }
    }
    ascii_substrings.iter().any(|sub| lowered.contains(sub))
        || (!lowered.is_ascii() && non_ascii_substrings.iter().any(|sub| lowered.contains(sub)))
}

pub(in crate::api) fn normalise(text: &str) -> Cow<'_, str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Cow::Borrowed("");
    }
    if trimmed.is_ascii() {
        return if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(trimmed.to_ascii_lowercase())
        } else {
            Cow::Borrowed(trimmed)
        };
    }
    if !trimmed
        .chars()
        .any(|c| c == '\u{0307}' || needs_lowercase(c))
    {
        return Cow::Borrowed(trimmed);
    }
    Cow::Owned(fold_combining_dot(trimmed.to_lowercase()))
}

pub(in crate::api) fn normalise_in<'a>(text: &'a str, language: &str) -> Cow<'a, str> {
    if language == "tr" {
        turkish_lowercase(text.trim())
    } else {
        normalise(text)
    }
}

fn needs_lowercase(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_uppercase()
    } else {
        let mut lower = c.to_lowercase();
        lower.next() != Some(c) || lower.next().is_some()
    }
}

/// Turkish lowercase maps `I` -> `ı` and `İ` -> `i`.
fn turkish_lowercase(text: &str) -> Cow<'_, str> {
    if !text.chars().any(needs_lowercase) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            'I' => out.push('ı'),
            'İ' => out.push('i'),
            _ => out.extend(c.to_lowercase()),
        }
    }
    Cow::Owned(out)
}

/// Drops combining dot above (`U+0307`) following `i`, produced by lowercasing Turkish `İ`.
fn fold_combining_dot(lowered: String) -> String {
    if !lowered.contains('\u{0307}') {
        return lowered;
    }
    let mut out = String::with_capacity(lowered.len());
    let mut prev_is_i = false;
    for c in lowered.chars() {
        if c == '\u{0307}' && prev_is_i {
            prev_is_i = false;
            continue;
        }
        out.push(c);
        prev_is_i = c == 'i';
    }
    out
}

pub(in crate::api) fn is_nbsp(c: char) -> bool {
    matches!(c, '\u{00A0}' | '\u{202F}')
}

/// Replaces non-breaking spaces with plain ASCII space when present.
pub(in crate::api) fn plain_spaces(text: &str) -> Cow<'_, str> {
    if !text.is_ascii() && text.contains(is_nbsp) {
        Cow::Owned(text.replace(is_nbsp, " "))
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_type_labels_are_strict_and_case_sensitive() {
        for label in [
            "Song", "Video", "Episode", "Podcast", "Album", "Single", "EP", "Playlist", "Artist",
            "Profile",
        ] {
            assert!(is_type_label(label, "en"), "{label}");
        }
        for not_label in ["song", "show", "albums", "video", "Album "] {
            assert!(!is_type_label(not_label, "en"), "{not_label}");
        }
        assert_eq!(album_type("Album", "en"), Some(AlbumType::Album));
        assert_eq!(album_type(" Singles ", "en"), Some(AlbumType::Single));
        assert_eq!(album_type("Show", "en"), Some(AlbumType::Show));
        assert_eq!(album_type("Singles & EPs", "en"), None);
        assert!(is_singles_shelf("Singles & EPs"));
    }

    #[test]
    fn normalise_borrows_when_already_clean() {
        assert!(matches!(normalise("album"), Cow::Borrowed("album")));
        assert!(matches!(normalise("  album  "), Cow::Borrowed("album")));
        assert!(matches!(normalise("アルバム"), Cow::Borrowed("アルバム")));
        assert!(matches!(normalise("músicas"), Cow::Borrowed("músicas")));
        assert!(matches!(normalise("Album"), Cow::Owned(ref s) if s == "album"));
        assert!(matches!(normalise("i\u{0307}"), Cow::Owned(ref s) if s == "i"));
        assert!(matches!(
            normalise_in("bölüm", "tr"),
            Cow::Borrowed("bölüm")
        ));
        assert!(matches!(
            normalise_in("5 YIL ÖNCE", "tr"),
            Cow::Owned(ref s) if s == "5 yıl önce"
        ));
    }

    #[test]
    fn recognises_all_twelve_languages() {
        for (lang, label, expected) in [
            ("en", "Album", AlbumType::Album),
            ("de", "Alben", AlbumType::Album),
            ("es-419", "Sencillo", AlbumType::Single),
            ("fr", "Livre audio", AlbumType::Audiobook),
            ("it", "Singolo", AlbumType::Single),
            ("ja", "アルバム", AlbumType::Album),
            ("ko", "싱글", AlbumType::Single),
            ("pt", "Álbuns", AlbumType::Album),
            ("ru", "Синглы", AlbumType::Single),
            ("tr", "Albümler", AlbumType::Album),
            ("zh-Hans", "单曲", AlbumType::Single),
            ("zh-Hant", "單曲", AlbumType::Single),
        ] {
            assert_eq!(album_type(label, lang), Some(expected), "{lang}: {label}");
            assert!(is_type_label(label, lang), "{lang}: {label}");
        }

        assert!(is_other_versions("DİĞER VERSİYONLAR"));
        assert!(is_other_versions("他のバージョン"));
        assert!(is_various_artists("群星"));
        assert!(!is_various_artists("Raznye"));
        assert!(is_various_artists("Разные исполнители"));

        assert_eq!(home_shelf_title("もう一度聴く"), Some("Listen again"));
        assert_eq!(home_shelf_title("Speed dial"), Some("Listen again"));
        assert_eq!(home_shelf_title("曲のミックス"), Some("Song mixes"));
        assert_eq!(
            home_shelf_title("Vergessene Favoriten"),
            Some("Forgotten favorites")
        );
        assert_eq!(home_shelf_title("맞춤 믹스"), Some("Mixed for you"));
    }

    #[test]
    fn distinguishes_song_and_view_counts_without_false_positives() {
        assert!(is_song_count("12 songs"));
        assert!(is_song_count("492 tracks"));
        assert!(is_song_count("1,204 曲"));
        assert!(is_song_count("12곡"));
        assert!(!is_song_count("6.2M views"));
        assert!(!is_song_count("Soundtrack 2024"));
        assert!(!is_song_count("Songbird 2"));
        assert!(is_view_count("267K views"));
        assert!(is_view_count("4.2万回視聴"));
        assert!(is_view_count("42\u{00A0}тыс. просмотров"));
        assert!(!is_view_count("Preview"));
        assert!(!is_view_count("Buena Vista 1"));
    }

    #[test]
    fn parses_relative_units_across_languages() {
        assert_eq!(relative_unit("2d ago", "en"), Some((2, RelativeUnit::Day)));
        assert_eq!(relative_unit("5m ago", "en"), None, "ambiguous m skipped");
        assert_eq!(relative_unit("4 日前", "ja"), Some((4, RelativeUnit::Day)));
        assert_eq!(relative_unit("1일 전", "ko"), Some((1, RelativeUnit::Day)));
        assert_eq!(
            relative_unit("7小时前", "zh-Hans"),
            Some((7, RelativeUnit::Hour))
        );
        assert_eq!(
            relative_unit("vor 2 Tagen", "de"),
            Some((2, RelativeUnit::Day))
        );
        assert_eq!(
            relative_unit("il y a 1 j", "fr"),
            Some((1, RelativeUnit::Day))
        );
        assert_eq!(
            relative_unit("1 дн. назад", "ru"),
            Some((1, RelativeUnit::Day))
        );
        assert_eq!(
            relative_unit("5 YIL ÖNCE", "tr"),
            Some((5, RelativeUnit::Year))
        );
        assert_eq!(
            relative_unit("hace 1 día", "es-419"),
            Some((1, RelativeUnit::Day))
        );
        assert_eq!(relative_unit("1 g fa", "it"), Some((1, RelativeUnit::Day)));
        assert_eq!(
            relative_unit("há 1 dia", "pt"),
            Some((1, RelativeUnit::Day))
        );
    }
}
