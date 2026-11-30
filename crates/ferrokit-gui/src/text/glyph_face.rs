// SPDX-License-Identifier: MIT OR Apache-2.0
//! Font face abstraction for character-to-glyph mapping, metrics, and glyph rasterization.
//!
//! Each platform selects an appropriate rasterizer backend (DirectWrite on Windows, CoreText on
//! macOS, FreeType-role on other Unix platforms, and an outline fallback otherwise) behind the
//! [`GlyphFace`] trait. [`parse_face`] and its siblings are the single entry points for backend
//! selection.

use crate::text::font::SharedFontData;
use crate::text::outline_face::OutlineFace;
use std::sync::Arc;

/// Placement and dimensions of a rasterized glyph in pixels at the requested size.
///
/// `xmin` and `ymin` give the offset of the bitmap's left and bottom edges from the pen position
/// (with `y` growing upwards), so the top-left corner sits at `(x + xmin, baseline - ymin - height)`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GlyphMetrics {
    pub xmin: i32,
    pub ymin: i32,
    pub width: usize,
    pub height: usize,
    pub advance_width: f32,
    pub advance_height: f32,
}

/// Ascent, descent, and leading of a font face in pixels at the requested size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub leading: f32,
    /// When `true`, [`rounded`](Self::rounded) preserves the unrounded values as reported by the
    /// backend (for example, bitmap-strike fonts with `EBLC`, `CBLC`, or `bdat` tables).
    pub unrounded: bool,
}

impl LineMetrics {
    /// Rounds ascent and descent to whole pixels and adjusts leading so the total line height
    /// rounds consistently, unless `unrounded` is set.
    pub fn rounded(self) -> Self {
        if self.unrounded {
            return self;
        }
        let ascent = (self.ascent + 0.5).floor();
        let descent = (self.descent + 0.5).floor();
        let line = (self.ascent + self.descent + self.leading + 0.5).floor();
        Self {
            ascent,
            descent,
            leading: line - ascent - descent,
            unrounded: false,
        }
    }
}

/// Single font face as seen by the text layout and rasterizer pipeline.
pub trait GlyphFace: Send + Sync {
    /// Returns the glyph index for `ch`, or `0` if unmapped.
    fn glyph_index(&self, ch: char) -> u16;

    /// Returns metrics for `glyph_id` at `px` pixels per em without rasterizing.
    fn metrics_indexed(&self, glyph_id: u16, px: f32) -> GlyphMetrics;

    /// Returns metrics and an 8-bit coverage bitmap (row-major, top row first) for `glyph_id` at
    /// `px` pixels per em.
    fn rasterize_indexed(&self, glyph_id: u16, px: f32) -> (GlyphMetrics, Vec<u8>);

    /// Rasterizes `glyph_id` at logical `size` scaled by `scale`.
    ///
    /// Backends that hint or choose rendering modes from logical size override this; the default
    /// rasterizes at `size * scale`.
    fn rasterize_scaled(&self, glyph_id: u16, size: f32, scale: f32) -> (GlyphMetrics, Vec<u8>) {
        self.rasterize_indexed(glyph_id, size * scale)
    }

    /// Returns RGB sub-pixel (LCD) coverage (3 bytes per pixel, top row first) for `glyph_id` at
    /// `size * scale`, or `None` if only grayscale coverage is available.
    fn rasterize_lcd_scaled(
        &self,
        _glyph_id: u16,
        _size: f32,
        _scale: f32,
    ) -> Option<(GlyphMetrics, Vec<u8>)> {
        None
    }

    /// Like [`rasterize_lcd_scaled`](Self::rasterize_lcd_scaled), shifted by `subpixel` (in 26.6
    /// fixed-point pixels from [`subpixel_position`](Self::subpixel_position)).
    fn rasterize_lcd_subpixel(
        &self,
        _glyph_id: u16,
        _size: f32,
        _scale: f32,
        _subpixel: i32,
    ) -> Option<(GlyphMetrics, Vec<u8>)> {
        None
    }

    /// Returns `true` when this face uses the FreeType-role backend.
    fn freetype_engine(&self) -> bool {
        false
    }

    /// Returns `true` when grayscale glyphs from this face require gamma-corrected blending
    /// (for example, CFF faces with stem darkening on FreeType-role backends).
    fn gamma_corrected_blending(&self) -> bool {
        false
    }

    /// Returns `true` when this face supports horizontal sub-pixel glyph positioning.
    fn supports_horizontal_subpixel_positions(&self) -> bool {
        false
    }

    /// Computes the horizontal sub-pixel bucket offset in 26.6 fixed-point pixels for a pen
    /// position `x` (also in 26.6 device pixels).
    fn subpixel_position(&self, _glyph_id: u16, _size: f32, _scale: f32, _x: i64) -> i32 {
        0
    }

