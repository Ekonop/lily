//! Native jewel-tone colour worlds, stage backdrops and anti-aliased visualisations for Replay Story.

use std::{f32::consts::PI, sync::OnceLock};

use slint::{Color, Rgba8Pixel, SharedPixelBuffer};

use crate::{
    api, images,
    lru::LruCache,
    settings::{Daypart, ListeningEra, ReplayStorySlide, ReplayYearStory},
};

/// Pixel dimensions for live stage backdrops (9:16 portrait, upscaled smoothly by GPU).
pub(super) const LIVE_BACKDROP_W: u32 = 270;
pub(super) const LIVE_BACKDROP_H: u32 = 480;
/// Pixel dimensions for the angled live cover crate mosaic so tilted sleeves stay crisp.
pub(super) const LIVE_COVER_W: u32 = 360;
pub(super) const LIVE_COVER_H: u32 = 640;
/// Full 9:16 export resolution at 3x scale over 360x640 logical points.
pub(super) const EXPORT_W: u32 = 1080;
pub(super) const EXPORT_H: u32 = 1920;

const PALETTE_CACHE_CAP: usize = 12;
const GRAIN_EDGE: usize = 128;

/// Music-native ambient backdrop motif paired with each Replay slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MotifStyle {
    AcousticArcs,
    Soundwaves,
    SpectrumGrid,
    PrismHalo,
}

/// Normalised sRGB colour in `[0.0, 1.0]` for lossless palette blending.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Rgb {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl Rgb {
    pub const WHITE: Self = Self::new(1.0, 1.0, 1.0);
    pub const BLACK: Self = Self::new(0.0, 0.0, 0.0);
    /// Deep charcoal-indigo ink shared across light pearl chrome and Listener Profile.
    pub const LIGHT_INK: Self = Self::new(0.11, 0.08, 0.20);
    pub const LIGHT_SECONDARY: Self = Self::new(0.30, 0.25, 0.42);
    #[cfg(test)]
    pub const LILY_FALLBACK: Self = Self::new(0.84, 0.36, 0.69);

    #[inline]
    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b }
    }

    /// Blends `self` with `other` keeping `weight` of `self` and `1 - weight` of `other`.
    #[inline]
    pub fn mix(self, other: Self, weight: f32) -> Self {
        let inv = 1.0 - weight;
        Self {
            r: (self.r * weight + other.r * inv).clamp(0.0, 1.0),
            g: (self.g * weight + other.g * inv).clamp(0.0, 1.0),
            b: (self.b * weight + other.b * inv).clamp(0.0, 1.0),
        }
    }

    #[inline]
    pub fn from_color(c: Color) -> Self {
        Self {
            r: f32::from(c.red()) / 255.0,
            g: f32::from(c.green()) / 255.0,
            b: f32::from(c.blue()) / 255.0,
        }
    }

    #[inline]
    pub fn to_color(self) -> Color {
        Color::from_rgb_u8(to_u8(self.r), to_u8(self.g), to_u8(self.b))
    }

    #[inline]
    pub fn with_alpha(self, alpha: f32) -> Color {
        Color::from_argb_u8(to_u8(alpha), to_u8(self.r), to_u8(self.g), to_u8(self.b))
    }
}

#[inline]
fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Default vivid four-hue harmonic ramp used for chapters and dayparts.
const DEFAULT_CHAPTER_RAMP: [Rgb; 4] = [
    Rgb::new(0.36, 0.95, 0.80),
    Rgb::new(1.00, 0.50, 0.58),
    Rgb::new(1.00, 0.80, 0.36),
    Rgb::new(0.54, 0.74, 1.00),
];

/// Resolved jewel-tone or iridescent pearl palette for one Replay slide.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StoryPalette {
    pub is_light_chrome: bool,
    pub accent: Rgb,
    pub secondary_accent: Rgb,
    pub glow: Rgb,
    pub text: Rgb,
    pub text_secondary: Rgb,
    pub mesh: [Rgb; 16],
    pub motif: MotifStyle,
    pub chapter_ramp: [Rgb; 4],
}

impl StoryPalette {
    pub fn resolved(
        slide: ReplayStorySlide,
        vivid_artwork: Option<Rgb>,
        fallback_accent: Rgb,
    ) -> Self {
        let world = World::for_slide(slide);
        let hint = vivid_artwork.or((slide == ReplayStorySlide::Cover).then_some(fallback_accent));
        let accent = infuse_accent(world.accent, hint, world.is_light_chrome, 0.18);
        let secondary_accent =
            infuse_accent(world.secondary_accent, hint, world.is_light_chrome, 0.14);
        let glow = infuse_glow(world.glow, vivid_artwork, world.is_light_chrome);
        let mesh = infuse_mesh(world.mesh, vivid_artwork, world.is_light_chrome);
        let (text, text_secondary) = if world.is_light_chrome {
            (Rgb::LIGHT_INK, Rgb::LIGHT_SECONDARY)
        } else {
            (Rgb::WHITE, Rgb::WHITE.mix(Rgb::BLACK, 0.76))
        };
        Self {
            is_light_chrome: world.is_light_chrome,
            accent,
            secondary_accent,
            glow,
            text,
            text_secondary,
            mesh,
            motif: world.motif,
            chapter_ramp: world.chapter_ramp,
        }
    }

    /// A slide's chapter ramp, which never depends on artwork.
    pub fn ramp_for(slide: ReplayStorySlide) -> [Rgb; 4] {
        World::for_slide(slide).chapter_ramp
    }

    #[inline]
    pub fn chapter_tint(&self, index: usize) -> Rgb {
        self.chapter_ramp[index % self.chapter_ramp.len()]
    }

    #[inline]
    pub fn text_color(&self) -> Color {
        self.text.to_color()
    }

    #[inline]
    pub fn text_secondary_color(&self) -> Color {
        if self.is_light_chrome {
            self.text_secondary.to_color()
        } else {
            Rgb::WHITE.with_alpha(0.76)
        }
    }

    #[inline]
    pub fn accent_color(&self) -> Color {
        self.accent.to_color()
    }

    #[inline]
    pub fn secondary_accent_color(&self) -> Color {
        self.secondary_accent.to_color()
    }

    #[inline]
    pub fn hairline_color(&self) -> Color {
        if self.is_light_chrome {
            self.text.with_alpha(0.14)
        } else {
            Rgb::WHITE.with_alpha(0.18)
        }
    }

    #[inline]
    pub fn card_surface_color(&self) -> Color {
        if self.is_light_chrome {
            Rgb::WHITE.with_alpha(0.74)
        } else {
            Rgb::WHITE.with_alpha(0.09)
        }
    }

    #[inline]
    pub fn bar_track_rgba(&self) -> (Rgb, f32) {
        if self.is_light_chrome {
            (self.text, 0.12)
        } else {
            (Rgb::WHITE, 0.16)
        }
    }

