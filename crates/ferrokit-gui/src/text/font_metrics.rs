// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::geometry::primitives::RectF;
use crate::text::font::{Font, FontStyle, FontTag, FontWeight, HintingPreference, StyleHint};
use crate::text::glyph_face::LineMetrics;
use crate::text::line_items::{LineItems, TextOption};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// Cache key for shaped horizontal-advance queries, capturing every font attribute that affects
/// glyph shaping.
struct AdvanceKey {
    text: String,
    family: String,
    size_bits: u32,
    weight: FontWeight,
    style: FontStyle,
    /// `(tag_value, feature_value)` pairs in tag order.
    features: Vec<(u32, u32)>,
    letter_spacing_bits: u32,
    hinting_preference: HintingPreference,
    style_hint: StyleHint,
}

impl AdvanceKey {
    fn new(text: &str, font: &Font) -> Self {
        Self {
            text: text.to_owned(),
            family: font.family.clone(),
            size_bits: font.size.to_bits(),
            weight: font.weight,
            style: font.style,
            features: Self::features_of(font).collect(),
            letter_spacing_bits: font.letter_spacing.to_bits(),
            hinting_preference: font.hinting_preference,
            style_hint: font.style_hint,
        }
    }

    fn features_of(font: &Font) -> impl Iterator<Item = (u32, u32)> + '_ {
        font.features()
            .iter()
            .map(|(tag, value)| (tag.value(), *value))
    }

    /// Returns `true` if this key matches `(text, font)` without allocating.
    fn is(&self, text: &str, font: &Font) -> bool {
        self.text == text
            && self.family == font.family
            && self.size_bits == font.size.to_bits()
            && self.weight == font.weight
            && self.style == font.style
            && self.letter_spacing_bits == font.letter_spacing.to_bits()
            && self.features.iter().copied().eq(Self::features_of(font))
            && self.hinting_preference == font.hinting_preference
            && self.style_hint == font.style_hint
    }

    /// Computes a hash of `(text, font)` from borrowed slices so cache hits do not allocate.
    fn hash_of(text: &str, font: &Font) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        font.family.hash(&mut hasher);
        font.size.to_bits().hash(&mut hasher);
        font.weight.hash(&mut hasher);
        font.style.hash(&mut hasher);
        for feature in Self::features_of(font) {
            feature.hash(&mut hasher);
        }
        font.letter_spacing.to_bits().hash(&mut hasher);
        font.hinting_preference.hash(&mut hasher);
        font.style_hint.hash(&mut hasher);
        hasher.finish()
    }
}

struct AdvanceCache {
    generation: u64,
    /// Buckets indexed by [`AdvanceKey::hash_of`].
    map: HashMap<u64, Vec<(AdvanceKey, f32)>>,
    /// Total number of cached entries across all buckets.
    len: usize,
}

/// Maximum number of cached advance entries per thread before clearing.
const ADVANCE_CACHE_MAX: usize = 4096;
/// Maximum number of cached line-metrics entries per thread before clearing.
const LINE_CACHE_MAX: usize = 512;

thread_local! {
    static ADVANCE_CACHE: RefCell<AdvanceCache> = RefCell::new(AdvanceCache {
        generation: 0,
        map: HashMap::new(),
        len: 0,
    });
    static LINE_CACHE: RefCell<LineCache> = RefCell::new(LineCache {
        generation: 0,
        map: HashMap::new(),
    });
}

/// Rounds a value to the nearest integer with halves rounding toward positive infinity
/// (matching 26.6 fixed-point integer rounding, including for negative leadings).
fn round_half_up(value: f32) -> f32 {
    (value + 0.5).floor()
}

/// Cache key for per-face line-metrics queries.
#[derive(Debug, Hash, PartialEq, Eq)]
struct LineKey {
    family: String,
    size_bits: u32,
    weight: FontWeight,
    style: FontStyle,
    style_hint: StyleHint,
}

struct LineCache {
    generation: u64,
    map: HashMap<LineKey, (Option<LineMetrics>, Option<f32>)>,
}