    /// Like [`rasterize_scaled`](Self::rasterize_scaled), shifted by `subpixel` (in 26.6
    /// fixed-point pixels).
    fn rasterize_subpixel(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        _subpixel: i32,
    ) -> (GlyphMetrics, Vec<u8>) {
        self.rasterize_scaled(glyph_id, size, scale)
    }

    /// Returns metrics for the glyph mapped from `ch` at `px` pixels per em.
    fn metrics(&self, ch: char, px: f32) -> GlyphMetrics {
        self.metrics_indexed(self.glyph_index(ch), px)
    }

    /// Returns unrounded line metrics at `px` pixels per em, or `None` if unavailable.
    fn line_metrics(&self, _px: f32) -> Option<LineMetrics> {
        None
    }

    /// Returns the average character width in pixels at `px` pixels per em (26.6-aligned), or
    /// `None` if unavailable.
    fn average_char_width(&self, _px: f32) -> Option<f32> {
        None
    }

    /// Returns unrounded cap height in pixels at `px` pixels per em, or `None` if unavailable.
    fn cap_height(&self, _px: f32) -> Option<f32> {
        None
    }

    /// Returns the unhinted glyph outline at `px` pixels per em (origin at baseline, `y` downwards),
    /// or `None` if outlines are unavailable.
    fn glyph_outline(&self, _glyph_id: u16, _px: f32) -> Option<tiny_skia::Path> {
        None
    }

    /// Returns the layout advance width for `glyph_id` at `size` pixels per em, or `None` to keep
    /// the shaper's own advance.
    fn layout_advance_width(&self, _glyph_id: u16, _size: f32, _direct_write: bool) -> Option<f32> {
        None
    }

    /// Returns the right side bearing in pixels at `size` pixels per em, or `None` if unavailable.
    fn right_side_bearing(&self, _glyph_id: u16, _size: f32) -> Option<f32> {
        None
    }

    /// Returns the face index within a font collection file (`.ttc`).
    fn face_index(&self) -> u32 {
        0
    }
}

/// Maximum number of pixels any glyph rasterizer backend will allocate for a single bitmap.
pub(crate) const MAX_GLYPH_PIXELS: usize = 16 * 1024 * 1024;

/// Returns `true` if a `width` x `height` glyph bitmap exceeds [`MAX_GLYPH_PIXELS`] or overflows.
pub(crate) fn exceeds_glyph_budget(width: usize, height: usize) -> bool {
    width
        .checked_mul(height)
        .is_none_or(|n| n > MAX_GLYPH_PIXELS)
}

/// Shared handle to a [`GlyphFace`].
pub type SharedGlyphFace = Arc<dyn GlyphFace>;

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn use_platform_engine() -> bool {
    static CHOICE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        !std::env::var("FERROKIT_FONT_ENGINE").is_ok_and(|v| v.eq_ignore_ascii_case("outline"))
    });
    *CHOICE
}

#[cfg(target_os = "macos")]
fn use_coretext() -> bool {
    static CHOICE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        !std::env::var("FERROKIT_FONT_ENGINE").is_ok_and(|v| v.eq_ignore_ascii_case("outline"))
    });
    *CHOICE
}

/// Parses a glyph face at `face_index` from `data` using the process-wide default hint style.
pub fn parse_face(data: &SharedFontData, face_index: u32) -> Result<SharedGlyphFace, String> {
    parse_face_with_hint_style(
        data,
        face_index,
        crate::text::font_database::default_hint_style(),
    )
}

/// Weight threshold (`DWRITE_FONT_WEIGHT_DEMI_BOLD`) from which DirectWrite requests synthesized
/// bold when the underlying face is lighter.
pub(crate) const DEMI_BOLD: u16 = 600;

/// Parses a glyph face at `face_index` from `data` with the given `hint_style` for a regular
/// upright font request.
pub fn parse_face_with_hint_style(
    data: &SharedFontData,
    face_index: u32,
    hint_style: crate::text::font_database::HintStyle,
) -> Result<SharedGlyphFace, String> {
    parse_face_for_request(data, face_index, hint_style, 400, false)
}