    /// Canonical cover URL driving each slide's subtle artwork colour infusion.
    pub fn anchor_artwork_url(slide: ReplayStorySlide, story: &ReplayYearStory) -> Option<&str> {
        let year_anchor = || {
            story
                .top_songs
                .first()
                .and_then(|s| s.thumbnail.as_deref())
                .or_else(|| {
                    story
                        .top_albums
                        .first()
                        .and_then(|a| a.thumbnail.as_deref())
                })
                .or_else(|| story.collage_thumbnails.first().map(String::as_str))
        };
        match slide {
            ReplayStorySlide::Cover
            | ReplayStorySlide::Totals
            | ReplayStorySlide::Consistency
            | ReplayStorySlide::Rhythm
            | ReplayStorySlide::Persona
            | ReplayStorySlide::Finale => year_anchor(),
            ReplayStorySlide::FirstPlay => story
                .opening_track
                .as_ref()
                .and_then(|o| o.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::TopSongs => story
                .top_songs
                .first()
                .and_then(|s| s.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::TopArtists => story
                .top_artists
                .first()
                .and_then(|a| a.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::TopAlbums => story
                .top_albums
                .first()
                .and_then(|a| a.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::MonthlyArc => story
                .busiest_month_index
                .and_then(|i| story.months.get(i))
                .and_then(|m| m.top_track.as_ref())
                .and_then(|t| t.thumbnail.as_deref())
                .or_else(year_anchor),
            ReplayStorySlide::BiggestDay => story
                .biggest_day
                .as_ref()
                .and_then(|b| b.top_track.as_ref())
                .and_then(|t| t.thumbnail.as_deref())
                .or_else(year_anchor),
        }
    }
}

struct World {
    is_light_chrome: bool,
    motif: MotifStyle,
    accent: Rgb,
    secondary_accent: Rgb,
    glow: Rgb,
    chapter_ramp: [Rgb; 4],
    mesh: [Rgb; 16],
}

impl World {
    #[allow(clippy::too_many_arguments)]
    fn dark(
        motif: MotifStyle,
        accent: Rgb,
        secondary_accent: Rgb,
        glow: Rgb,
        chapter_ramp: [Rgb; 4],
        tl: Rgb,
        tr: Rgb,
        bloom: Rgb,
        mid: Rgb,
        deep: Rgb,
    ) -> Self {
        let mesh = [
            tl,
            tl.mix(bloom, 0.48),
            tr.mix(bloom, 0.52),
            tr,
            tl.mix(mid, 0.45),
            bloom,
            bloom.mix(mid, 0.62),
            tr.mix(deep, 0.55),
            mid.mix(deep, 0.62),
            mid,
            bloom.mix(deep, 0.42),
            deep.mix(mid, 0.72),
            deep.mix(mid, 0.68),
            deep.mix(bloom, 0.74),
            deep,
            deep.mix(tl, 0.80),
        ];
        Self {
            is_light_chrome: false,
            motif,
            accent,
            secondary_accent,
            glow,
            chapter_ramp,
            mesh,
        }
    }

    fn for_slide(slide: ReplayStorySlide) -> Self {
        let c = Rgb::new;
        match slide {
            ReplayStorySlide::Cover => Self::dark(
                MotifStyle::PrismHalo,
                c(0.96, 0.58, 0.88),
                c(0.68, 0.50, 1.00),
                c(0.88, 0.28, 0.72),
                DEFAULT_CHAPTER_RAMP,
                c(0.14, 0.06, 0.30),
                c(0.36, 0.10, 0.44),
                c(0.58, 0.14, 0.48),
                c(0.34, 0.10, 0.52),
                c(0.06, 0.04, 0.16),
            ),
            ReplayStorySlide::Totals => Self::dark(
                MotifStyle::Soundwaves,
                c(0.36, 0.88, 1.00),
                c(0.48, 0.68, 1.00),
                c(0.14, 0.66, 0.96),
                DEFAULT_CHAPTER_RAMP,
                c(0.05, 0.16, 0.48),
                c(0.05, 0.34, 0.62),
                c(0.08, 0.40, 0.74),
                c(0.05, 0.30, 0.52),
                c(0.03, 0.08, 0.24),
            ),
            ReplayStorySlide::FirstPlay => Self::dark(
                MotifStyle::AcousticArcs,
                c(1.00, 0.66, 0.62),
                c(1.00, 0.46, 0.64),
                c(0.90, 0.28, 0.42),
                DEFAULT_CHAPTER_RAMP,
                c(0.30, 0.05, 0.16),
                c(0.48, 0.14, 0.24),
                c(0.62, 0.18, 0.30),
                c(0.46, 0.14, 0.22),
                c(0.16, 0.03, 0.10),
            ),
            ReplayStorySlide::TopSongs => Self::dark(
                MotifStyle::Soundwaves,
                c(0.94, 0.56, 1.00),
                c(1.00, 0.42, 0.80),
                c(0.76, 0.24, 0.94),
                DEFAULT_CHAPTER_RAMP,
                c(0.18, 0.07, 0.50),
                c(0.42, 0.10, 0.58),
                c(0.54, 0.14, 0.68),
                c(0.30, 0.10, 0.56),
                c(0.09, 0.04, 0.26),
            ),
            ReplayStorySlide::TopArtists => Self::dark(
                MotifStyle::SpectrumGrid,
                c(1.00, 0.82, 0.42),
                c(1.00, 0.62, 0.26),
                c(0.92, 0.56, 0.14),
                DEFAULT_CHAPTER_RAMP,
                c(0.22, 0.11, 0.05),
                c(0.40, 0.20, 0.06),
                c(0.54, 0.30, 0.08),
                c(0.36, 0.18, 0.06),
                c(0.13, 0.07, 0.04),
            ),
            ReplayStorySlide::TopAlbums => Self::dark(
                MotifStyle::AcousticArcs,
                c(0.44, 0.96, 0.76),
                c(0.24, 0.84, 0.68),
                c(0.12, 0.74, 0.52),
                DEFAULT_CHAPTER_RAMP,
                c(0.03, 0.22, 0.16),
                c(0.06, 0.36, 0.28),
                c(0.08, 0.44, 0.34),
                c(0.05, 0.30, 0.24),
                c(0.02, 0.12, 0.10),
            ),
            ReplayStorySlide::MonthlyArc => Self::dark(
                MotifStyle::Soundwaves,
                c(0.40, 0.96, 0.88),
                c(0.36, 0.78, 1.00),
                c(0.14, 0.78, 0.76),
                DEFAULT_CHAPTER_RAMP,
                c(0.03, 0.20, 0.30),
                c(0.06, 0.38, 0.44),
                c(0.08, 0.44, 0.48),
                c(0.05, 0.28, 0.40),
                c(0.03, 0.11, 0.20),
            ),
            ReplayStorySlide::BiggestDay => Self::dark(
                MotifStyle::AcousticArcs,
                c(1.00, 0.70, 0.44),
                c(1.00, 0.42, 0.42),
                c(0.94, 0.32, 0.20),
                DEFAULT_CHAPTER_RAMP,
                c(0.40, 0.05, 0.13),
                c(0.54, 0.16, 0.12),
                c(0.64, 0.20, 0.14),
                c(0.46, 0.11, 0.14),
                c(0.20, 0.04, 0.08),
            ),
            ReplayStorySlide::Rhythm => Self::dark(
                MotifStyle::SpectrumGrid,
                c(0.62, 0.80, 1.00),
                c(0.72, 0.62, 1.00),
                c(0.34, 0.52, 0.98),
                [
                    c(0.66, 0.62, 1.00),
                    c(1.00, 0.80, 0.44),
                    c(0.42, 0.88, 1.00),
                    c(0.98, 0.54, 0.82),
                ],
                c(0.07, 0.09, 0.28),
                c(0.12, 0.18, 0.46),
                c(0.18, 0.26, 0.58),
                c(0.12, 0.14, 0.42),
                c(0.05, 0.06, 0.20),
            ),
            ReplayStorySlide::Consistency => Self::dark(
                MotifStyle::Soundwaves,
                c(0.86, 0.66, 1.00),
                c(0.98, 0.50, 0.82),
                c(0.68, 0.28, 0.86),
                DEFAULT_CHAPTER_RAMP,
                c(0.22, 0.06, 0.34),
                c(0.38, 0.10, 0.46),
                c(0.48, 0.15, 0.54),
                c(0.34, 0.10, 0.42),
                c(0.12, 0.04, 0.22),
            ),
            ReplayStorySlide::Persona => Self {
                is_light_chrome: true,
                motif: MotifStyle::PrismHalo,
                accent: c(0.58, 0.15, 0.62),
                secondary_accent: c(0.34, 0.20, 0.78),
                glow: c(0.84, 0.56, 0.94),
                chapter_ramp: [
                    c(0.66, 0.16, 0.64),
                    c(0.18, 0.40, 0.82),
                    c(0.82, 0.26, 0.36),
                    c(0.08, 0.56, 0.48),
                ],
                mesh: [
                    c(0.98, 0.95, 0.99),
                    c(0.93, 0.87, 0.99),
                    c(0.98, 0.91, 0.95),
                    c(0.99, 0.95, 0.92),
                    c(0.93, 0.91, 0.99),
                    c(0.99, 0.97, 1.00),
                    c(0.95, 0.88, 0.98),
                    c(0.99, 0.92, 0.94),
                    c(0.90, 0.94, 0.99),
                    c(0.96, 0.92, 0.99),
                    c(0.99, 0.94, 0.95),
                    c(0.98, 0.92, 0.89),
                    c(0.93, 0.95, 0.99),
                    c(0.94, 0.90, 0.98),
                    c(0.97, 0.92, 0.96),
                    c(0.99, 0.96, 0.93),
                ],
            },
            ReplayStorySlide::Finale => Self {
                is_light_chrome: false,
                motif: MotifStyle::PrismHalo,
                accent: c(0.98, 0.64, 0.92),
                secondary_accent: c(1.00, 0.74, 0.58),
                glow: c(0.88, 0.30, 0.74),
                chapter_ramp: DEFAULT_CHAPTER_RAMP,
                mesh: [
                    c(0.10, 0.07, 0.28),
                    c(0.36, 0.12, 0.48),
                    c(0.56, 0.14, 0.50),
                    c(0.24, 0.08, 0.38),
                    c(0.20, 0.09, 0.44),
                    c(0.58, 0.16, 0.52),
                    c(0.60, 0.20, 0.42),
                    c(0.38, 0.12, 0.36),
                    c(0.14, 0.08, 0.34),
                    c(0.42, 0.14, 0.46),
                    c(0.56, 0.22, 0.34),
                    c(0.30, 0.11, 0.28),
                    c(0.07, 0.05, 0.20),
                    c(0.18, 0.07, 0.28),
                    c(0.28, 0.10, 0.26),
                    c(0.12, 0.06, 0.20),
                ],
            },
        }
    }
}

/// Blends up to 18% of vibrant cover colour into the accent while preserving contrast.
fn infuse_accent(base: Rgb, artwork: Option<Rgb>, light: bool, weight: f32) -> Rgb {
    let Some(art) = artwork else {
        return base;
    };
    let target = if light {
        Rgb::from_color(images::readable(art.to_color(), true))
    } else {
        art.mix(Rgb::WHITE, 0.68)
    };
    let mixed = base.mix(target, 1.0 - weight);
    if light {
        Rgb::from_color(images::readable(mixed.to_color(), true))
    } else {
        mixed
    }
}

fn infuse_glow(base: Rgb, artwork: Option<Rgb>, light: bool) -> Rgb {
    let Some(art) = artwork else {
        return base;
    };
    let weight = if light { 0.14 } else { 0.22 };
    let tinted = if light {
        art.mix(Rgb::WHITE, 0.45)
    } else {
        art
    };
    base.mix(tinted, 1.0 - weight)
}

fn infuse_mesh(mut mesh: [Rgb; 16], artwork: Option<Rgb>, light: bool) -> [Rgb; 16] {
    let Some(art) = artwork else {
        return mesh;
    };
    let tint = if light {
        art.mix(Rgb::WHITE, 0.18)
    } else {
        art.mix(Rgb::BLACK, 0.56)
    };
    for (idx, cell) in mesh.iter_mut().enumerate() {
        let row = idx / 4;
        let col = idx % 4;
        let focal = (row == 1 || row == 2) && (col == 1 || col == 2);
        let weight = match (light, focal) {
            (true, true) => 0.08,
            (true, false) => 0.04,
            (false, true) => 0.20,
            (false, false) => 0.12,
        };
        *cell = cell.mix(tint, 1.0 - weight);
    }
    mesh
}

/// Bounded 12-entry LRU caching extracted vivid artwork colours keyed by canonical URL.
pub(super) struct StoryPaletteCache {
    entries: LruCache<String, Option<Rgb>>,
}

impl Default for StoryPaletteCache {
    fn default() -> Self {
        Self {
            entries: LruCache::new(PALETTE_CACHE_CAP),
        }
    }
}

impl StoryPaletteCache {
    pub fn contains(&self, url: &str) -> bool {
        self.entries.peek(&api::canonical_key(url)).is_some()
    }

    pub fn insert(&mut self, url: &str, vivid: Option<Rgb>) -> bool {
        let key = api::canonical_key(url);
        let changed = self.entries.peek(&key).copied() != Some(vivid);
        self.entries.set(key, vivid);
        changed
    }

    pub fn vivid_for(&mut self, url: Option<&str>) -> Option<Rgb> {
        let url = url.filter(|u| !u.is_empty())?;
        self.entries
            .get(&api::canonical_key(url))
            .copied()
            .flatten()
    }

    pub fn palette(
        &mut self,
        slide: ReplayStorySlide,
        story: &ReplayYearStory,
        fallback_accent: Rgb,
    ) -> StoryPalette {
        let anchor = StoryPalette::anchor_artwork_url(slide, story);
        let vivid = self.vivid_for(anchor);
        StoryPalette::resolved(slide, vivid, fallback_accent)
    }
}

/// Extracts the vivid colour used for jewel-tone infusion from decoded RGBA pixels.
pub(super) fn extract_vivid_from_rgba(pixels: &SharedPixelBuffer<Rgba8Pixel>) -> Option<Rgb> {
    images::accent_from_rgba(pixels)
        .and_then(images::vivid)
        .map(Rgb::from_color)
}

/// Deterministic 128x128 monochrome xorshift64* micro-grain tile shared for the app session.
fn grain_tile() -> &'static [u8; GRAIN_EDGE * GRAIN_EDGE] {
    static TILE: OnceLock<[u8; GRAIN_EDGE * GRAIN_EDGE]> = OnceLock::new();
    TILE.get_or_init(|| {
        let mut out = [0u8; GRAIN_EDGE * GRAIN_EDGE];
        let mut seed: u64 = 0x517c_c1b7_2722_0a95;
        for byte in &mut out {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            *byte = (seed.wrapping_mul(2_685_821_657_736_338_717) >> 56) as u8;
        }
        out
    })
}

/// Computes cubic B-spline axis weights across 4 mesh stops for `len` output samples.
fn bspline_axis(len: usize) -> Vec<[f32; 4]> {
    let denom = len.saturating_sub(1).max(1) as f32;
    (0..len)
        .map(|v| {
            let u = v as f32 / denom * 3.0;
            let mut weights = [0.0f32; 4];
            for k in -1..=4i32 {
                let x = (u - k as f32).abs();
                let weight = if x < 1.0 {
                    (4.0 - 6.0 * x * x + 3.0 * x * x * x) / 6.0
                } else {
                    (2.0 - x).max(0.0).powi(3) / 6.0
                };
                weights[k.clamp(0, 3) as usize] += weight;
            }
            weights
        })
        .collect()
}

/// Renders the opaque 4x4 B-spline stage backdrop with dual blooms, vector motif and grain.
pub(super) fn render_backdrop(
    palette: &StoryPalette,
    width: u32,
    height: u32,
    show_texture: bool,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    let pixels = buf.make_mut_slice();

    let x_weights = bspline_axis(w);
    let y_weights = bspline_axis(h);

    // Separable Pass 1: interpolate the 4 mesh columns across each of the 4 rows.
    let mut horiz = vec![[0.0f32; 3]; 4 * w];
    for mr in 0..4 {
        let mrow = &palette.mesh[mr * 4..(mr + 1) * 4];
        let out_row = &mut horiz[mr * w..(mr + 1) * w];
        for (x, out) in out_row.iter_mut().enumerate() {
            let wx = x_weights[x];
            *out = [
                wx[0] * mrow[0].r + wx[1] * mrow[1].r + wx[2] * mrow[2].r + wx[3] * mrow[3].r,
                wx[0] * mrow[0].g + wx[1] * mrow[1].g + wx[2] * mrow[2].g + wx[3] * mrow[3].g,
                wx[0] * mrow[0].b + wx[1] * mrow[1].b + wx[2] * mrow[2].b + wx[3] * mrow[3].b,
            ];
        }
    }

    let grain = grain_tile();
    let grain_alpha = if !show_texture {
        0.0
    } else if palette.is_light_chrome {
        0.022f32
    } else {
        0.032f32
    };
    let wf = w as f32;
    let hf = h as f32;
    let scale = wf / 360.0;
    let light = palette.is_light_chrome;

    // Precompute radial bloom centres and radii in pixel coordinates.
    let (b1_cx, b1_cy, b1_r0, b1_r1, b1_col, b1_a0, b1_a1) = if light {
        (
            wf * 0.50,
            hf * 0.28,
            12.0 * scale,
            340.0 * scale,
            Rgb::WHITE,
            0.42f32,
            0.14f32,
        )
    } else {
        (
            wf * 0.52,
            hf * 0.30,
            14.0 * scale,
            350.0 * scale,
            palette.glow,
            0.28f32,
            0.09f32,
        )
    };
    let (b2_cx, b2_cy, b2_r0, b2_r1) = (wf * 0.85, hf * 0.14, 8.0 * scale, 280.0 * scale);
    let b1_inv_span = 1.0 / (b1_r1 - b1_r0).max(1.0);
    let b2_inv_span = 1.0 / (b2_r1 - b2_r0).max(1.0);

    // Separable Pass 2: vertical B-spline + bloom + vertical vignette + micro-grain in one sweep.
    for y in 0..h {
        let wy = y_weights[y];
        let yf = y as f32;
        let y_frac = yf / hf;
        let dy1 = yf - b1_cy;
        let dy1_sq = dy1 * dy1;
        let dy2 = yf - b2_cy;
        let dy2_sq = dy2 * dy2;
        let vignette = if light {
            0.0
        } else if y_frac <= 0.38 {
            lerp(0.22, 0.02, y_frac / 0.38)
        } else {
            lerp(0.02, 0.32, (y_frac - 0.38) / 0.62)
        };
        let grain_row = &grain[(y & (GRAIN_EDGE - 1)) * GRAIN_EDGE..][..GRAIN_EDGE];
        let dst_row = &mut pixels[y * w..(y + 1) * w];

        for (x, pixel) in dst_row.iter_mut().enumerate() {
            let mut r = wy[0] * horiz[x][0]
                + wy[1] * horiz[w + x][0]
                + wy[2] * horiz[2 * w + x][0]
                + wy[3] * horiz[3 * w + x][0];
            let mut g = wy[0] * horiz[x][1]
                + wy[1] * horiz[w + x][1]
                + wy[2] * horiz[2 * w + x][1]
                + wy[3] * horiz[3 * w + x][1];
            let mut b = wy[0] * horiz[x][2]
                + wy[1] * horiz[w + x][2]
                + wy[2] * horiz[2 * w + x][2]
                + wy[3] * horiz[3 * w + x][2];

            let xf = x as f32;
            let dx1 = xf - b1_cx;
            let d1 = (dx1 * dx1 + dy1_sq).sqrt();
            if d1 < b1_r1 {
                let t = ((d1 - b1_r0) * b1_inv_span).clamp(0.0, 1.0);
                let a = if t < 0.5 {
                    lerp(b1_a0, b1_a1, t * 2.0)
                } else {
                    lerp(b1_a1, 0.0, (t - 0.5) * 2.0)
                };
                let inv = 1.0 - a;
                r = r * inv + b1_col.r * a;
                g = g * inv + b1_col.g * a;
                b = b * inv + b1_col.b * a;
            }

            if light {
                let dx2 = xf - b2_cx;
                let d2 = (dx2 * dx2 + dy2_sq).sqrt();
                if d2 < b2_r1 {
                    let t = ((d2 - b2_r0) * b2_inv_span).clamp(0.0, 1.0);
                    let a = if t < 0.5 {
                        lerp(0.22, 0.06, t * 2.0)
                    } else {
                        lerp(0.06, 0.0, (t - 0.5) * 2.0)
                    };
                    let inv = 1.0 - a;
                    r = r * inv + palette.glow.r * a;
                    g = g * inv + palette.glow.g * a;
                    b = b * inv + palette.glow.b * a;
                }
            } else {
                let keep = 1.0 - vignette;
                r *= keep;
                g *= keep;
                b *= keep;
            }

            if grain_alpha > 0.0 {
                let gv = f32::from(grain_row[x & (GRAIN_EDGE - 1)]) / 255.0;
                let inv = 1.0 - grain_alpha;
                r = r * inv + gv * grain_alpha;
                g = g * inv + gv * grain_alpha;
                b = b * inv + gv * grain_alpha;
            }

            *pixel = Rgba8Pixel::new(to_u8(r), to_u8(g), to_u8(b), 255);
        }
    }

    if show_texture {
        draw_motif(&mut Canvas::opaque(&mut buf), palette, scale);
    }
    buf
}

/// Renders the Cover slide's angled record-crate mosaic (or glowing empty crate) plus vignette.
pub(super) fn render_cover_backdrop(
    palette: &StoryPalette,
    covers: &[Option<SharedPixelBuffer<Rgba8Pixel>>],
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = render_backdrop(palette, width, height, false);
    let w = buf.width() as f32;
    let h = buf.height() as f32;
    let scale = w / 360.0;

    if covers.is_empty() {
        let mut canvas = Canvas::opaque(&mut buf);
        draw_empty_crate(&mut canvas, palette, scale);
    } else {
        draw_cover_crate_mosaic(&mut buf, palette, covers, scale);
    }

    // Orchid-violet twilight vignette and lower-left glow bloom so the lockup reads crisply.
    let deep = palette.mesh[15];
    let mid = palette.mesh[9];
    let glow_cx = w * 0.28;
    let glow_cy = h * 0.74;
    let glow_r0 = 12.0 * scale;
    let glow_r1 = 260.0 * scale;
    let glow_inv = 1.0 / (glow_r1 - glow_r0).max(1.0);
    let w_usize = buf.width() as usize;
    let h_usize = buf.height() as usize;
    let pixels = buf.make_mut_slice();

    for y in 0..h_usize {
        let yf = y as f32;
        let t = yf / h;
        let (vig_col, vig_a) = cover_vignette_stop(t, deep, mid);
        let dy = yf - glow_cy;
        let dy_sq = dy * dy;
        let row = &mut pixels[y * w_usize..(y + 1) * w_usize];
        for (x, px) in row.iter_mut().enumerate() {
            let mut r = f32::from(px.r) / 255.0;
            let mut g = f32::from(px.g) / 255.0;
            let mut b = f32::from(px.b) / 255.0;

            let keep = 1.0 - vig_a;
            r = r * keep + vig_col.r * vig_a;
            g = g * keep + vig_col.g * vig_a;
            b = b * keep + vig_col.b * vig_a;

            let dx = x as f32 - glow_cx;
            let dist = (dx * dx + dy_sq).sqrt();
            if dist < glow_r1 {
                let gt = ((dist - glow_r0) * glow_inv).clamp(0.0, 1.0);
                let (gc, ga) = if gt < 0.5 {
                    (
                        palette.glow.mix(palette.secondary_accent, 1.0 - gt * 2.0),
                        lerp(0.46, 0.22, gt * 2.0),
                    )
                } else {
                    (palette.secondary_accent, lerp(0.22, 0.0, (gt - 0.5) * 2.0))
                };
                let inv = 1.0 - ga;
                r = r * inv + gc.r * ga;
                g = g * inv + gc.g * ga;
                b = b * inv + gc.b * ga;
            }
            *px = Rgba8Pixel::new(to_u8(r), to_u8(g), to_u8(b), 255);
        }
    }
    buf
}

fn cover_vignette_stop(t: f32, deep: Rgb, mid: Rgb) -> (Rgb, f32) {
    if t < 0.16 {
        let k = t / 0.16;
        (deep.mix(mid, 1.0 - k), lerp(0.48, 0.06, k))
    } else if t < 0.46 {
        let k = (t - 0.16) / 0.30;
        (mid, lerp(0.06, 0.10, k))
    } else if t < 0.63 {
        let k = (t - 0.46) / 0.17;
        (mid, lerp(0.10, 0.64, k))
    } else if t < 0.78 {
        let k = (t - 0.63) / 0.15;
        (mid.mix(deep, 1.0 - k), lerp(0.64, 0.88, k))
    } else {
        let k = ((t - 0.78) / 0.22).clamp(0.0, 1.0);
        (deep, lerp(0.88, 0.96, k))
    }
}

fn draw_empty_crate(canvas: &mut Canvas<'_>, palette: &StoryPalette, scale: f32) {
    let w = canvas.w as f32;
    let h = canvas.h as f32;
    let gap = 10.0 * scale;
    let inset = 10.0 * scale;
    let cols = 3usize;
    let side = (w - inset * 2.0 - gap * (cols - 1) as f32) / cols as f32;
    let stride = side + gap;
    let rad = (side * 0.085).min(side * 0.5);
    let rows = (h / stride).ceil() as i32 + 1;
    for col in 0..cols {
        let x = inset + col as f32 * stride;
        let offset = if col % 2 == 0 { 0.0 } else { stride * 0.45 };
        for row in -1..rows {
            let y = row as f32 * stride - offset;
            if y + side > 0.0 && y < h {
                canvas.fill_rounded_rect(x, y, side, side, rad, palette.secondary_accent, 0.08);
                canvas.stroke_rounded_rect(
                    x,
                    y,
                    side,
                    side,
                    rad,
                    0.75 * scale,
                    palette.accent,
                    0.14,
                );
            }
        }
    }
    let cx = w * 0.52;
    let cy = h * 0.36;
    let max_r = w.max(h) * 0.52;
    for step in 0..7 {
        let r = max_r * (0.24 + step as f32 * 0.11);
        let (col, alpha, lw) = if step < 4 {
            (palette.accent, 0.22, 0.9 * scale)
        } else {
            (palette.secondary_accent, 0.13, 0.75 * scale)
        };
        canvas.stroke_circle(cx, cy, r, lw, col, alpha);
    }
}

fn coprime_row_step(count: usize, cols: usize) -> usize {
    if count <= 1 {
        return 1;
    }
    let mut step = cols;
    loop {
        let (mut a, mut b) = (step, count);
        while b != 0 {
            let t = a % b;
            a = b;
            b = t;
        }
        if a == 1 {
            return step;
        }
        step += 1;
    }
}

/// Blits the -3.5° tilted 3-column cover wall directly via inverse-rotated tile lookup.
fn draw_cover_crate_mosaic(
    buf: &mut SharedPixelBuffer<Rgba8Pixel>,
    palette: &StoryPalette,
    covers: &[Option<SharedPixelBuffer<Rgba8Pixel>>],
    scale: f32,
) {
    let w = buf.width() as usize;
    let h = buf.height() as usize;
    let wf = w as f32;
    let hf = h as f32;
    let count = covers.len();
    let cols = 3usize;
    let gap = 10.0 * scale;
    let inset = 10.0 * scale;
    let side = (wf - inset * 2.0 - gap * (cols - 1) as f32) / cols as f32;
    let stride = side + gap;
    let radius = (side * 0.085).min(side * 0.5);
    let row_step = coprime_row_step(count, cols) as isize;
    let tilt = -3.5f32.to_radians();
    let (cos_a, sin_a) = (tilt.cos(), tilt.sin());
    let (half_w, half_h) = (wf * 0.5, hf * 0.5);
    let placeholder = palette.mesh[4];
    let rim_col = palette.accent;
    let rim_w = (0.75 * scale).max(1.0);
    let pixels = buf.make_mut_slice();

    // Inverse-rotate each screen pixel into crate space so every tile stays crisp and fast.
    for y in 0..h {
        let dy = y as f32 - half_h;
        let row_dst = &mut pixels[y * w..(y + 1) * w];
        for (x, dst) in row_dst.iter_mut().enumerate() {
            let dx = x as f32 - half_w;
            let rx = dx * cos_a + dy * sin_a + half_w;
            let ry = -dx * sin_a + dy * cos_a + half_h;

            let col = ((rx - inset) / stride).floor() as isize;
            let col_x = inset
                + col as f32 * stride
                + if col.rem_euclid(2) == 0 { -1.5 } else { 1.5 } * scale;
            let lx = rx - col_x;
            if lx < 0.0 || lx >= side {
                continue;
            }
            let scroll = if col.rem_euclid(2) == 0 {
                0.0
            } else {
                stride * 0.48
            };
            let slot = ((ry + scroll) / stride).floor() as isize;
            let ly = (ry + scroll) - slot as f32 * stride;
            if ly < 0.0 || ly >= side {
                continue;
            }

            let dist = rounded_rect_sdf(
                lx - side * 0.5,
                ly - side * 0.5,
                side * 0.5,
                side * 0.5,
                radius,
            );
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }

            let idx = (slot * row_step + col).rem_euclid(count as isize) as usize;
            let (mut r, mut g, mut b) = if let Some(art) = &covers[idx] {
                sample_bilinear_square(art, lx / side, ly / side)
            } else {
                (placeholder.r, placeholder.g, placeholder.b)
            };

            // Top edge laminated sheen and subtle accent rim.
            if ly < 1.5 * scale && lx >= radius && lx <= side - radius {
                r = r * 0.82 + 0.18;
                g = g * 0.82 + 0.18;
                b = b * 0.82 + 0.18;
            }
            if dist > -rim_w {
                let rim_a = 0.30 * (1.0 - (-dist / rim_w).clamp(0.0, 1.0));
                let inv = 1.0 - rim_a;
                r = r * inv + rim_col.r * rim_a;
                g = g * inv + rim_col.g * rim_a;
                b = b * inv + rim_col.b * rim_a;
            }

            if cov >= 0.999 {
                *dst = Rgba8Pixel::new(to_u8(r), to_u8(g), to_u8(b), 255);
            } else {
                let inv = 1.0 - cov;
                let dr = f32::from(dst.r) / 255.0 * inv + r * cov;
                let dg = f32::from(dst.g) / 255.0 * inv + g * cov;
                let db = f32::from(dst.b) / 255.0 * inv + b * cov;
                *dst = Rgba8Pixel::new(to_u8(dr), to_u8(dg), to_u8(db), 255);
            }
        }
    }
}

/// Bilinear square-crop sample from a decoded premultiplied RGBA buffer.
fn sample_bilinear_square(buf: &SharedPixelBuffer<Rgba8Pixel>, u: f32, v: f32) -> (f32, f32, f32) {
    let bw = buf.width() as usize;
    let bh = buf.height() as usize;
    if bw == 0 || bh == 0 {
        return (0.0, 0.0, 0.0);
    }
    let side = bw.min(bh);
    let ox = (bw - side) as f32 * 0.5;
    let oy = (bh - side) as f32 * 0.5;
    let fx = (ox + u.clamp(0.0, 1.0) * (side.saturating_sub(1)) as f32).clamp(0.0, (bw - 1) as f32);
    let fy = (oy + v.clamp(0.0, 1.0) * (side.saturating_sub(1)) as f32).clamp(0.0, (bh - 1) as f32);
    let x0 = fx as usize;
    let y0 = fy as usize;
    let x1 = (x0 + 1).min(bw - 1);
    let y1 = (y0 + 1).min(bh - 1);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let px = buf.as_slice();
    let p00 = px[y0 * bw + x0];
    let p10 = px[y0 * bw + x1];
    let p01 = px[y1 * bw + x0];
    let p11 = px[y1 * bw + x1];
    let bilerp = |a: u8, b: u8, c: u8, d: u8| {
        let top = f32::from(a) * (1.0 - tx) + f32::from(b) * tx;
        let bot = f32::from(c) * (1.0 - tx) + f32::from(d) * tx;
        (top * (1.0 - ty) + bot * ty) / 255.0
    };
    (
        bilerp(p00.r, p10.r, p01.r, p11.r),
        bilerp(p00.g, p10.g, p01.g, p11.g),
        bilerp(p00.b, p10.b, p01.b, p11.b),
    )
}

fn draw_motif(canvas: &mut Canvas<'_>, palette: &StoryPalette, scale: f32) {
    let w = canvas.w as f32;
    let h = canvas.h as f32;
    let ink = palette.text;
    let a_pri = if palette.is_light_chrome { 0.08 } else { 0.085 };
    let a_sec = if palette.is_light_chrome {
        0.045
    } else {
        0.048
    };
    let a_acc = if palette.is_light_chrome { 0.16 } else { 0.15 };
    let lw_pri = (0.9 * scale).max(0.75);
    let lw_sec = (0.7 * scale).max(0.6);
    let lw_acc = (1.0 * scale).max(0.8);

    match palette.motif {
        MotifStyle::AcousticArcs => {
            let span = w.max(h);
            let (tx, ty) = (w * 1.06, h * 0.12);
            for idx in 0..8 {
                let r = span * (0.24 + idx as f32 * 0.052);
                if idx == 2 {
                    canvas.stroke_circle(tx, ty, r, lw_acc, palette.accent, a_acc);
                } else if idx % 2 == 0 {
                    canvas.stroke_circle(tx, ty, r, lw_pri, ink, a_pri);
                } else {
                    canvas.stroke_circle(tx, ty, r, lw_sec, ink, a_sec);
                }
            }
            let (bx, by) = (-w * 0.12, h * 0.92);
            for idx in 0..5 {
                let r = span * (0.20 + idx as f32 * 0.055);
                canvas.stroke_circle(bx, by, r, lw_sec, ink, a_sec);
            }
        }
        MotifStyle::Soundwaves => {
            const BANDS: [(f32, f32, f32, f32, u8); 6] = [
                (0.16, 16.0, 1.5, 0.3, 1),
                (0.20, 24.0, 1.2, 1.2, 0),
                (0.24, 18.0, 1.7, 2.4, 2),
                (0.76, 22.0, 1.3, 0.8, 0),
                (0.81, 15.0, 1.8, 1.9, 1),
                (0.86, 20.0, 1.1, 3.1, 2),
            ];
            let steps = 48usize;
            for (y_frac, amp, cycles, phase, bucket) in BANDS {
                let base_y = h * y_frac;
                let amp_px = amp * scale;
                let (col, alpha, lw) = match bucket {
                    2 => (palette.accent, a_acc, lw_acc),
                    0 => (ink, a_pri, lw_pri),
                    _ => (ink, a_sec, lw_sec),
                };
                let mut prev = (0.0f32, 0.0f32);
                for s in 0..=steps {
                    let f = s as f32 / steps as f32;
                    let ang = f * cycles * PI * 2.0 + phase;
                    let pt = (
                        w * f,
                        base_y + ang.sin() * amp_px + (ang * 0.5).cos() * (amp_px * 0.35),
                    );
                    if s > 0 {
                        canvas.stroke_line(prev.0, prev.1, pt.0, pt.1, lw, col, alpha);
                    }
                    prev = pt;
                }
            }
        }
        MotifStyle::SpectrumGrid => {
            let (cx, cy) = (w * 0.5, h * 0.44);
            let base_r = w.min(h) * 0.24;
            for ring in 0..6 {
                let r = base_r * (0.75 + ring as f32 * 0.36);
                if ring == 2 {
                    canvas.stroke_circle(cx, cy, r, lw_acc, palette.accent, a_acc);
                } else if ring % 2 == 0 {
                    canvas.stroke_circle(cx, cy, r, lw_pri, ink, a_pri);
                } else {
                    canvas.stroke_circle(cx, cy, r, lw_sec, ink, a_sec);
                }
            }
            let inner = base_r * 0.72;
            let outer = base_r * 2.55;
            for ray in 0..12 {
                let ang = ray as f32 * (PI / 6.0);
                let (ca, sa) = (ang.cos(), ang.sin());
                canvas.stroke_line(
                    cx + ca * inner,
                    cy + sa * inner,
                    cx + ca * outer,
                    cy + sa * outer,
                    lw_sec,
                    ink,
                    a_sec,
                );
            }
        }
        MotifStyle::PrismHalo => {
            let min_e = w.min(h);
            let (cx, cy) = (w * 0.5, h * 0.34);
            canvas.stroke_circle(cx, cy, min_e * 0.44, lw_acc, palette.accent, a_acc);
            canvas.stroke_circle(cx, cy, min_e * 0.60, lw_pri, ink, a_pri);
            canvas.stroke_circle(cx, cy, min_e * 0.78, lw_sec, ink, a_sec);
            let (ox, oy) = (w * 0.86, h * 0.16);
            canvas.stroke_circle(ox, oy, min_e * 0.30, lw_pri, ink, a_pri);
            canvas.stroke_circle(ox, oy, min_e * 0.42, lw_sec, ink, a_sec);
        }
    }
}

/// Renders the 28-segment logarithmic studio VU meter for Slide 2 (`Totals`).
pub(super) fn render_vu_meter(
    total_minutes: u64,
    palette: &StoryPalette,
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(width.max(1), height.max(1));
    let mut canvas = Canvas::transparent(&mut buf);
    let w = width as f32;
    let h = height as f32;
    let scale = w / 312.0;

    let level = ((total_minutes.max(10) as f32).log10() / 50_000.0f32.log10()).clamp(0.28, 1.0);
    let segments = 28usize;
    let lit_count = ((level * segments as f32).round() as usize).clamp(1, segments);
    let peak_start = lit_count.saturating_sub(3);

    let spacing = 3.0 * scale;
    let cap_band = 6.0 * scale;
    let tick_band = 6.0 * scale;
    let bar_h = (h - cap_band - tick_band).max(8.0);
    let seg_w = (w - spacing * (segments - 1) as f32) / segments as f32;
    if seg_w <= 1.0 {
        return buf;
    }
    let step = seg_w + spacing;
    let baseline_y = cap_band + bar_h;
    let corner_r = (2.5 * scale).min(seg_w * 0.5);
    let cap_h = 2.5 * scale;
    let cap_gap = 2.5 * scale;
    let (track_col, track_a) = palette.bar_track_rgba();
    let lit_end_x = ((lit_count - 1) as f32 * step + seg_w).max(1.0);

    for idx in 0..segments {
        let p = idx as f32 / (segments - 1) as f32;
        let contour = 0.52 + 0.44 * p + 0.12 * (p * PI * 3.5).sin() * (1.0 - p * 0.35);
        let bh = (bar_h * contour).clamp(6.0 * scale, bar_h);
        let x = idx as f32 * step;
        let y = baseline_y - bh;

        if idx < lit_count {
            let t = ((x + seg_w * 0.5) / lit_end_x).clamp(0.0, 1.0);
            let (col, a) = if t < 0.76 {
                let k = t / 0.76;
                (
                    palette.secondary_accent.mix(palette.accent, 1.0 - k),
                    lerp(0.68, 1.0, k),
                )
            } else {
                let k = (t - 0.76) / 0.24;
                (palette.accent.mix(Rgb::WHITE, 1.0 - k), lerp(1.0, 0.95, k))
            };
            canvas.fill_rounded_rect(x, y, seg_w, bh, corner_r, col, a);
            if idx >= peak_start {
                let cy = (y - cap_gap - cap_h).max(0.0);
                canvas.fill_rounded_rect(
                    x - 0.5 * scale,
                    cy - 0.5 * scale,
                    seg_w + scale,
                    cap_h + scale,
                    1.5 * scale,
                    palette.accent,
                    0.55,
                );
                canvas.fill_rounded_rect(x, cy, seg_w, cap_h, 1.25 * scale, Rgb::WHITE, 0.96);
            }
        } else {
            canvas.fill_rounded_rect(x, y, seg_w, bh, corner_r, track_col, track_a);
        }
    }

    // Scale rail and 5 quarter ticks beneath the segments.
    let rail_y = baseline_y + 2.5 * scale;
    let hairline_a = if palette.is_light_chrome { 0.14 } else { 0.18 };
    canvas.stroke_line(
        0.0,
        rail_y,
        w,
        rail_y,
        0.75 * scale,
        palette.text,
        hairline_a,
    );
    for mark in 0..=4 {
        let tx = (w * mark as f32 / 4.0).clamp(0.5 * scale, w - 0.5 * scale);
        let th = if mark % 2 == 0 { 3.5 } else { 2.0 } * scale;
        canvas.stroke_line(
            tx,
            rail_y,
            tx,
            (rail_y + th).min(h),
            0.75 * scale,
            palette.text,
            hairline_a,
        );
    }

    buf
}

/// Renders the 12-month aurora spectrum with reflections, peak playhead and era strip (`MonthlyArc`).
pub(super) fn render_monthly_spectrum(
    months: &[u64; 12],
    best_index: usize,
    eras: &[ListeningEra],
    palette: &StoryPalette,
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(width.max(1), height.max(1));
    let mut canvas = Canvas::transparent(&mut buf);
    let w = width as f32;
    let h = height as f32;
    let scale = w / 312.0;

    let col_gap = 3.0 * scale;
    let col_w = ((w - col_gap * 11.0) / 12.0).max(4.0);
    let era_band = if eras.is_empty() { 0.0 } else { 14.0 * scale };
    let reflect_room = 18.0 * scale;
    let top_inset = 10.0 * scale;
    let baseline_y = (h - era_band - reflect_room).max(top_inset + 24.0 * scale);
    let max_bar_h = (baseline_y - top_inset).max(16.0 * scale);
    let bar_w = (col_w * 0.56).clamp(6.0 * scale, 13.0 * scale);
    let tick_w = (bar_w * 0.48).max(3.0 * scale);
    let tick_h = 4.0 * scale;
    let peak_mins = months.iter().copied().max().unwrap_or(1).max(1) as f32;

    // Guide lines and studio baseline.
    let hairline_a = if palette.is_light_chrome { 0.14 } else { 0.18 };
    for step in [0.33f32, 0.67, 1.0] {
        let gy = baseline_y - max_bar_h * step;
        canvas.stroke_line(0.0, gy, w, gy, 0.6 * scale, palette.text, hairline_a * 0.55);
    }
    canvas.stroke_line(
        0.0,
        baseline_y,
        w,
        baseline_y,
        0.85 * scale,
        palette.text,
        hairline_a,
    );

    let (track_col, track_a) = palette.bar_track_rgba();
    for (idx, &mins) in months.iter().enumerate() {
        let cx = idx as f32 * (col_w + col_gap) + col_w * 0.5;
        if mins == 0 {
            canvas.fill_rounded_rect(
                cx - tick_w * 0.5,
                baseline_y - tick_h * 0.5,
                tick_w,
                tick_h,
                tick_h * 0.5,
                track_col,
                track_a * 0.75,
            );
            continue;
        }
        let ratio = (mins as f32 / peak_mins).clamp(0.0, 1.0);
        let bh = (ratio * max_bar_h).max(bar_w * 1.4);
        let crest_y = baseline_y - bh;
        let reflect_h = (bh * 0.18).clamp(4.0 * scale, reflect_room - 2.0 * scale);
        let bx = cx - bar_w * 0.5;
        let rad = bar_w * 0.5;

        if idx == best_index {
            // Soft outer glow around the peak bar.
            canvas.fill_rounded_rect(
                bx - 3.5 * scale,
                crest_y - 2.0 * scale,
                bar_w + 7.0 * scale,
                bh + 4.0 * scale,
                (bar_w + 7.0 * scale) * 0.5,
                palette.glow,
                0.28,
            );
            canvas.fill_rounded_rect_vgrad(
                bx,
                crest_y,
                bar_w,
                bh,
                rad,
                (Rgb::WHITE, 0.92),
                (palette.accent, 1.0),
                (palette.secondary_accent, 1.0),
            );
            canvas.fill_rounded_rect_vgrad(
                bx,
                baseline_y + 2.0 * scale,
                bar_w,
                reflect_h,
                rad,
                (palette.glow, 0.36),
                (palette.glow, 0.14),
                (palette.glow, 0.02),
            );
            let dot_r = 2.5 * scale;
            let bottom_y = (h - era_band - dot_r - 1.0 * scale).max(baseline_y + 4.0 * scale);
            canvas.stroke_line(cx, crest_y, cx, bottom_y, 1.0 * scale, palette.accent, 0.72);
            canvas.fill_circle(cx, baseline_y, dot_r, palette.accent, 1.0);
            canvas.fill_circle(cx, bottom_y, dot_r, palette.accent, 1.0);
        } else {
            canvas.fill_rounded_rect_vgrad(
                bx,
                crest_y,
                bar_w,
                bh,
                rad,
                (palette.accent, 0.84),
                (palette.accent.mix(palette.secondary_accent, 0.5), 0.58),
                (palette.secondary_accent, 0.32),
            );
            canvas.fill_rounded_rect_vgrad(
                bx,
                baseline_y + 2.0 * scale,
                bar_w,
                reflect_h,
                rad,
                (palette.accent, 0.24),
                (palette.accent.mix(palette.secondary_accent, 0.5), 0.10),
                (palette.secondary_accent, 0.02),
            );
        }
    }

    // Coloured era span capsules aligned directly beneath their month columns.
    if !eras.is_empty() {
        let strip_h = 5.0 * scale;
        let strip_y = h - strip_h - 2.0 * scale;
        canvas.fill_rounded_rect(
            0.0,
            strip_y,
            w,
            strip_h,
            strip_h * 0.5,
            track_col,
            track_a * 0.45,
        );
        for era in eras {
            let start = era.start_month.saturating_sub(1).min(11) as usize;
            let end = era.end_month.saturating_sub(1).clamp(start as u8, 11) as usize;
            let sx = start as f32 * (col_w + col_gap);
            let span_w = ((end - start + 1) as f32 * col_w + (end - start) as f32 * col_gap)
                .max(6.0 * scale);
            canvas.fill_rounded_rect(
                sx,
                strip_y,
                span_w,
                strip_h,
                strip_h * 0.5,
                palette.chapter_tint(era.id),
                0.96,
            );
        }
    }

    buf
}

/// Renders the 24-hour radial starlight dial for Slide 9 (`Rhythm`).
pub(super) fn render_rhythm_dial(
    hours: &[f64; 24],
    peak_hour: u8,
    dominant: Daypart,
    palette: &StoryPalette,
    size: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let edge = size.max(64);
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(edge, edge);
    let mut canvas = Canvas::transparent(&mut buf);
    let d = edge as f32;
    let scale = d / 236.0;
    let cx = d * 0.5;
    let cy = d * 0.5;
    let hub_r = 43.0 * scale;
    let rim_r = (d * 0.5 - 5.0 * scale).max(hub_r + 16.0 * scale);
    let outer_r = (rim_r - 7.0 * scale).max(hub_r + 10.0 * scale);
    let spoke_inner = hub_r + 8.0 * scale;
    let spoke_span = (outer_r - spoke_inner - 4.0 * scale).max(12.0 * scale);
    let safe_peak = usize::from(peak_hour.min(23));
    let dominant_idx = match dominant {
        Daypart::LateNight => 0usize,
        Daypart::Morning => 1,
        Daypart::Afternoon => 2,
        Daypart::Evening => 3,
    };

    // Radial halo behind the spokes.
    canvas.fill_radial_glow(cx, cy, hub_r * 0.7, d * 0.5, palette.glow, 0.24);

    // Guide rings.
    let hairline_a = if palette.is_light_chrome { 0.14 } else { 0.18 };
    for frac in [0.50f32, 1.0] {
        canvas.stroke_circle(
            cx,
            cy,
            spoke_inner + spoke_span * frac,
            0.85 * scale,
            palette.text,
            hairline_a * 0.85,
        );
    }

    // Four quadrant daypart rim arcs (LateNight=0..6, Morning=6..12, Afternoon=12..18, Evening=18..24).
    let arc_gap = 0.08f32;
    for q in 0..4 {
        let start = q as f32 * (PI * 0.5) - PI * 0.5 + arc_gap;
        let end = (q + 1) as f32 * (PI * 0.5) - PI * 0.5 - arc_gap;
        let tint = palette.chapter_tint(q);
        let is_dom = q == dominant_idx;
        if is_dom {
            canvas.stroke_arc(cx, cy, rim_r, start, end, 9.0 * scale, tint, 0.26);
        }
        canvas.stroke_arc(
            cx,
            cy,
            rim_r,
            start,
            end,
            (if is_dom { 4.0 } else { 3.0 }) * scale,
            tint,
            if is_dom { 0.96 } else { 0.52 },
        );
    }

    // Hour perimeter ticks.
    for hour in 0..24 {
        let ang = hour as f32 / 24.0 * 2.0 * PI - PI * 0.5;
        let (ca, sa) = (ang.cos(), ang.sin());
        if hour % 6 == 0 {
            let r0 = outer_r - 2.0 * scale;
            let r1 = rim_r + 2.0 * scale;
            canvas.stroke_line(
                cx + ca * r0,
                cy + sa * r0,
                cx + ca * r1,
                cy + sa * r1,
                1.3 * scale,
                palette.text,
                0.45,
            );
        } else {
            let r0 = outer_r - 1.0 * scale;
            let r1 = outer_r + 2.0 * scale;
            canvas.stroke_line(
                cx + ca * r0,
                cy + sa * r0,
                cx + ca * r1,
                cy + sa * r1,
                0.8 * scale,
                palette.text,
                hairline_a * 0.65,
            );
        }
    }

    // 24 radial spokes (draw non-peak first so the peak beacon stays on top).
    for pass in 0..2 {
        for (hour, &raw) in hours.iter().enumerate() {
            let is_peak = hour == safe_peak;
            if (pass == 0 && is_peak) || (pass == 1 && !is_peak) {
                continue;
            }
            let intensity = (raw as f32).clamp(0.0, 1.0);
            let ang = hour as f32 / 24.0 * 2.0 * PI - PI * 0.5;
            let (ca, sa) = (ang.cos(), ang.sin());
            let len = (intensity * spoke_span).max(6.0 * scale);
            let x0 = cx + ca * spoke_inner;
            let y0 = cy + sa * spoke_inner;
            let x1 = cx + ca * (spoke_inner + len);
            let y1 = cy + sa * (spoke_inner + len);

            if is_peak {
                canvas.stroke_capsule(
                    x0,
                    y0,
                    x1,
                    y1,
                    11.0 * scale,
                    palette.glow,
                    palette.glow,
                    0.36,
                );
                canvas.stroke_capsule(x0, y0, x1, y1, 4.5 * scale, palette.accent, Rgb::WHITE, 1.0);
                canvas.fill_circle(x1, y1, 7.0 * scale, palette.glow, 0.38);
                canvas.fill_circle(x1, y1, 3.5 * scale, Rgb::WHITE, 1.0);
            } else if intensity >= 0.52 {
                canvas.stroke_capsule(
                    x0,
                    y0,
                    x1,
                    y1,
                    3.5 * scale,
                    palette.secondary_accent,
                    palette.accent,
                    0.96,
                );
            } else if intensity >= 0.14 {
                canvas.stroke_capsule(
                    x0,
                    y0,
                    x1,
                    y1,
                    3.5 * scale,
                    palette.secondary_accent,
                    palette.secondary_accent,
                    0.62,
                );
            } else {
                canvas.stroke_capsule(
                    x0,
                    y0,
                    x1,
                    y1,
                    3.5 * scale,
                    palette.text,
                    palette.text,
                    0.20,
                );
            }
        }
    }

    buf
}

/// Renders the 52/53-week acoustic pulse chart with streak ribbon and bracket (`Consistency`).
pub(super) fn render_consistency_pulse(
    weeks: &[f64],
    streak_range: Option<(usize, usize)>,
    palette: &StoryPalette,
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgba8Pixel> {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(width.max(1), height.max(1));
    if weeks.is_empty() {
        return buf;
    }
    let mut canvas = Canvas::transparent(&mut buf);
    let w = width as f32;
    let h = height as f32;
    let scale = w / 312.0;

    let count = weeks.len();
    let top_inset = 18.0 * scale;
    let baseline_y = h - 6.0 * scale;
    let max_bar_h = (baseline_y - top_inset - 4.0 * scale).max(12.0 * scale);
    let slot_w = w / count as f32;
    let gap = (slot_w * 0.34).clamp(1.4 * scale, 3.0 * scale);
    let bar_w = (slot_w - gap).max(2.0 * scale);

    // Streak vertical highlight ribbon behind the bars.
    let bracket_span = streak_range.map(|(lo, hi)| {
        let lower = lo.min(count - 1);
        let upper = hi.clamp(lower, count - 1);
        let raw_l = lower as f32 * slot_w + (slot_w - bar_w) * 0.5;
        let raw_r = upper as f32 * slot_w + (slot_w + bar_w) * 0.5;
        let mid = (raw_l + raw_r) * 0.5;
        let span = (raw_r - raw_l).max((bar_w * 3.0).max(12.0 * scale));
        let left = (mid - span * 0.5).clamp(1.0 * scale, (w - span - 1.0 * scale).max(1.0 * scale));
        let right = (left + span).min(w - 1.0 * scale);
        (left, right, (left + right) * 0.5)
    });

    if let Some((left, right, _)) = bracket_span {
        let rib_l = (left - 4.0 * scale).max(0.0);
        let rib_w = ((right - left) + 8.0 * scale).min(w - rib_l);
        let rib_h = (baseline_y - top_inset + 4.0 * scale).max(4.0 * scale);
        canvas.fill_rounded_rect_vgrad(
            rib_l,
            top_inset - 4.0 * scale,
            rib_w,
            rib_h,
            8.0 * scale,
            (palette.glow, 0.30),
            (palette.accent, 0.14),
            (palette.secondary_accent, 0.04),
        );
    }

    // Baseline rail and quarter ticks.
    let hairline_a = if palette.is_light_chrome { 0.14 } else { 0.18 };
    let line_y = baseline_y + 2.0 * scale;
    canvas.stroke_line(
        0.0,
        line_y,
        w,
        line_y,
        0.65 * scale,
        palette.text,
        hairline_a,
    );
    for q in 0..=4 {
        let tx = (w * q as f32 / 4.0).clamp(0.5 * scale, w - 0.5 * scale);
        canvas.stroke_line(
            tx,
            line_y,
            tx,
            (line_y + 3.5 * scale).min(h),
            0.65 * scale,
            palette.text,
            hairline_a,
        );
    }

    // Weekly bars.
    const LEVEL_ALPHAS: [f32; 4] = [0.30, 0.52, 0.74, 0.92];
    let (track_col, track_a) = palette.bar_track_rgba();
    for (idx, &raw_val) in weeks.iter().enumerate() {
        let raw = (raw_val as f32).clamp(0.0, 1.0);
        let x = idx as f32 * slot_w + (slot_w - bar_w) * 0.5;
        let is_streak = streak_range.is_some_and(|(lo, hi)| idx >= lo && idx <= hi);
        if raw <= 0.01 && !is_streak {
            let th = 4.0 * scale;
            canvas.fill_rounded_rect(
                x,
                baseline_y - th,
                bar_w,
                th,
                bar_w * 0.5,
                track_col,
                track_a,
            );
            continue;
        }
        let level = if is_streak { raw.max(0.28) } else { raw };
        let bh = (max_bar_h * (0.16 + 0.84 * level)).max(8.0 * scale);
        let by = baseline_y - bh;
        let rad = bar_w * 0.5;

        if is_streak {
            canvas.fill_rounded_rect(
                x - 1.5 * scale,
                by - 1.5 * scale,
                bar_w + 3.0 * scale,
                bh + 3.0 * scale,
                (bar_w + 3.0 * scale) * 0.5,
                palette.glow,
                0.28,
            );
            canvas.fill_rounded_rect_vgrad(
                x,
                by,
                bar_w,
                bh,
                rad,
                (Rgb::WHITE, 0.95),
                (palette.accent, 1.0),
                (palette.secondary_accent, 1.0),
            );
        } else {
            let alpha = LEVEL_ALPHAS[((raw * 4.0) as usize).min(3)];
            canvas.fill_rounded_rect_vgrad(
                x,
                by,
                bar_w,
                bh,
                rad,
                (palette.accent, alpha),
                (
                    palette.accent.mix(palette.secondary_accent, 0.5),
                    alpha * 0.93,
                ),
                (palette.secondary_accent, alpha * 0.86),
            );
        }
    }

    // Streak bracket and centre dot above the highlighted run.
    if let Some((left, right, centre_x)) = bracket_span {
        let by = 5.0 * scale;
        let leg = 5.0 * scale;
        let lw = 1.5 * scale;
        canvas.stroke_line(left, by + leg, left, by, lw, palette.accent, 1.0);
        canvas.stroke_line(left, by, right, by, lw, palette.accent, 1.0);
        canvas.stroke_line(right, by, right, by + leg, lw, palette.accent, 1.0);
        canvas.fill_circle(centre_x, by, 2.2 * scale, Rgb::WHITE, 0.92);
    }

    buf
}

/// Lightweight anti-aliased software rasteriser over a Slint RGBA8 pixel buffer.
struct Canvas<'a> {
    pixels: &'a mut [Rgba8Pixel],
    w: usize,
    h: usize,
    opaque_target: bool,
}

impl<'a> Canvas<'a> {
    fn opaque(buf: &'a mut SharedPixelBuffer<Rgba8Pixel>) -> Self {
        let w = buf.width() as usize;
        let h = buf.height() as usize;
        Self {
            pixels: buf.make_mut_slice(),
            w,
            h,
            opaque_target: true,
        }
    }

    fn transparent(buf: &'a mut SharedPixelBuffer<Rgba8Pixel>) -> Self {
        let w = buf.width() as usize;
        let h = buf.height() as usize;
        Self {
            pixels: buf.make_mut_slice(),
            w,
            h,
            opaque_target: false,
        }
    }

    #[inline]
    fn blend_px(&mut self, x: usize, y: usize, col: Rgb, alpha: f32) {
        if alpha <= 0.001 || x >= self.w || y >= self.h {
            return;
        }
        let a = alpha.min(1.0);
        let dst = &mut self.pixels[y * self.w + x];
        if self.opaque_target {
            let inv = 1.0 - a;
            let r = f32::from(dst.r) / 255.0 * inv + col.r * a;
            let g = f32::from(dst.g) / 255.0 * inv + col.g * a;
            let b = f32::from(dst.b) / 255.0 * inv + col.b * a;
            *dst = Rgba8Pixel::new(to_u8(r), to_u8(g), to_u8(b), 255);
        } else {
            // Porter-Duff source-over in premultiplied RGBA8.
            let inv = 1.0 - a;
            let sr = col.r * a;
            let sg = col.g * a;
            let sb = col.b * a;
            let dr = f32::from(dst.r) / 255.0;
            let dg = f32::from(dst.g) / 255.0;
            let db = f32::from(dst.b) / 255.0;
            let da = f32::from(dst.a) / 255.0;
            *dst = Rgba8Pixel::new(
                to_u8(sr + dr * inv),
                to_u8(sg + dg * inv),
                to_u8(sb + db * inv),
                to_u8(a + da * inv),
            );
        }
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, col: Rgb, alpha: f32) {
        if r <= 0.0 || alpha <= 0.0 {
            return;
        }
        let x0 = ((cx - r - 1.0).floor().max(0.0) as usize).min(self.w);
        let x1 = ((cx + r + 1.0).ceil().max(0.0) as usize).min(self.w);
        let y0 = ((cy - r - 1.0).floor().max(0.0) as usize).min(self.h);
        let y1 = ((cy + r + 1.0).ceil().max(0.0) as usize).min(self.h);
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let dy2 = dy * dy;
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - cx;
                let dist = (dx * dx + dy2).sqrt() - r;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, alpha * cov);
                }
            }
        }
    }

    fn fill_radial_glow(&mut self, cx: f32, cy: f32, r0: f32, r1: f32, col: Rgb, peak_alpha: f32) {
        if r1 <= r0 || peak_alpha <= 0.0 {
            return;
        }
        let inv = 1.0 / (r1 - r0);
        let x0 = ((cx - r1).floor().max(0.0) as usize).min(self.w);
        let x1 = ((cx + r1).ceil().max(0.0) as usize).min(self.w);
        let y0 = ((cy - r1).floor().max(0.0) as usize).min(self.h);
        let y1 = ((cy + r1).ceil().max(0.0) as usize).min(self.h);
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let dy2 = dy * dy;
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - cx;
                let d = (dx * dx + dy2).sqrt();
                if d < r1 {
                    let t = ((d - r0) * inv).clamp(0.0, 1.0);
                    let a = if t < 0.5 {
                        lerp(peak_alpha, peak_alpha * 0.35, t * 2.0)
                    } else {
                        lerp(peak_alpha * 0.35, 0.0, (t - 0.5) * 2.0)
                    };
                    self.blend_px(x, y, col, a);
                }
            }
        }
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, lw: f32, col: Rgb, alpha: f32) {
        if r <= 0.0 || lw <= 0.0 || alpha <= 0.0 {
            return;
        }
        let half = lw * 0.5;
        let outer = r + half + 1.0;
        let inner = (r - half - 1.0).max(0.0);
        let outer_sq = outer * outer;
        let inner_sq = inner * inner;
        let x0 = ((cx - outer).floor().max(0.0) as usize).min(self.w);
        let x1 = ((cx + outer).ceil().max(0.0) as usize).min(self.w);
        let y0 = ((cy - outer).floor().max(0.0) as usize).min(self.h);
        let y1 = ((cy + outer).ceil().max(0.0) as usize).min(self.h);
        for y in y0..y1 {
            let dy = y as f32 + 0.5 - cy;
            let dy2 = dy * dy;
            for x in x0..x1 {
                let dx = x as f32 + 0.5 - cx;
                let d2 = dx * dx + dy2;
                if d2 > outer_sq || d2 < inner_sq {
                    continue;
                }
                let dist = (d2.sqrt() - r).abs() - half;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, alpha * cov);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        start: f32,
        end: f32,
        lw: f32,
        col: Rgb,
        alpha: f32,
    ) {
        if r <= 0.0 || lw <= 0.0 || alpha <= 0.0 {
            return;
        }
        let half = lw * 0.5;
        let outer = r + half + 1.0;
        let inner = (r - half - 1.0).max(0.0);
        let outer_sq = outer * outer;
        let inner_sq = inner * inner;
        let x0 = ((cx - outer).floor().max(0.0) as usize).min(self.w);
        let x1 = ((cx + outer).ceil().max(0.0) as usize).min(self.w);
        let y0 = ((cy - outer).floor().max(0.0) as usize).min(self.h);
        let y1 = ((cy + outer).ceil().max(0.0) as usize).min(self.h);
        let span = end - start;
        let (sx, sy) = (cx + start.cos() * r, cy + start.sin() * r);
        let (ex, ey) = (cx + end.cos() * r, cy + end.sin() * r);
        for y in y0..y1 {
            let py = y as f32 + 0.5;
            let dy = py - cy;
            let dy2 = dy * dy;
            for x in x0..x1 {
                let px = x as f32 + 0.5;
                let dx = px - cx;
                let d2 = dx * dx + dy2;
                if d2 > outer_sq || d2 < inner_sq {
                    continue;
                }
                let ang = dy.atan2(dx);
                let rel = (ang - start).rem_euclid(2.0 * PI);
                let dist = if rel <= span {
                    (d2.sqrt() - r).abs() - half
                } else {
                    let ds = ((px - sx).powi(2) + (py - sy).powi(2)).sqrt();
                    let de = ((px - ex).powi(2) + (py - ey).powi(2)).sqrt();
                    ds.min(de) - half
                };
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(x, y, col, alpha * cov);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, lw: f32, col: Rgb, alpha: f32) {
        self.stroke_capsule(x0, y0, x1, y1, lw, col, col, alpha);
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_capsule(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        lw: f32,
        c0: Rgb,
        c1: Rgb,
        alpha: f32,
    ) {
        if lw <= 0.0 || alpha <= 0.0 {
            return;
        }
        let half = lw * 0.5;
        let pad = half + 1.0;
        let min_x = ((x0.min(x1) - pad).floor().max(0.0) as usize).min(self.w);
        let max_x = ((x0.max(x1) + pad).ceil().max(0.0) as usize).min(self.w);
        let min_y = ((y0.min(y1) - pad).floor().max(0.0) as usize).min(self.h);
        let max_y = ((y0.max(y1) + pad).ceil().max(0.0) as usize).min(self.h);
        let vx = x1 - x0;
        let vy = y1 - y0;
        let len_sq = (vx * vx + vy * vy).max(1e-6);
        let same_col = c0 == c1;
        for y in min_y..max_y {
            let py = y as f32 + 0.5 - y0;
            for x in min_x..max_x {
                let px = x as f32 + 0.5 - x0;
                let t = ((px * vx + py * vy) / len_sq).clamp(0.0, 1.0);
                let dx = px - vx * t;
                let dy = py - vy * t;
                let dist = (dx * dx + dy * dy).sqrt() - half;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let col = if same_col { c0 } else { c0.mix(c1, 1.0 - t) };
                    self.blend_px(x, y, col, alpha * cov);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        rw: f32,
        rh: f32,
        radius: f32,
        col: Rgb,
        alpha: f32,
    ) {
        self.fill_rounded_rect_vgrad(
            x,
            y,
            rw,
            rh,
            radius,
            (col, alpha),
            (col, alpha),
            (col, alpha),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn fill_rounded_rect_vgrad(
        &mut self,
        x: f32,
        y: f32,
        rw: f32,
        rh: f32,
        radius: f32,
        top: (Rgb, f32),
        mid: (Rgb, f32),
        bot: (Rgb, f32),
    ) {
        if rw <= 0.0 || rh <= 0.0 {
            return;
        }
        let rad = radius.clamp(0.0, (rw * 0.5).min(rh * 0.5));
        let half_w = rw * 0.5;
        let half_h = rh * 0.5;
        let cx = x + half_w;
        let cy = y + half_h;
        let x0 = ((x - 1.0).floor().max(0.0) as usize).min(self.w);
        let x1 = ((x + rw + 1.0).ceil().max(0.0) as usize).min(self.w);
        let y0 = ((y - 1.0).floor().max(0.0) as usize).min(self.h);
        let y1 = ((y + rh + 1.0).ceil().max(0.0) as usize).min(self.h);
        let inv_h = 1.0 / rh.max(1.0);
        for py_i in y0..y1 {
            let py = py_i as f32 + 0.5;
            let t = ((py - y) * inv_h).clamp(0.0, 1.0);
            let (col, a) = if t < 0.5 {
                let k = t * 2.0;
                (top.0.mix(mid.0, 1.0 - k), lerp(top.1, mid.1, k))
            } else {
                let k = (t - 0.5) * 2.0;
                (mid.0.mix(bot.0, 1.0 - k), lerp(mid.1, bot.1, k))
            };
            if a <= 0.001 {
                continue;
            }
            let dy = py - cy;
            for px_i in x0..x1 {
                let dx = px_i as f32 + 0.5 - cx;
                let dist = rounded_rect_sdf(dx, dy, half_w, half_h, rad);
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px_i, py_i, col, a * cov);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn stroke_rounded_rect(
        &mut self,
        x: f32,
        y: f32,
        rw: f32,
        rh: f32,
        radius: f32,
        lw: f32,
        col: Rgb,
        alpha: f32,
    ) {
        if rw <= 0.0 || rh <= 0.0 || lw <= 0.0 || alpha <= 0.0 {
            return;
        }
        let rad = radius.clamp(0.0, (rw * 0.5).min(rh * 0.5));
        let half_w = rw * 0.5;
        let half_h = rh * 0.5;
        let cx = x + half_w;
        let cy = y + half_h;
        let half_lw = lw * 0.5;
        let pad = half_lw + 1.0;
        let x0 = ((x - pad).floor().max(0.0) as usize).min(self.w);
        let x1 = ((x + rw + pad).ceil().max(0.0) as usize).min(self.w);
        let y0 = ((y - pad).floor().max(0.0) as usize).min(self.h);
        let y1 = ((y + rh + pad).ceil().max(0.0) as usize).min(self.h);
        for py_i in y0..y1 {
            let dy = py_i as f32 + 0.5 - cy;
            for px_i in x0..x1 {
                let dx = px_i as f32 + 0.5 - cx;
                let dist = rounded_rect_sdf(dx, dy, half_w, half_h, rad).abs() - half_lw;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend_px(px_i, py_i, col, alpha * cov);
                }
            }
        }
    }
}

#[inline]
fn rounded_rect_sdf(dx: f32, dy: f32, half_w: f32, half_h: f32, rad: f32) -> f32 {
    let qx = dx.abs() - (half_w - rad);
    let qy = dy.abs() - (half_h - rad);
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    out + inside - rad
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_twelve_jewel_and_pearl_worlds() {
        for slide in ReplayStorySlide::ALL {
            let palette = StoryPalette::resolved(slide, None, Rgb::LILY_FALLBACK);
            assert_eq!(palette.is_light_chrome, slide == ReplayStorySlide::Persona);
            assert_eq!(palette.mesh.len(), 16);
            if slide == ReplayStorySlide::Persona {
                assert!(palette.mesh[5].r > 0.95 && palette.mesh[5].b > 0.95);
                assert_eq!(palette.text, Rgb::LIGHT_INK);
            } else {
                assert_eq!(palette.text, Rgb::WHITE);
            }
        }
    }

    #[test]
    fn artwork_infusion_nudges_focal_mesh_and_preserves_light_contrast() {
        let vivid = Rgb::new(0.10, 0.95, 0.25);
        let base_songs =
            StoryPalette::resolved(ReplayStorySlide::TopSongs, None, Rgb::LILY_FALLBACK);
        let infused_songs =
            StoryPalette::resolved(ReplayStorySlide::TopSongs, Some(vivid), Rgb::LILY_FALLBACK);
        assert_ne!(base_songs.accent, infused_songs.accent);
        assert_ne!(base_songs.mesh[5], infused_songs.mesh[5]);

        let infused_persona =
            StoryPalette::resolved(ReplayStorySlide::Persona, Some(vivid), Rgb::LILY_FALLBACK);
        assert!(infused_persona.is_light_chrome);
        // Pearl background stays light even with vivid artwork infusion.
        assert!(infused_persona.mesh[5].r > 0.90);
    }

    #[test]
    fn palette_cache_enforces_lru_cap_and_canonical_keys() {
        let mut cache = StoryPaletteCache::default();
        for i in 0..16 {
            let url = format!("https://lh3.googleusercontent.com/art{i}=w160-h160-l80-rj");
            cache.insert(&url, Some(Rgb::new(0.1 * (i % 10) as f32, 0.5, 0.8)));
        }
        // Oldest 4 evicted past capacity 12.
        assert!(!cache.contains("https://lh3.googleusercontent.com/art0=w544-h544-l90-rj"));
        assert!(cache.contains("https://lh3.googleusercontent.com/art15=w544-h544-l90-rj"));
        assert!(
            cache
                .vivid_for(Some(
                    "https://lh3.googleusercontent.com/art15=w60-h60-l80-rj"
                ))
                .is_some()
        );
        cache.entries.clear();
        assert!(!cache.contains("https://lh3.googleusercontent.com/art15=w544-h544-l90-rj"));
    }

    #[test]
    fn renders_opaque_backdrops_and_all_custom_charts() {
        let palette = StoryPalette::resolved(ReplayStorySlide::Rhythm, None, Rgb::LILY_FALLBACK);
        let backdrop = render_backdrop(&palette, 90, 160, true);
        assert_eq!((backdrop.width(), backdrop.height()), (90, 160));
        assert!(backdrop.as_slice().iter().all(|p| p.a == 255));

        let pearl = StoryPalette::resolved(ReplayStorySlide::Persona, None, Rgb::LILY_FALLBACK);
        let pearl_bg = render_backdrop(&pearl, 90, 160, true);
        assert!(pearl_bg.as_slice().iter().all(|p| p.a == 255));
        assert!(pearl_bg.as_slice()[0].r > 200);

        let cover_pal = StoryPalette::resolved(ReplayStorySlide::Cover, None, Rgb::LILY_FALLBACK);
        let empty_cover = render_cover_backdrop(&cover_pal, &[], 90, 160);
        assert!(empty_cover.as_slice().iter().all(|p| p.a == 255));

        let mut tile = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
        tile.make_mut_slice()
            .fill(Rgba8Pixel::new(200, 80, 150, 255));
        let mosaic = render_cover_backdrop(&cover_pal, &[Some(tile), None], 90, 160);
        assert!(mosaic.as_slice().iter().all(|p| p.a == 255));

        let vu = render_vu_meter(15_000, &palette, 160, 24);
        assert_eq!((vu.width(), vu.height()), (160, 24));

        let mut months = [0u64; 12];
        months[5] = 420;
        months[6] = 210;
        let spectrum = render_monthly_spectrum(&months, 5, &[], &palette, 160, 96);
        assert_eq!((spectrum.width(), spectrum.height()), (160, 96));

        let mut hours = [0.1f64; 24];
        hours[22] = 1.0;
        let dial = render_rhythm_dial(&hours, 22, Daypart::LateNight, &palette, 128);
        assert_eq!((dial.width(), dial.height()), (128, 128));

        let weeks = vec![0.0, 0.2, 0.5, 0.8, 1.0, 0.7, 0.0];
        let pulse = render_consistency_pulse(&weeks, Some((2, 5)), &palette, 160, 64);
        assert_eq!((pulse.width(), pulse.height()), (160, 64));
    }

    #[test]
    fn grain_tile_is_deterministic_and_varied() {
        let g = grain_tile();
        let min = *g.iter().min().unwrap();
        let max = *g.iter().max().unwrap();
        assert!(max.saturating_sub(min) > 200);
        assert_eq!(g[0], grain_tile()[0]);
    }
}