/// Font metrics engine providing whole-pixel and sub-pixel (26.6 fixed-point) measurements.
///
/// Used for text layout, vertical centering, bounding-box calculation, and text elision.
#[derive(Debug, Clone, PartialEq)]
pub struct FontMetrics {
    /// Distance from baseline to the top of a line, in whole pixels.
    pub ascent: f32,
    /// Distance from baseline to the bottom of a line, in whole pixels.
    pub descent: f32,
    /// Inter-line leading spacing requested by the font, in whole pixels.
    pub line_gap: f32,
    /// Line height: `ascent + descent` when derived via [`from_font`](Self::from_font), or
    /// `ascent + descent + line_gap` when constructed via [`new`](Self::new).
    pub height: f32,
    /// Engine average character width in 26.6 sub-pixel precision (see
    /// [`rounded_average_char_width`](Self::rounded_average_char_width) for the whole-pixel value).
    pub average_char_width: f32,
}

impl FontMetrics {
    /// Creates a new `FontMetrics` with explicit values.
    pub fn new(ascent: f32, descent: f32, line_gap: f32, average_char_width: f32) -> Self {
        let height = ascent + descent + line_gap;
        Self {
            ascent,
            descent,
            line_gap,
            height,
            average_char_width,
        }
    }

    /// Derives whole-pixel and sub-pixel font metrics for `font`.
    ///
    /// Resolves the primary face (in-memory font data or installed system family / platform
    /// style-hint fallback such as Tahoma on Windows, fontconfig on Linux, or CoreText on macOS)
    /// and reads [`GlyphFace::line_metrics`] and [`GlyphFace::average_char_width`].
    /// `ascent`, `descent`, and `line_gap` are rounded to whole pixels (halves toward +infinity),
    /// and `height` is `ascent + descent` (excluding `line_gap`, which is included by
    /// [`line_spacing`](Self::line_spacing)). If no face resolves or `size <= 0.0`, synthetic
    /// proportions (`0.8 * size`, `0.2 * size`, `0.1 * size`, `0.6 * size`) are returned.
    ///
    /// [`GlyphFace::line_metrics`]: crate::text::glyph_face::GlyphFace::line_metrics
    /// [`GlyphFace::average_char_width`]: crate::text::glyph_face::GlyphFace::average_char_width
    pub fn from_font(font: &Font) -> Self {
        let size = font.size;
        let (line, average) = Self::face_metrics(font);
        let average_char_width = average.unwrap_or(size * 0.6);
        if let Some(line) = line {
            let engine = Self::engine_line_metrics(line, font);
            let ascent = round_half_up(engine.ascent);
            let descent = round_half_up(engine.descent);
            return Self {
                ascent,
                descent,
                line_gap: round_half_up(engine.leading),
                height: ascent + descent,
                average_char_width,
            };
        }
        let ascent = size * 0.8;
        let descent = size * 0.2;
        let line_gap = size * 0.1;
        Self::new(ascent, descent, line_gap, average_char_width)
    }

    /// Total line-to-line spacing: `ascent + descent + line_gap`, each rounded to whole pixels.
    #[inline]
    pub fn line_spacing(&self) -> f32 {
        self.ascent + self.descent + self.line_gap
    }

    /// Average character width rounded to a whole pixel.
    #[inline]
    pub fn rounded_average_char_width(&self) -> f32 {
        round_half_up(self.average_char_width)
    }

    /// OS/2 cap height truncated to 26.6 fixed-point precision, or `None` if the font cannot be
    /// resolved from the system database (or carries in-memory data / non-positive size).
    pub fn cap_height(font: &Font) -> Option<f32> {
        if font.font_data.is_some() || font.size <= 0.0 {
            return None;
        }
        let cap = crate::text::font_database::primary_face_cap_height(font)?;
        Some((cap * 64.0).floor() / 64.0)
    }

    /// Unrounded single-line layout height (`engine.ascent + engine.descent`) in 26.6 sub-pixel
    /// units when the backend supports sub-pixel positioning, or whole pixels otherwise.
    ///
    /// Because `ascent` and `descent` are summed before ceiling rather than rounded individually,
    /// this can differ by 1 px from [`FontMetrics::height`].
    pub fn layout_height(font: &Font) -> f32 {
        match Self::face_metrics(font).0 {
            Some(line) => {
                let engine = Self::engine_line_metrics(line, font);
                engine.ascent + engine.descent
            }
            None => Self::from_font(font).height,
        }
    }