/// Parses a glyph face for a specific `weight` and `italic` request, selecting the platform
/// backend (with DirectWrite simulations on Windows when applicable) and falling back to
/// [`OutlineFace`].
pub fn parse_face_for_request(
    data: &SharedFontData,
    face_index: u32,
    hint_style: crate::text::font_database::HintStyle,
    weight: u16,
    italic: bool,
) -> Result<SharedGlyphFace, String> {
    #[cfg(windows)]
    if use_platform_engine()
        && crate::text::directwrite_face::is_available()
        && let Ok(face) = crate::text::directwrite_face::DirectWriteFace::for_request(
            data.clone(),
            face_index,
            weight,
            italic,
        )
    {
        return Ok(Arc::new(face));
    }
    #[cfg(not(windows))]
    let _ = (weight, italic);
    #[cfg(target_os = "macos")]
    if use_coretext() {
        return crate::text::core_text_face::CoreTextFace::new(data.clone(), face_index)
            .map(|face| Arc::new(face) as SharedGlyphFace);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if use_platform_engine()
        && let Ok(face) =
            crate::text::skrifa_face::SkrifaFace::new(data.clone(), face_index, hint_style)
    {
        return Ok(Arc::new(face));
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let _ = hint_style;
    OutlineFace::new(data.clone(), face_index).map(|f| Arc::new(f) as SharedGlyphFace)
}

/// Parses a glyph face for a variable font named instance with explicit axis values on Windows.
#[cfg(windows)]
pub(crate) fn parse_face_for_instance(
    data: &SharedFontData,
    face_index: u32,
    hint_style: crate::text::font_database::HintStyle,
    weight: u16,
    italic: bool,
    axes: &[(u32, f32)],
) -> Result<SharedGlyphFace, String> {
    if !axes.is_empty()
        && use_platform_engine()
        && crate::text::directwrite_face::is_available()
        && let Ok(face) = crate::text::directwrite_face::DirectWriteFace::for_instance(
            data.clone(),
            face_index,
            weight,
            italic,
            axes,
        )
    {
        return Ok(Arc::new(face));
    }
    parse_face_for_request(data, face_index, hint_style, weight, italic)
}

/// Builds the macOS system UI glyph face using CoreText (or [`OutlineFace`] when outline mode is
/// forced).
#[cfg(target_os = "macos")]
pub(crate) fn parse_system_ui_face(data: &SharedFontData) -> Result<SharedGlyphFace, String> {
    if use_coretext() {
        crate::text::core_text_face::CoreTextFace::system_ui(data.clone())
            .map(|face| Arc::new(face) as SharedGlyphFace)
    } else {
        OutlineFace::new(data.clone(), 0).map(|f| Arc::new(f) as SharedGlyphFace)
    }
}

/// Quantizes a 26.6 fixed-point pen position `x` into one of `count` sub-pixel buckets and returns
/// the bucket offset in 26.6 fixed-point pixels.
///
/// Returns `0` when `count <= 1` or `x == 0`.
pub fn subpixel_bucket_offset(x: i64, count: i64) -> i32 {
    if count <= 1 || x == 0 {
        return 0;
    }
    let v = (x & 63) + 1;
    let fraction = (v * count) >> 6;
    let (a, b) = (fraction << 6, count << 6);
    (((a << 6) + (b >> 1)) / b) as i32
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn glyph_budget_rejects_oversized_and_overflowing_bounds() {
        assert!(!exceeds_glyph_budget(64, 64));
        assert!(!exceeds_glyph_budget(4096, 4096));
        assert!(exceeds_glyph_budget(4097, 4096));
        assert!(exceeds_glyph_budget(49_152, 49_152));
        assert!(exceeds_glyph_budget(usize::MAX, 2));
    }

    #[test]
    fn glyph_budget_rejects_i32_span_bounds() {
        let span = (i32::MAX as i64 - i32::MIN as i64) as usize;
        assert!(exceeds_glyph_budget(span, 1));
        assert!(exceeds_glyph_budget(span, span));
    }
}

#[cfg(test)]
mod subpixel_tests {
    use super::subpixel_bucket_offset;

    #[test]
    fn three_buckets_round_half_up_in_26_6() {
        let offset = |frac64: i64| subpixel_bucket_offset(10 * 64 + frac64, 3);
        assert_eq!(offset(0), 0);
        assert_eq!(offset(20), 0);
        assert_eq!(offset(21), 21);
        assert_eq!(offset(41), 21);
        assert_eq!(offset(42), 43);
        assert_eq!(offset(62), 43);
        // The +1 fixed-point bias shifts the top 1/64 fraction to a full 26.6 pixel.
        assert_eq!(offset(63), 64);
    }

    #[test]
    fn two_and_four_buckets_and_zero_position() {
        assert_eq!(subpixel_bucket_offset(10 * 64 + 30, 2), 0);
        assert_eq!(subpixel_bucket_offset(10 * 64 + 31, 2), 32);
        assert_eq!(subpixel_bucket_offset(10 * 64 + 48, 4), 48);
        assert_eq!(subpixel_bucket_offset(0, 3), 0);
        assert_eq!(subpixel_bucket_offset(10 * 64 + 40, 1), 0);
    }

    #[test]
    fn negative_position_uses_fractional_part_above_floor() {
        // -1/4 px lies 3/4 px above the floor pixel.
        assert_eq!(subpixel_bucket_offset(-16, 4), 48);
    }
}