    /// Single-line layout height ([`layout_height`](Self::layout_height)) rounded up with `ceil`.
    pub fn line_height(font: &Font) -> f32 {
        Self::layout_height(font).ceil()
    }

    /// Sub-pixel (26.6) engine `ascent`, `descent`, and `leading` for `font`, or `None` if no face
    /// resolves.
    pub fn engine_metrics(font: &Font) -> Option<LineMetrics> {
        Self::face_metrics(font)
            .0
            .map(|line| Self::engine_line_metrics(line, font))
    }

    /// Sub-pixel (26.6) engine leading for `font`, or `0.0` if no face resolves.
    pub fn layout_leading(font: &Font) -> f32 {
        Self::face_metrics(font)
            .0
            .map_or(0.0, |line| Self::engine_line_metrics(line, font).leading)
    }

    /// Baseline-to-baseline pitch between consecutive lines:
    /// `(layout_height + layout_leading).ceil()`, so `n` lines span
    /// `(n - 1) * line_pitch + line_height`.
    pub fn line_pitch(font: &Font) -> f32 {
        (Self::layout_height(font) + Self::layout_leading(font)).ceil()
    }

    /// Returns the maximum `(ascent, descent)` across all font engines used by `text` when
    /// fallback engines are involved, or `None` if only the primary engine is used.
    pub fn fallback_line_metrics(font: &Font, text: &str) -> Option<(f32, f32)> {
        if font.font_data.is_some() || font.size <= 0.0 || text.is_empty() {
            return None;
        }
        let engines = crate::text::font_database::resolve_font_engines_for_text_global(font, text);
        if engines.len() < 2 {
            return None;
        }
        let runs = crate::text::glyph_layout::GlyphLayout::partition_into_runs(text, &engines);
        if runs.iter().all(|run| run.engine_index == 0) {
            return None;
        }
        let (mut ascent, mut descent) = (0.0f32, 0.0f32);
        for run in &runs {
            let Some(line) = engines[run.engine_index].face.line_metrics(font.size) else {
                continue;
            };
            let engine = Self::engine_line_metrics(line, font);
            ascent = ascent.max(engine.ascent);
            descent = descent.max(engine.descent);
        }
        Some((ascent, descent))
    }

    /// Single-line [`layout_height`](Self::layout_height) for `text`, incorporating any fallback
    /// font engines via [`fallback_line_metrics`](Self::fallback_line_metrics).
    pub fn layout_height_for_text(font: &Font, text: &str) -> f32 {
        match Self::fallback_line_metrics(font, text) {
            Some((ascent, descent)) => ascent + descent,
            None => Self::layout_height(font),
        }
    }

    /// Resolves and caches `(line_metrics, average_char_width)` for system fonts; in-memory fonts
    /// bypass the cache.
    fn face_metrics(font: &Font) -> (Option<LineMetrics>, Option<f32>) {
        if font.size <= 0.0 {
            return (None, None);
        }
        if font.font_data.is_some() {
            return crate::text::font_database::primary_face_metrics(font);
        }
        let generation = crate::text::font_database::font_generation();
        let key = LineKey {
            family: font.family.clone(),
            size_bits: font.size.to_bits(),
            weight: font.weight,
            style: font.style,
            style_hint: font.style_hint,
        };
        let hit = LINE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.generation != generation {
                cache.map.clear();
                cache.generation = generation;
            }
            cache.map.get(&key).copied()
        });
        if let Some(found) = hit {
            return found;
        }
        let found = crate::text::font_database::primary_face_metrics(font);
        LINE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.map.len() >= LINE_CACHE_MAX {
                cache.map.clear();
            }
            cache.map.insert(key, found);
        });
        found
    }

    /// Returns `line` unrounded when the backend supports sub-pixel glyph positioning, or
    /// integer-rounded otherwise.
    fn engine_line_metrics(line: LineMetrics, font: &Font) -> LineMetrics {
        if crate::text::font_database::font_has_subpixel_positions(font) {
            line
        } else {
            line.rounded()
        }
    }

    /// Inter-line leading spacing.
    #[inline]
    pub fn leading(&self) -> f32 {
        self.line_gap
    }

    /// Estimates the horizontal advance width of `text` using character-class heuristics.
    pub fn horizontal_advance(&self, text: &str, font: &Font) -> f32 {
        let mut total_width = 0.0;
        let tnum = font.feature_value(FontTag::TNUM) != 0;

        for ch in text.chars() {
            let width = if tnum && ch.is_ascii_digit() {
                self.average_char_width * 1.05
            } else if crate::text::glyph_layout::is_zero_width(ch) {
                0.0
            } else {
                match ch {
                    ' ' => self.average_char_width * 0.5,
                    '.' | ',' | ':' | ';' | '!' | '|' | '\'' | '`' => {
                        self.average_char_width * 0.35
                    }
                    'i' | 'l' | 'j' | 'I' | 't' => self.average_char_width * 0.45,
                    'w' | 'm' | 'W' | 'M' => self.average_char_width * 1.3,
                    _ if ch.is_ascii() => self.average_char_width,
                    _ => self.average_char_width * 1.8,
                }
            };
            total_width += width;
        }

        total_width
    }

    /// Calculates the exact horizontal advance width using the global font database and OpenType
    /// glyph shaper, caching results for system fonts.
    pub fn horizontal_advance_exact(&self, text: &str, font: &Font) -> f32 {
        let text = Self::before_variable_length_separator(text);
        if text.is_empty() {
            return 0.0;
        }
        if font.font_data.is_some() {
            return self.shape_advance(text, font);
        }
        let generation = crate::text::font_database::font_generation();
        let hash = AdvanceKey::hash_of(text, font);
        let hit = ADVANCE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.generation != generation {
                cache.map.clear();
                cache.len = 0;
                cache.generation = generation;
            }
            cache
                .map
                .get(&hash)?
                .iter()
                .find(|(key, _)| key.is(text, font))
                .map(|&(_, width)| width)
        });
        if let Some(width) = hit {
            return width;
        }
        let width = {
            let _trace = crate::startup_trace::span_min(0.5, || {
                format!(
                    "shape_advance miss {:?} {:?} {}px",
                    text, font.family, font.size
                )
            });
            self.shape_advance(text, font)
        };
        ADVANCE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.len >= ADVANCE_CACHE_MAX {
                cache.map.clear();
                cache.len = 0;
            }
            cache
                .map
                .entry(hash)
                .or_default()
                .push((AdvanceKey::new(text, font), width));
            cache.len += 1;
        });
        width
    }

    fn shape_advance(&self, text: &str, font: &Font) -> f32 {
        LineItems::new(text, font, &TextOption::default()).width()
    }

    /// Exact horizontal advance of `text` itemized with the text direction and tab-stop settings of
    /// `option`. Delegates to [`horizontal_advance_exact`](Self::horizontal_advance_exact) when
    /// `option` is the default.
    pub fn horizontal_advance_with_option(
        &self,
        text: &str,
        font: &Font,
        option: &TextOption,
    ) -> f32 {
        let text = Self::before_variable_length_separator(text);
        if text.is_empty() {
            return 0.0;
        }
        if *option == TextOption::default() {
            return self.horizontal_advance_exact(text, font);
        }
        LineItems::new(text, font, option).width()
    }

    /// Truncates `text` at the first U+009C (STRING TERMINATOR) control character.
    fn before_variable_length_separator(text: &str) -> &str {
        text.split('\u{9c}').next().unwrap_or("")
    }

    /// Returns the advance of every grapheme cluster in `text`, shaped as a single string so
    /// kerning, ligatures, and contextual forms across grapheme boundaries are preserved.
    pub fn grapheme_advances(&self, text: &str, font: &Font) -> Vec<f32> {
        use unicode_segmentation::UnicodeSegmentation;
        let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(idx, _)| idx).collect();
        starts.push(text.len());
        self.grapheme_advances_at(text, &starts, font)
    }

    /// [`grapheme_advances`](Self::grapheme_advances) for precomputed grapheme byte-start offsets
    /// (terminated by `text.len()`).
    pub(crate) fn grapheme_advances_at(
        &self,
        text: &str,
        starts: &[usize],
        font: &Font,
    ) -> Vec<f32> {
        match Self::shape_paragraph(text, font) {
            Some((_, layout)) => layout.grapheme_advances(starts),
            None => self.heuristic_grapheme_advances(text, starts, font),
        }
    }

    /// Shapes `text` as a single paragraph, returning the resolved font engines and glyph layout,
    /// or `None` when no font resolves or the shaped width is zero.
    pub(crate) fn shape_paragraph(
        text: &str,
        font: &Font,
    ) -> Option<(
        Vec<crate::text::glyph_layout::FontEngine>,
        crate::text::glyph_layout::GlyphLayout,
    )> {
        Self::shape_paragraph_directed(text, font, None)
    }

    /// [`shape_paragraph`](Self::shape_paragraph) with an explicit base direction override.
    pub(crate) fn shape_paragraph_directed(
        text: &str,
        font: &Font,
        right_to_left: Option<bool>,
    ) -> Option<(
        Vec<crate::text::glyph_layout::FontEngine>,
        crate::text::glyph_layout::GlyphLayout,
    )> {
        if text.is_empty() {
            return None;
        }
        let engines = crate::text::font_database::resolve_font_engines_for_text_global(font, text);
        if engines.is_empty() {
            return None;
        }
        let layout = crate::text::glyph_layout::GlyphLayout::shape_with_engines_directed(
            text,
            font,
            &engines,
            right_to_left,
        );
        (layout.width > 0.0).then_some((engines, layout))
    }

    /// Per-grapheme advances derived from the character-class heuristic when shaping produces no
    /// layout.
    pub(crate) fn heuristic_grapheme_advances(
        &self,
        text: &str,
        starts: &[usize],
        font: &Font,
    ) -> Vec<f32> {
        starts
            .windows(2)
            .map(|window| self.horizontal_advance(&text[window[0]..window[1]], font))
            .collect()
    }

    /// Calculates the exact bounding rectangle of `text` using OpenType glyph shaping.
    pub fn bounding_rect_exact(&self, text: &str, font: &Font) -> RectF {
        let width = self.horizontal_advance_exact(text, font);
        RectF {
            x: 0.0,
            y: -self.ascent,
            width,
            height: self.height,
        }
    }

    /// Calculates the bounding rectangle of `text` using the heuristic horizontal advance.
    pub fn bounding_rect(&self, text: &str, font: &Font) -> RectF {
        let width = self.horizontal_advance(text, font);
        RectF {
            x: 0.0,
            y: -self.ascent,
            width,
            height: self.height,
        }
    }

    /// Returns `text` truncated with `"..."` if its heuristic width exceeds `max_width`.
    pub fn elided_text(&self, text: &str, max_width: f32, font: &Font) -> String {
        if self.horizontal_advance(text, font) <= max_width {
            return text.to_string();
        }
        let ellipsis = "...";
        let ellipsis_width = self.horizontal_advance(ellipsis, font);
        if ellipsis_width >= max_width {
            return String::new();
        }

        let mut result = String::new();
        for ch in text.chars() {
            let mut candidate = result.clone();
            candidate.push(ch);
            if self.horizontal_advance(&candidate, font) + ellipsis_width > max_width {
                break;
            }
            result.push(ch);
        }
        result.push_str(ellipsis);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::font::Font;

    /// Default-ignorable characters and line/paragraph separators have zero advance regardless of
    /// fallback glyphs, and do not add width when inserted between visible characters.
    #[test]
    fn zero_width_characters_have_no_width_as_in_qt() {
        let font = Font::new("FerrokitOracleText", 16.0).with_font_data(
            crate::text::font::SharedFontData::from_vec(
                include_bytes!("../../tests/data/oracle_text.ttf").to_vec(),
            ),
        );
        let metrics = FontMetrics::from_font(&font);
        let ab = metrics.horizontal_advance_exact("ab", &font);
        let ab_graphemes = metrics.grapheme_advances("ab", &font);
        let mut wrong = Vec::new();
        for c in [
            '\u{2029}', '\u{2028}', '\u{61c}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', '\u{fe00}', '\u{fe0f}',
            '\u{ad}', '\u{200b}', '\u{200d}', '\u{2060}', '\u{feff}',
        ] {
            let alone = c.to_string();
            let between = format!("a{c}b");
            let heuristic = metrics.horizontal_advance(&alone, &font);
            let exact = metrics.horizontal_advance_exact(&alone, &font);
            let exact_between = metrics.horizontal_advance_exact(&between, &font);
            let graphemes = metrics.grapheme_advances(&between, &font);
            let expected_graphemes = if graphemes.len() == 2 {
                ab_graphemes.clone()
            } else {
                vec![ab_graphemes[0], 0.0, ab_graphemes[1]]
            };
            if heuristic != 0.0
                || exact != 0.0
                || exact_between != ab
                || graphemes != expected_graphemes
            {
                wrong.push(format!(
                    "{c:?}: heuristic {heuristic}, exact {exact}, exact a_b {exact_between} \
                     (ab {ab}), grapheme advances {graphemes:?} (want {expected_graphemes:?})"
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        assert!(metrics.horizontal_advance("a", &font) > 0.0);
    }

    /// Borrowed cache lookup matches only identical queries and hashes equal queries alike.
    #[test]
    fn advance_keys_match_only_their_own_query() {
        let font = Font::new("Arial", 12.0).with_feature(FontTag::TNUM, 1);
        let key = AdvanceKey::new("Wa", &font);
        assert!(key.is("Wa", &font));
        assert_eq!(
            AdvanceKey::hash_of("Wa", &font),
            AdvanceKey::hash_of("Wa", &font.clone())
        );
        let mut spaced = font.clone();
        spaced.letter_spacing = 1.0;
        let others = [
            Font::new("Arial", 12.0),
            Font::new("Arial", 12.0).with_feature(FontTag::TNUM, 0),
            Font::new("Arial", 13.0).with_feature(FontTag::TNUM, 1),
            Font::new("Arial Black", 12.0).with_feature(FontTag::TNUM, 1),
            font.clone().with_weight(FontWeight::Bold),
            font.clone().with_style(FontStyle::Italic),
            spaced,
            font.clone().with_style_hint(StyleHint::Times),
        ];
        for other in &others {
            assert!(!key.is("Wa", other), "{other:?}");
        }
        assert!(!key.is("Wa ", &font));
        assert!(!key.is("W", &font));
    }

    /// Whole-pixel ascent/descent of Segoe UI on Windows (11px -> 12/3 = 15, 12px -> 13/3 = 16).
    #[test]
    fn test_font_metrics_follow_the_face_like_qt() {
        if !std::path::Path::new("C:/Windows/Fonts/segoeui.ttf").exists() {
            return;
        }
        let m11 = FontMetrics::from_font(&Font::new("Segoe UI", 11.0));
        assert_eq!((m11.ascent, m11.descent, m11.height), (12.0, 3.0, 15.0));
        let m12 = FontMetrics::from_font(&Font::new("Segoe UI", 12.0));
        assert_eq!((m12.ascent, m12.descent, m12.height), (13.0, 3.0, 16.0));
    }

    #[test]
    fn test_font_metrics_bounding_rect() {
        let font = Font::new("Segoe UI", 10.0);
        let metrics = FontMetrics::from_font(&font);
        let rect = metrics.bounding_rect("Hello", &font);

        assert_eq!(rect.x, 0.0);
        assert_eq!(rect.y, -metrics.ascent);
        assert_eq!(rect.height, metrics.height);
        assert!(rect.width > 0.0);
    }

    #[test]
    fn test_tabular_numbers_stability() {
        let font_tnum = Font::new("Consolas", 12.0).with_feature(FontTag::TNUM, 1);
        let metrics = FontMetrics::from_font(&font_tnum);

        let w1 = metrics.horizontal_advance("1111", &font_tnum);
        let w2 = metrics.horizontal_advance("8888", &font_tnum);
        assert_eq!(
            w1, w2,
            "Tabular numbers advance for 1111 and 8888 must match"
        );
    }

    #[test]
    fn test_elided_text() {
        let font = Font::new("Segoe UI", 12.0);
        let metrics = FontMetrics::from_font(&font);
        let full_text = "Claude HUD Monitor Real-Time Status Notification";

        let elided = metrics.elided_text(full_text, 100.0, &font);
        assert!(elided.ends_with("..."));
        assert!(metrics.horizontal_advance(&elided, &font) <= 100.0);

        let short_text = "OK";
        assert_eq!(metrics.elided_text(short_text, 200.0, &font), "OK");
    }

    #[cfg(windows)]
    #[test]
    fn test_style_hint_substitute_metrics_parity_with_qt() {
        use std::path::Path;
        assert!(
            Path::new("C:/Windows/Fonts/tahoma.ttf").exists()
                || Path::new("C:/Windows/Fonts/Tahoma.ttf").exists(),
            "Tahoma must be installed on Windows"
        );
        assert!(
            Path::new("C:/Windows/Fonts/arial.ttf").exists()
                || Path::new("C:/Windows/Fonts/Arial.ttf").exists(),
            "Arial must be installed on Windows"
        );
        assert!(
            Path::new("C:/Windows/Fonts/cour.ttf").exists()
                || Path::new("C:/Windows/Fonts/Cour.ttf").exists(),
            "Courier New (cour.ttf) must be installed on Windows"
        );

        let non_existent = "NoSuchFontFamilyXYZNonExistent";
        for px in [12.0, 16.0, 20.0] {
            // AnyStyle (default) -> Tahoma
            let missing_default = Font::new(non_existent, px);
            let tahoma = Font::new("Tahoma", px);
            let m_missing = FontMetrics::from_font(&missing_default);
            let m_tahoma = FontMetrics::from_font(&tahoma);
            assert_eq!(m_missing, m_tahoma, "AnyStyle at {px}px must equal Tahoma");
            let expected_height = match px as i32 {
                12 => 14.0,
                16 => 19.0,
                20 => 24.0,
                _ => unreachable!(),
            };
            assert_eq!(m_missing.height, expected_height, "Tahoma height at {px}px");

            let missing_anystyle = Font::new(non_existent, px).with_style_hint(StyleHint::AnyStyle);
            assert_eq!(FontMetrics::from_font(&missing_anystyle), m_tahoma);

            // Helvetica / SansSerif -> Arial
            let missing_helvetica =
                Font::new(non_existent, px).with_style_hint(StyleHint::Helvetica);
            let missing_sans_serif =
                Font::new(non_existent, px).with_style_hint(StyleHint::SansSerif);
            let arial = Font::new("Arial", px);
            let m_arial = FontMetrics::from_font(&arial);
            assert_eq!(
                FontMetrics::from_font(&missing_helvetica),
                m_arial,
                "Helvetica at {px}px must equal Arial"
            );
            assert_eq!(
                FontMetrics::from_font(&missing_sans_serif),
                m_arial,
                "SansSerif at {px}px must equal Arial"
            );

            // Courier / TypeWriter -> Courier New
            let missing_courier = Font::new(non_existent, px).with_style_hint(StyleHint::Courier);
            let missing_typewriter =
                Font::new(non_existent, px).with_style_hint(StyleHint::TypeWriter);
            let courier_new = Font::new("Courier New", px);
            let m_courier = FontMetrics::from_font(&courier_new);
            assert_eq!(
                FontMetrics::from_font(&missing_courier),
                m_courier,
                "Courier at {px}px must equal Courier New"
            );
            assert_eq!(
                FontMetrics::from_font(&missing_typewriter),
                m_courier,
                "TypeWriter at {px}px must equal Courier New"
            );
        }

        // Fonts differing only by style hint must not share a cache entry.
        let font_a = Font::new(non_existent, 12.0).with_style_hint(StyleHint::AnyStyle);
        let font_b = Font::new(non_existent, 12.0).with_style_hint(StyleHint::Helvetica);
        let font_c = Font::new(non_existent, 12.0).with_style_hint(StyleHint::Courier);

        let _ = FontMetrics::from_font(&font_a);
        let _ = FontMetrics::from_font(&font_b);
        let _ = FontMetrics::from_font(&font_c);

        LINE_CACHE.with(|cache| {
            let map = &cache.borrow().map;
            let key_a = LineKey {
                family: font_a.family.clone(),
                size_bits: font_a.size.to_bits(),
                weight: font_a.weight,
                style: font_a.style,
                style_hint: StyleHint::AnyStyle,
            };
            let key_b = LineKey {
                family: font_b.family.clone(),
                size_bits: font_b.size.to_bits(),
                weight: font_b.weight,
                style: font_b.style,
                style_hint: StyleHint::Helvetica,
            };
            let key_c = LineKey {
                family: font_c.family.clone(),
                size_bits: font_c.size.to_bits(),
                weight: font_c.weight,
                style: font_c.style,
                style_hint: StyleHint::Courier,
            };
            assert!(
                map.contains_key(&key_a),
                "Cache must contain AnyStyle entry"
            );
            assert!(
                map.contains_key(&key_b),
                "Cache must contain Helvetica entry"
            );
            assert!(map.contains_key(&key_c), "Cache must contain Courier entry");
            assert_ne!(map.get(&key_a), map.get(&key_b));
            assert_ne!(map.get(&key_a), map.get(&key_c));
            assert_ne!(map.get(&key_b), map.get(&key_c));
        });

        let inst_a = Font::new("Arial", 12.0).with_style_hint(StyleHint::AnyStyle);
        let inst_b = Font::new("Arial", 12.0).with_style_hint(StyleHint::Helvetica);
        let _ = FontMetrics::from_font(&inst_a);
        let _ = FontMetrics::from_font(&inst_b);
        LINE_CACHE.with(|cache| {
            let map = &cache.borrow().map;
            let key_a = LineKey {
                family: inst_a.family.clone(),
                size_bits: inst_a.size.to_bits(),
                weight: inst_a.weight,
                style: inst_a.style,
                style_hint: StyleHint::AnyStyle,
            };
            let key_b = LineKey {
                family: inst_b.family.clone(),
                size_bits: inst_b.size.to_bits(),
                weight: inst_b.weight,
                style: inst_b.style,
                style_hint: StyleHint::Helvetica,
            };
            assert!(map.contains_key(&key_a));
            assert!(map.contains_key(&key_b));
            assert_ne!(key_a, key_b);
        });

        let arial_plain = Font::new("Arial", 12.0);
        let segoe_plain = Font::new("Segoe UI", 12.0);
        assert_eq!(
            FontMetrics::from_font(&arial_plain),
            FontMetrics::from_font(&Font::new("Arial", 12.0).with_style_hint(StyleHint::AnyStyle))
        );
        assert_eq!(
            FontMetrics::from_font(&segoe_plain),
            FontMetrics::from_font(
                &Font::new("Segoe UI", 12.0).with_style_hint(StyleHint::AnyStyle)
            )
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn test_style_hint_substitute_metrics_parity_with_qt_linux() {
        let non_existent = "NoSuchFontXYZ";

        if !crate::text::font_database::is_fontconfig_available() {
            for px in [12.0, 16.0, 20.0] {
                let font = Font::new(non_existent, px);
                let m = FontMetrics::from_font(&font);
                assert_eq!(m.ascent, px * 0.8);
                assert_eq!(m.descent, px * 0.2);
                assert_eq!(m.line_gap, px * 0.1);
                assert_eq!(m.height, m.ascent + m.descent + m.line_gap);
                assert_eq!(m.average_char_width, px * 0.6);
            }
            return;
        }

        let hints = [
            StyleHint::AnyStyle,
            StyleHint::SansSerif,
            StyleHint::Serif,
            StyleHint::Monospace,
            StyleHint::TypeWriter,
            StyleHint::Cursive,
            StyleHint::Fantasy,
            StyleHint::System,
        ];
        for hint in hints {
            let candidates = crate::text::font_database::query_fontconfig_fallbacks(
                &non_existent.to_ascii_lowercase(),
                false,
                hint,
            );
            for px in [12.0f32, 16.0, 20.0] {
                let resolved = candidates
                    .iter()
                    .find(|c| {
                        FontMetrics::engine_metrics(
                            &Font::new(c.as_str(), px).with_style_hint(hint),
                        )
                        .is_some()
                    })
                    .expect("fontconfig lists no family this machine can load");
                let m = FontMetrics::from_font(&Font::new(non_existent, px).with_style_hint(hint));
                let expected =
                    FontMetrics::from_font(&Font::new(resolved.as_str(), px).with_style_hint(hint));
                assert_eq!(
                    m, expected,
                    "{hint:?} at {px}px must have the metrics of {resolved}, the first listed family that loads"
                );
            }
        }
    }
}
