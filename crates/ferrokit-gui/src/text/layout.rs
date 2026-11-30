// SPDX-License-Identifier: MIT OR Apache-2.0
//! Multi-line text flow, UAX #14 line breaking, UAX #9 bidirectional ordering, and layout engine.
//!
//! Coordinates OpenType shaping, word wrapping, IME pre-edit composition display,
//! selection highlighting, right-side-bearing overhang accounting, and drawing to `Painter`.

use crate::alignment::Alignment;
use crate::geometry::primitives::{PointF, RectF};
use crate::paint::painter::Painter;
use crate::text::bidi;
use crate::text::font::Font;
use crate::text::font_metrics::FontMetrics;
use crate::text::format::FormatRange;
use crate::text::glyph_layout::{FontEngine, GlyphLayout, PositionedGlyph};
use crate::text::line::{Edge, TextLine};
use crate::text::position::TextPosition;
use std::sync::Arc;
use tiny_skia::Color;
use unicode_segmentation::UnicodeSegmentation;

/// One paragraph (text between unshaped line/paragraph breaks) as shaped by a font,
/// retained so rendering uses the exact glyphs and pen positions from shaping.
struct ShapedParagraph {
    /// First grapheme index of the paragraph in the composite text.
    first: usize,
    /// Exclusive end grapheme index of the paragraph in the composite text.
    end: usize,
    /// Byte offset of the paragraph in the composite text; glyph clusters are relative to this.
    base: usize,
    /// Font engines referenced by each glyph's `font_index`.
    engines: Vec<FontEngine>,
    /// Shaped glyph output.
    layout: GlyphLayout,
    /// Cumulative pen X before each grapheme of the paragraph, plus its total end advance.
    pen: Vec<f32>,
    /// Whether glyph clusters are monotonically non-decreasing (left-to-right order).
    logical_order: bool,
}

impl ShapedParagraph {
    /// Returns glyphs whose cluster starts within byte range `lo..hi` of the paragraph.
    ///
    /// A ligature glyph spanning a boundary belongs to the range where its cluster begins,
    /// ensuring a line break inside a ligature draws it once on the first line.
    fn glyphs_in(&self, lo: usize, hi: usize) -> Vec<&PositionedGlyph> {
        if self.logical_order {
            let glyphs = &self.layout.glyphs;
            let start = glyphs.partition_point(|g| g.cluster < lo);
            let end = glyphs.partition_point(|g| g.cluster < hi);
            glyphs[start..end.max(start)].iter().collect()
        } else {
            self.glyphs_in_by_scan(lo, hi)
        }
    }

    /// Linear-scan fallback for glyphs in visual (right-to-left) order.
    fn glyphs_in_by_scan(&self, lo: usize, hi: usize) -> Vec<&PositionedGlyph> {
        self.layout
            .glyphs
            .iter()
            .filter(|g| g.cluster >= lo && g.cluster < hi)
            .collect()
    }
}

impl std::fmt::Debug for ShapedParagraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShapedParagraph")
            .field("graphemes", &(self.first..self.end))
            .field("glyphs", &self.layout.glyphs.len())
            .finish()
    }
}

/// Unicode Line Separator (U+2028): ends the current line and produces a subsequent line.
const LINE_SEPARATOR: &str = "\u{2028}";

/// Unicode Paragraph Separator (U+2029): zero-width break opportunity that hangs like space.
const PARAGRAPH_SEPARATOR: &str = "\u{2029}";

/// Default distance between tab stops in pixels when no custom positive distance is set.
pub const DEFAULT_TAB_STOP_DISTANCE: f32 = 80.0;

/// Computes the horizontal advance of a tab at pen position `x` for `distance`.
///
/// Non-positive or non-finite `distance` falls back to [`DEFAULT_TAB_STOP_DISTANCE`].
/// Both `distance` and the stop quotient are quantized to 26.6 fixed-point (1/64 px)
/// so a pen position on or just shy of a stop advances to the next stop.
pub(crate) fn tab_width(x: f32, distance: f32) -> f32 {
    let distance = if distance.is_finite() && distance > 0.0 {
        f64::from(distance)
    } else {
        f64::from(DEFAULT_TAB_STOP_DISTANCE)
    };
    let distance = ((distance * 64.0).trunc() / 64.0).max(1.0 / 64.0);
    let x = f64::from(x);
    let stops = ((x / distance * 64.0 + 0.5).floor() / 64.0).floor();
    ((stops + 1.0) * distance - x) as f32
}

/// Returns `true` if `grapheme` is excluded from shaping and drawing and has zero advance
/// (`\n`, `\r`, `\r\n`, U+2028, U+2029).
pub(crate) fn is_unshaped(grapheme: &str) -> bool {
    matches!(grapheme, "\n" | "\r" | "\r\n")
        || grapheme == LINE_SEPARATOR
        || grapheme == PARAGRAPH_SEPARATOR
}

/// Returns `true` if `grapheme` is whitespace that hangs past the wrap width instead of
/// triggering a wrap (spaces, tabs, zero-width space, `\n`, `\r`, `\r\n`; excludes no-break
/// spaces and U+2028/U+2029).
fn is_hanging_space(grapheme: &str) -> bool {
    matches!(grapheme, "\n" | "\r" | "\r\n")
        || grapheme.chars().all(|c| {
            c == '\u{200b}'
                || (c.is_whitespace()
                    && !matches!(
                        c,
                        '\n' | '\r'
                            | '\u{b}'
                            | '\u{c}'
                            | '\u{85}'
                            | '\u{a0}'
                            | '\u{2007}'
                            | '\u{2028}'
                            | '\u{2029}'
                            | '\u{202f}'
                    ))
        })
}

/// Returns `true` if `grapheme` is blank for trailing right-side-bearing calculation.
fn is_blank(grapheme: &str) -> bool {
    is_hanging_space(grapheme) || is_unshaped(grapheme)
}

/// Cached pre-segmented, bidi-analyzed, and shaped text representation for a layout pass.
#[derive(Debug)]
struct CompositeText {
    text: String,
    /// Byte offset of each grapheme cluster, followed by `text.len()`.
    starts: Vec<usize>,
    /// Shaped horizontal advance of each grapheme cluster.
    advances: Vec<f32>,
    /// Magnitude of negative right side bearing for the glyph ending each grapheme (0.0 if none).
    bearings: Vec<f32>,
    /// `(grapheme_index, bearing)` for word-final graphemes followed by blank in a separate run.
    /// Sorted by `grapheme_index`.
    space_bearings: Vec<(usize, f32)>,
    /// Shaped paragraphs/runs in logical text order.
    paragraphs: Vec<ShapedParagraph>,
    /// UAX #14 line-break-before flags for each grapheme plus text end.
    break_before: Vec<bool>,
    /// UAX #9 embedding level per grapheme; empty when the entire text is level 0.
    levels: Vec<u8>,
    /// Base paragraph direction from the first strong character outside isolates.
    base_rtl: bool,
}

impl CompositeText {
    fn grapheme_count(&self) -> usize {
        self.starts.len() - 1
    }

    fn grapheme(&self, index: usize) -> &str {
        &self.text[self.starts[index]..self.starts[index + 1]]
    }

    /// Returns `true` if grapheme `g` ends a word/chunk (followed by blank, break opportunity, or end).
    fn ends_chunk(&self, g: usize) -> bool {
        g + 1 >= self.grapheme_count() || self.break_before[g + 1] || is_blank(self.grapheme(g + 1))
    }

    /// Returns the trailing negative right side bearing when a line's last word ends at `g`.
    fn end_bearing(&self, g: usize) -> f32 {
        let spaced = g + 1 < self.grapheme_count() && is_blank(self.grapheme(g + 1));
        self.space_bearings
            .binary_search_by_key(&g, |entry| entry.0)
            .ok()
            .filter(|_| spaced)
            .map_or(self.bearings[g], |at| self.space_bearings[at].1)
    }

    /// Returns `true` if the word starting at `from` (with initial pen `x`) overflows `width`,
    /// stopping early as soon as cumulative advances alone exceed `width`.
    fn first_word_overflows(&self, from: usize, x: f32, width: f32) -> bool {
        let mut pen = x;
        let mut end = from;
        loop {
            #[cfg(test)]
            tests::FIRST_WORD_SCANNED.with(|c| c.set(c.get() + 1));
            pen += self.advances[end];
            if pen > width {
                return true;
            }
            if self.ends_chunk(end) {
                break;
            }
            end += 1;
        }
        let count = self.grapheme_count();
        let rest_is_space = end + 1 < count
            && (end + 1..count).all(|g| {
                let grapheme = self.grapheme(g);
                is_blank(grapheme) && grapheme != LINE_SEPARATOR
            });
        let bearing = if rest_is_space {
            0.0
        } else {
            self.end_bearing(end)
        };
        pen + bearing > width
    }

    /// Returns the shaped paragraph containing grapheme `index`, if shaped by a font.
    fn paragraph_of(&self, index: usize) -> Option<&ShapedParagraph> {
        let at = self.paragraphs.partition_point(|p| p.end <= index);
        self.paragraphs.get(at).filter(|p| p.first <= index)
    }
}

/// Lazily built [`CompositeText`] cache; excluded from `TextLayout` equality comparisons.
#[derive(Debug, Clone, Default)]
struct CompositeCache(Option<Arc<CompositeText>>);

impl PartialEq for CompositeCache {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// Line wrapping policy when text exceeds the configured wrap width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WrapMode {
    /// Never wrap lines regardless of wrap width.
    NoWrap,
    /// Wrap only at UAX #14 word boundaries; words wider than the line overflow.
    #[default]
    WordWrap,
    /// Wrap at any grapheme boundary without regard to word boundaries.
    WrapAnywhere,
    /// Wrap at word boundaries, falling back to grapheme boundaries if a word cannot fit on a line.
    WrapAtWordBoundaryOrAnywhere,
}

/// Public compatibility type alias for [`TextLayout`].
pub type QTextLayout = TextLayout;

/// Multi-line text layout engine.
#[derive(Debug, Clone, PartialEq)]
pub struct TextLayout {
    /// Plain text to lay out.
    text: String,
    /// Base font.
    font: Font,
    /// IME composition pre-edit grapheme position.
    preedit_pos: usize,
    /// IME composition pre-edit text spliced at `preedit_pos`.
    preedit_text: String,
    /// Format overrides for foreground color / styling.
    formats: Vec<FormatRange>,
    /// Optional line wrapping width constraint.
    wrap_width: Option<f32>,
    /// Wrapping policy.
    wrap_mode: WrapMode,
    /// Horizontal paragraph alignment.
    alignment: Alignment,
    /// Distance between tab stops in pixels (non-positive or non-finite defaults to 80.0).
    tab_stop_distance: f32,
    /// Laid-out lines.
    lines: Vec<TextLine>,
    /// Top-left origin position.
    position: PointF,
    /// Next grapheme index for incremental `create_line()` calls.
    layout_cursor: usize,
    /// Cached composite text for the current layout pass.
    composite: CompositeCache,
}

impl TextLayout {
    /// Creates a new text layout with the given text and font.
    pub fn new(text: impl Into<String>, font: Font) -> Self {
        Self {
            text: text.into(),
            font,
            preedit_pos: 0,
            preedit_text: String::new(),
            formats: Vec::new(),
            wrap_width: None,
            wrap_mode: WrapMode::default(),
            alignment: Alignment::LEFT,
            tab_stop_distance: DEFAULT_TAB_STOP_DISTANCE,
            lines: Vec::new(),
            position: PointF::new(0.0, 0.0),
            layout_cursor: 0,
            composite: CompositeCache::default(),
        }
    }

    /// Returns the text currently being laid out.
    #[inline]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Sets the text and resets the layout.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.clear_layout();
    }

    /// Returns the base font.
    #[inline]
    pub fn font(&self) -> &Font {
        &self.font
    }

    /// Sets the base font and resets the layout.
    pub fn set_font(&mut self, font: Font) {
        self.font = font;
        self.clear_layout();
    }

    /// Returns the IME pre-edit composition text.
    #[inline]
    pub fn preedit_area_text(&self) -> &str {
        &self.preedit_text
    }

    /// Returns the IME pre-edit grapheme position.
    #[inline]
    pub fn preedit_area_position(&self) -> usize {
        self.preedit_pos
    }

    /// Sets IME pre-edit composition text at the given grapheme index and resets the layout.
    pub fn set_preedit_area(&mut self, position: usize, text: impl Into<String>) {
        self.preedit_pos = position;
        self.preedit_text = text.into();
        self.clear_layout();
    }

    /// Sets format overrides (e.g. syntax highlighting or links).
    pub fn set_formats(&mut self, formats: Vec<FormatRange>) {
        self.formats = formats;
    }

    /// Returns the active format overrides.
    #[inline]
    pub fn formats(&self) -> &[FormatRange] {
        &self.formats
    }

    /// Clears all format overrides.
    pub fn clear_formats(&mut self) {
        self.formats.clear();
    }

    /// Sets the line wrap width constraint and resets the layout.
    pub fn set_wrap_width(&mut self, width: Option<f32>) {
        self.wrap_width = width;
        self.clear_layout();
    }

    /// Returns the wrap mode.
    #[inline]
    pub fn wrap_mode(&self) -> WrapMode {
        self.wrap_mode
    }

    /// Sets the wrap mode (defaults to `WrapMode::WordWrap`) and resets the layout.
    pub fn set_wrap_mode(&mut self, mode: WrapMode) {
        self.wrap_mode = mode;
        self.clear_layout();
    }

    /// Returns the tab stop distance in pixels.
    #[inline]
    pub fn tab_stop_distance(&self) -> f32 {
        self.tab_stop_distance
    }

    /// Sets the tab stop distance in pixels (non-positive or non-finite values default to 80.0)
    /// and resets the layout.
    pub fn set_tab_stop_distance(&mut self, distance: f32) {
        self.tab_stop_distance = distance;
        self.clear_layout();
    }

    /// Sets horizontal paragraph alignment.
    pub fn set_alignment(&mut self, alignment: Alignment) {
        self.alignment = alignment;
    }

    /// Returns the top-left origin position.
    #[inline]
    pub fn position(&self) -> PointF {
        self.position
    }

    /// Sets the top-left origin position.
    #[inline]
    pub fn set_position(&mut self, pos: PointF) {
        self.position = pos;
    }

    /// Clears existing laid-out lines and cached composite state.
    pub fn clear_layout(&mut self) {
        self.lines.clear();
        self.layout_cursor = 0;
        self.composite = CompositeCache::default();
    }

    /// Begins an incremental line-by-line layout pass.
    pub fn begin_layout(&mut self) {
        self.clear_layout();
    }

    /// Produces the next [`TextLine`] from the layout, wrapping according to `wrap_mode`.
    pub fn create_line(&mut self) -> Option<TextLine> {
        let composite = self.composite();
        let total_graphemes = composite.grapheme_count();

        let ends_with_break =
            total_graphemes > 0 && composite.grapheme(total_graphemes - 1) == LINE_SEPARATOR;
        if self.layout_cursor > total_graphemes
            || (self.layout_cursor == total_graphemes && total_graphemes > 0 && !ends_with_break)
        {
            return None;
        }

        if self.layout_cursor == total_graphemes {
            return Some(self.create_empty_line(&composite, total_graphemes));
        }

        let metrics = FontMetrics::from_font(&self.font);
        let line_height = FontMetrics::line_height(&self.font);
        let pitch = FontMetrics::line_pitch(&self.font);
        let wraps = self.wrap_mode != WrapMode::NoWrap;
        let max_width = if wraps {
            self.wrap_width.unwrap_or(f32::MAX)
        } else {
            f32::MAX
        };
        let right_limit = if wraps {
            self.position.x + self.wrap_width.unwrap_or(f32::INFINITY)
        } else {
            f32::INFINITY
        };
        let breaks_at_words = matches!(
            self.wrap_mode,
            WrapMode::WordWrap | WrapMode::WrapAtWordBoundaryOrAnywhere
        );
        let breaks_anywhere = matches!(
            self.wrap_mode,
            WrapMode::WrapAnywhere | WrapMode::WrapAtWordBoundaryOrAnywhere
        );

        let line_start_grapheme = self.layout_cursor;
        let mut curr_grapheme = line_start_grapheme;
        let mut curr_x = 0.0f32;
        let mut advances = vec![0.0f32];
        let mut last_break_grapheme = None;
        let mut last_break_advances_len = 0;
        let mut solid = 0;
        let mut last_break_solid = 0;
        let mut closed = false;
        let mut wrapped = false;
        let mut has_word = false;
        let mut ended_by_separator = false;
        let mut first_word_relaid: Option<bool> = None;

        let byte_start = composite.starts[line_start_grapheme];
        let mut line_bytes = 0;

        while curr_grapheme < total_graphemes {
            let g = composite.grapheme(curr_grapheme);
            if closed {
                wrapped = true;
                break;
            }
            if g == LINE_SEPARATOR {
                ended_by_separator = true;
                curr_grapheme += 1;
                line_bytes += g.len();
                break;
            }

            let is_tab = g == "\t";
            let g_width = if is_tab {
                tab_width(curr_x, self.tab_stop_distance)
            } else {
                composite.advances[curr_grapheme]
            };
            let is_space = is_hanging_space(g) || g == PARAGRAPH_SEPARATOR;

            let tests_bearing = !is_space
                && match self.wrap_mode {
                    WrapMode::WrapAnywhere => true,
                    WrapMode::WrapAtWordBoundaryOrAnywhere if last_break_grapheme.is_none() => {
                        *first_word_relaid.get_or_insert_with(|| {
                            composite.first_word_overflows(curr_grapheme, curr_x, max_width)
                        })
                    }
                    _ => composite.ends_chunk(curr_grapheme),
                };
            let bearing = if tests_bearing {
                composite.bearings[curr_grapheme]
            } else {
                0.0
            };

            if is_tab && has_word && curr_x > max_width {
                match last_break_grapheme {
                    Some(break_pos) if breaks_at_words && break_pos > line_start_grapheme => {
                        wrapped = true;
                        curr_grapheme = break_pos;
                        advances.truncate(last_break_advances_len);
                        solid = last_break_solid;
                        line_bytes = composite.starts[curr_grapheme] - byte_start;
                    }
                    _ => wrapped = true,
                }
                break;
            }

            if !is_space
                && curr_grapheme > line_start_grapheme
                && (has_word || curr_x > max_width)
                && curr_x + g_width + bearing > max_width
            {
                match last_break_grapheme {
                    Some(break_pos) if breaks_at_words && break_pos > line_start_grapheme => {
                        wrapped = true;
                        curr_grapheme = break_pos;
                        advances.truncate(last_break_advances_len);
                        solid = last_break_solid;
                        line_bytes = composite.starts[curr_grapheme] - byte_start;
                        break;
                    }
                    _ if breaks_anywhere || !has_word => {
                        wrapped = true;
                        break;
                    }
                    _ => {}
                }
            }

            curr_x += g_width;
            advances.push(curr_x);
            line_bytes += g.len();
            has_word |= !is_space || is_tab;

            if is_tab {
                if curr_x <= max_width || curr_grapheme == line_start_grapheme {
                    solid = advances.len() - 1;
                } else {
                    solid = solid.max(advances.len() - 2);
                    closed = true;
                }
            } else if !is_space {
                solid = advances.len() - 1;
            }

            if breaks_at_words && has_word && composite.break_before[curr_grapheme + 1] {
                last_break_grapheme = Some(curr_grapheme + 1);
                last_break_advances_len = advances.len();
                last_break_solid = solid;
            }

            curr_grapheme += 1;
        }

        let text_len = curr_grapheme - line_start_grapheme;
        let content_len = text_len - usize::from(ended_by_separator);
        let mut natural_len = content_len;
        if ended_by_separator || wrapped || (has_word && curr_x > max_width) {
            natural_len = natural_len.min(solid);
        }
        let advance_w = advances[natural_len.min(advances.len() - 1)];

        let line_end = line_start_grapheme + content_len;
        let ends_in_blank =
            line_end > line_start_grapheme && is_blank(composite.grapheme(line_end - 1));
        let at_text_end = curr_grapheme >= total_graphemes && !ended_by_separator;
        let trailing_bearing = if at_text_end && ends_in_blank {
            0.0
        } else {
            (line_start_grapheme..line_end)
                .rev()
                .find(|&g| !is_blank(composite.grapheme(g)))
                .map_or(0.0, |g| {
                    if g + 1 < line_end {
                        composite.end_bearing(g)
                    } else {
                        composite.bearings[g]
                    }
                })
        };
        let natural_w = advance_w + trailing_bearing;
        let line_idx = self.lines.len();
        let y_pos = self.position.y + (line_idx as f32) * pitch;
        let x_pos = self.aligned_x(advance_w, composite.base_rtl);

        self.layout_cursor = curr_grapheme;

        Some(TextLine {
            index: line_idx,
            text_start: line_start_grapheme,
            text_length: text_len,
            byte_start,
            byte_length: line_bytes,
            position: PointF::new(x_pos, y_pos),
            width: self.wrap_width.unwrap_or(natural_w),
            height: line_height,
            pitch,
            ascent: metrics.ascent,
            descent: metrics.descent,
            leading: FontMetrics::layout_leading(&self.font),
            natural_width: natural_w,
            advance_width: advance_w,
            right_limit,
            runs: crate::text::line::visual_runs(
                composite
                    .levels
                    .get(line_start_grapheme..curr_grapheme)
                    .unwrap_or(&[]),
                &advances,
            ),
            base_rtl: composite.base_rtl,
            is_last: curr_grapheme >= total_graphemes && !ends_with_break,
            grapheme_x_advances: advances,
        })
    }

    /// Creates the trailing empty line for empty text or a text ending with U+2028.
    fn create_empty_line(&mut self, composite: &CompositeText, total_graphemes: usize) -> TextLine {
        self.layout_cursor = total_graphemes + 1;
        let metrics = FontMetrics::from_font(&self.font);
        let line_height = FontMetrics::line_height(&self.font);
        let pitch = FontMetrics::line_pitch(&self.font);
        let line_idx = self.lines.len();
        let x_pos = if self.alignment.contains(Alignment::RIGHT) {
            self.position.x + self.wrap_width.unwrap_or(0.0)
        } else if self.alignment.contains(Alignment::H_CENTER) {
            self.position.x + self.wrap_width.unwrap_or(0.0) * 0.5
        } else {
            self.position.x
        };
        TextLine {
            index: line_idx,
            text_start: total_graphemes,
            text_length: 0,
            byte_start: composite.text.len(),
            byte_length: 0,
            position: PointF::new(x_pos, self.position.y + line_idx as f32 * pitch),
            width: self.wrap_width.unwrap_or(0.0),
            height: line_height,
            pitch,
            ascent: metrics.ascent,
            descent: metrics.descent,
            leading: FontMetrics::layout_leading(&self.font),
            natural_width: 0.0,
            advance_width: 0.0,
            right_limit: self.position.x + self.wrap_width.unwrap_or(f32::INFINITY),
            runs: Vec::new(),
            base_rtl: composite.base_rtl,
            is_last: true,
            grapheme_x_advances: vec![0.0],
        }
    }

    /// Computes the horizontal origin of a line from its advance width and base direction.
    fn aligned_x(&self, advance_w: f32, base_rtl: bool) -> f32 {
        let align_right = self.alignment.contains(Alignment::RIGHT)
            || (self.alignment.contains(Alignment::JUSTIFY) && base_rtl);
        if align_right {
            let avail = self.wrap_width.unwrap_or(advance_w);
            self.position.x + (avail - advance_w).max(0.0)
        } else if self.alignment.contains(Alignment::H_CENTER) {
            let avail = self.wrap_width.unwrap_or(advance_w);
            self.position.x + (avail - advance_w).max(0.0) * 0.5
        } else {
            self.position.x
        }
    }

    /// Finishes layout and stores all created lines.
    pub fn end_layout(&mut self) {
        while let Some(line) = self.create_line() {
            self.lines.push(line);
        }
    }

    /// Performs a complete layout pass (`begin_layout` followed by `end_layout`).
    pub fn do_layout(&mut self) {
        self.begin_layout();
        self.end_layout();
    }

    /// Returns the number of laid-out lines.
    #[inline]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Returns a reference to the line at `idx`, if present.
    #[inline]
    pub fn line_at(&self, idx: usize) -> Option<&TextLine> {
        self.lines.get(idx)
    }

    /// Returns a mutable reference to the line at `idx`, if present.
    #[inline]
    pub fn line_at_mut(&mut self, idx: usize) -> Option<&mut TextLine> {
        self.lines.get_mut(idx)
    }

    /// Finds the line owning global grapheme position `pos` (`[start, start + length)`),
    /// falling back to the last line for the end of text or past-the-end positions.
    pub fn line_for_text_position(&self, pos: usize) -> Option<&TextLine> {
        self.lines
            .iter()
            .find(|line| pos >= line.text_start && pos < line.text_start + line.text_length)
            .or_else(|| self.lines.last())
    }

    /// Returns the bounding rectangle covering all laid-out lines.
    pub fn bounding_rect(&self) -> RectF {
        if self.lines.is_empty() {
            return RectF::new(self.position.x, self.position.y, 0.0, 0.0);
        }

        let max_w = self
            .lines
            .iter()
            .map(|l| l.natural_width)
            .fold(0.0f32, f32::max);
        let total_h = crate::text::line::stacked_height(&self.lines);

        RectF::new(self.position.x, self.position.y, max_w, total_h)
    }

    /// Draws the laid-out text to `painter` using black as the default foreground color.
    pub fn draw(&self, painter: &mut Painter, pos: PointF, selections: &[FormatRange]) {
        self.draw_with_color(painter, pos, selections, Color::BLACK);
    }

    /// Draws the laid-out text to `painter` using `default_color` where no format sets a foreground.
    pub fn draw_with_color(
        &self,
        painter: &mut Painter,
        pos: PointF,
        selections: &[FormatRange],
        default_color: Color,
    ) {
        let Some(composite) = self.composite.0.as_deref() else {
            return;
        };

        for line in &self.lines {
            let line_y = pos.y + line.position.y + line.ascent;
            let line_start = line.text_start;
            let line_end = line_start + line.text_length;

            for sel in selections {
                let sel_end = sel.start + sel.length;
                let overlap_start = sel.start.max(line_start).min(line_end);
                let overlap_end = sel_end.max(line_start).min(line_end);

                if overlap_start < overlap_end {
                    let bg_color = sel
                        .format
                        .background
                        .unwrap_or(Color::from_rgba8(0, 120, 215, 80));
                    for (x, width) in line.selection_spans(overlap_start, overlap_end) {
                        let sel_rect =
                            RectF::new(pos.x + x, pos.y + line.position.y, width, line.height);
                        painter.fill_rect(sel_rect, bg_color);
                    }
                }
            }

            let line_end = line_end.min(composite.grapheme_count());
            let mut g_idx = line_start;
            while g_idx < line_end {
                match composite.paragraph_of(g_idx) {
                    Some(paragraph) => {
                        let span_end = line_end.min(paragraph.end);
                        let span = g_idx..span_end;
                        if span.clone().any(|g| composite.grapheme(g) == "\t") {
                            self.draw_span_around_tabs(
                                painter,
                                pos,
                                line,
                                line_y,
                                composite,
                                paragraph,
                                span,
                                default_color,
                            );
                        } else {
                            self.draw_shaped_span(
                                painter,
                                pos,
                                line,
                                line_y,
                                composite,
                                paragraph,
                                span,
                                default_color,
                            );
                        }
                        g_idx = span_end;
                    }
                    None => {
                        let g_str = composite.grapheme(g_idx);
                        if !is_unshaped(g_str) && g_str != "\t" {
                            let g_x = pos.x
                                + line
                                    .cursor_to_x(g_idx, Edge::Leading)
                                    .min(line.cursor_to_x(g_idx, Edge::Trailing));
                            painter.draw_text_colored(
                                PointF::new(g_x, line_y),
                                g_str,
                                &self.font,
                                self.foreground_at(g_idx, default_color),
                            );
                        }
                        g_idx += 1;
                    }
                }
            }
        }
    }

    /// Returns the effective foreground color at grapheme `g_idx`.
    fn foreground_at(&self, g_idx: usize, default_color: Color) -> Color {
        let mut color = default_color;
        for fmt in &self.formats {
            if g_idx >= fmt.start
                && g_idx < fmt.start + fmt.length
                && let Some(fg) = fmt.format.foreground
            {
                color = fg;
            }
        }
        color
    }

    /// Draws a tab-free shaped span positioned at its visual bidi run's left edge.
    #[allow(clippy::too_many_arguments)]
    fn draw_shaped_span(
        &self,
        painter: &mut Painter,
        pos: PointF,
        line: &TextLine,
        line_y: f32,
        composite: &CompositeText,
        paragraph: &ShapedParagraph,
        span: std::ops::Range<usize>,
        default_color: Color,
    ) {
        let run_left = line
            .run_left_of(span.start - line.text_start)
            .map_or(0.0, |v| v.left);
        let origin = PointF::new(pos.x + line.position.x + run_left, line_y);
        for (color, glyphs) in self.span_runs(composite, paragraph, span, default_color) {
            painter.draw_glyph_run_colored(origin, &glyphs, &paragraph.engines, &self.font, color);
        }
    }

    /// Splits a span containing tabs into tab-free sub-spans, positioning each at its line X.
    #[allow(clippy::too_many_arguments)]
    fn draw_span_around_tabs(
        &self,
        painter: &mut Painter,
        pos: PointF,
        line: &TextLine,
        line_y: f32,
        composite: &CompositeText,
        paragraph: &ShapedParagraph,
        span: std::ops::Range<usize>,
        default_color: Color,
    ) {
        let mut start = span.start;
        while start < span.end {
            if composite.grapheme(start) == "\t" {
                start += 1;
                continue;
            }
            let mut end = start;
            while end < span.end && composite.grapheme(end) != "\t" {
                end += 1;
            }
            let left = (start..end)
                .flat_map(|g| {
                    [
                        line.cursor_to_x(g, Edge::Leading),
                        line.cursor_to_x(g, Edge::Trailing),
                    ]
                })
                .fold(f32::INFINITY, f32::min);
            let origin = PointF::new(pos.x + left, line_y);
            for (color, glyphs) in self.span_runs(composite, paragraph, start..end, default_color) {
                painter.draw_glyph_run_colored(
                    origin,
                    &glyphs,
                    &paragraph.engines,
                    &self.font,
                    color,
                );
            }
            start = end;
        }
    }

    /// Collects shaped glyphs for `span` grouped into contiguous runs by foreground color.
    ///
    /// Each glyph is shifted relative to the span's origin (`paragraph.pen` for LTR, or the
    /// leftmost glyph in `span` for RTL). A glyph's color is determined by the grapheme owning
    /// its `cluster`.
    fn span_runs(
        &self,
        composite: &CompositeText,
        paragraph: &ShapedParagraph,
        span: std::ops::Range<usize>,
        default_color: Color,
    ) -> Vec<(Color, Vec<PositionedGlyph>)> {
        let byte_lo = composite.starts[span.start] - paragraph.base;
        let byte_hi = composite.starts[span.end] - paragraph.base;
        let glyphs = paragraph.glyphs_in(byte_lo, byte_hi);
        if glyphs.is_empty() {
            return Vec::new();
        }
        let origin_x = if paragraph.logical_order {
            paragraph.pen[span.start - paragraph.first]
        } else {
            glyphs.iter().map(|g| g.x).fold(f32::INFINITY, f32::min)
        };

        let color_of = |glyph: &PositionedGlyph| {
            let g_idx = composite.starts[..composite.grapheme_count()]
                .partition_point(|&s| s <= paragraph.base + glyph.cluster)
                .saturating_sub(1);
            self.foreground_at(g_idx, default_color)
        };

        let mut runs: Vec<(Color, Vec<PositionedGlyph>)> = Vec::new();
        for glyph in glyphs {
            let color = color_of(glyph);
            if runs.last().is_none_or(|(run_color, _)| *run_color != color) {
                runs.push((color, Vec::new()));
            }
            if let Some((_, run)) = runs.last_mut() {
                run.push(PositionedGlyph {
                    x: glyph.x - origin_x,
                    ..*glyph
                });
            }
        }
        runs
    }

    /// Draws a text cursor at grapheme position `cursor_pos`.
    pub fn draw_cursor(
        &self,
        painter: &mut Painter,
        pos: PointF,
        cursor_pos: usize,
        cursor_width: f32,
    ) {
        if let Some(line) = self.line_for_text_position(cursor_pos) {
            let cursor_x = pos.x + line.cursor_to_x(cursor_pos, Edge::Leading);
            let cursor_y = pos.y + line.position.y;
            let cursor_rect = RectF::new(cursor_x, cursor_y, cursor_width.max(1.0), line.height);
            painter.fill_rect(cursor_rect, Color::BLACK);
        }
    }

    /// Returns the cached [`CompositeText`], building and caching it on first access.
    fn composite(&mut self) -> Arc<CompositeText> {
        if let Some(cached) = &self.composite.0 {
            return Arc::clone(cached);
        }
        let text = self.composite_text();
        let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(i, _)| i).collect();
        starts.push(text.len());
        let base_rtl = bidi::is_rtl(&text);
        let (advances, bearings, paragraphs, levels) =
            self.shape_paragraphs(&text, &starts, base_rtl);
        let space_bearings = self.boundary_bearings(&text, &starts, &paragraphs);
        let break_before = crate::text::line_break::break_before(&text, &starts);
        let built = Arc::new(CompositeText {
            text,
            starts,
            advances,
            bearings,
            space_bearings,
            paragraphs,
            break_before,
            levels,
            base_rtl,
        });
        self.composite.0 = Some(Arc::clone(&built));
        built
    }

    /// Splits `text` at unshaped breaks, computes UAX #9 embedding levels, and shapes each
    /// directional run once.
    fn shape_paragraphs(
        &self,
        text: &str,
        starts: &[usize],
        base_rtl: bool,
    ) -> (Vec<f32>, Vec<f32>, Vec<ShapedParagraph>, Vec<u8>) {
        let count = starts.len() - 1;
        let mut advances = vec![0.0f32; count];
        let mut bearings = vec![0.0f32; count];
        let mut paragraphs = Vec::new();
        let mut levels: Vec<u8> = Vec::new();
        let mut first = 0;

        while first < count {
            let mut end = first;
            while end < count && !is_unshaped(&text[starts[end]..starts[end + 1]]) {
                end += 1;
            }
            if end > first {
                let base = starts[first];
                let local: Vec<usize> = starts[first..=end].iter().map(|s| s - base).collect();
                let paragraph_levels =
                    bidi::grapheme_levels(&text[base..starts[end]], &local, base_rtl);
                if paragraph_levels.is_empty() {
                    self.shape_run(
                        text,
                        starts,
                        first..end,
                        None,
                        &mut advances,
                        &mut bearings,
                        &mut paragraphs,
                    );
                } else {
                    if levels.is_empty() {
                        levels = vec![0; count];
                    }
                    levels[first..end].copy_from_slice(&paragraph_levels);
                    for run in bidi::level_runs(&paragraph_levels) {
                        self.shape_run(
                            text,
                            starts,
                            first + run.start..first + run.end,
                            Some(run.is_rtl()),
                            &mut advances,
                            &mut bearings,
                            &mut paragraphs,
                        );
                    }
                }
            }
            first = end + 1;
        }

        if base_rtl && !levels.is_empty() {
            for (index, level) in levels.iter_mut().enumerate() {
                if is_unshaped(&text[starts[index]..starts[index + 1]]) {
                    *level = 1;
                }
            }
        }
        (advances, bearings, paragraphs, levels)
    }

    /// Shapes a single directional run `range` and records its advances, bearings, and glyphs.
    #[allow(clippy::too_many_arguments)]
    fn shape_run(
        &self,
        text: &str,
        starts: &[usize],
        range: std::ops::Range<usize>,
        right_to_left: Option<bool>,
        advances: &mut [f32],
        bearings: &mut [f32],
        paragraphs: &mut Vec<ShapedParagraph>,
    ) {
        let (first, end) = (range.start, range.end);
        let base = starts[first];
        let local: Vec<usize> = starts[first..=end].iter().map(|s| s - base).collect();
        let run_text = &text[base..starts[end]];
        match FontMetrics::shape_paragraph_directed(run_text, &self.font, right_to_left) {
            Some((engines, layout)) => {
                let shaped = layout.grapheme_advances(&local);
                advances[first..end].copy_from_slice(&shaped);
                self.run_bearings(&local, &engines, &layout, &mut bearings[first..end]);
                let mut pen = Vec::with_capacity(shaped.len() + 1);
                let mut x = 0.0f32;
                pen.push(x);
                for advance in &shaped {
                    x += advance;
                    pen.push(x);
                }
                let logical_order = layout
                    .glyphs
                    .windows(2)
                    .all(|w| w[0].cluster <= w[1].cluster);
                paragraphs.push(ShapedParagraph {
                    first,
                    end,
                    base,
                    engines,
                    layout,
                    pen,
                    logical_order,
                });
            }
            None => {
                let heuristic = FontMetrics::from_font(&self.font)
                    .heuristic_grapheme_advances(run_text, &local, &self.font);
                advances[first..end].copy_from_slice(&heuristic);
            }
        }
    }

    /// Maps each grapheme in `local` to the index of the first glyph in its cluster.
    fn glyph_of_graphemes(local: &[usize], layout: &GlyphLayout) -> Vec<Option<usize>> {
        let count = local.len() - 1;
        let mut first_glyph: Vec<Option<usize>> = vec![None; count];
        for (index, glyph) in layout.glyphs.iter().enumerate() {
            let grapheme = local[..count]
                .partition_point(|&start| start <= glyph.cluster)
                .saturating_sub(1);
            first_glyph[grapheme].get_or_insert(index);
        }
        let mut glyph_of_cluster = None;
        for slot in &mut first_glyph {
            glyph_of_cluster = slot.or(glyph_of_cluster);
            *slot = glyph_of_cluster;
        }
        first_glyph
    }

    /// Returns the magnitude of any negative right side bearing for `glyph`, or `0.0`.
    fn glyph_bearing(&self, engines: &[FontEngine], glyph: &PositionedGlyph) -> f32 {
        engines
            .get(usize::from(glyph.font_index))
            .and_then(|engine| {
                engine
                    .face
                    .right_side_bearing(glyph.glyph_id, self.font.size)
            })
            .map_or(0.0, |rb| (-rb).max(0.0))
    }

    /// Populates `out` with the negative right side bearing magnitude for each grapheme's glyph.
    fn run_bearings(
        &self,
        local: &[usize],
        engines: &[FontEngine],
        layout: &GlyphLayout,
        out: &mut [f32],
    ) {
        for (slot, index) in out.iter_mut().zip(Self::glyph_of_graphemes(local, layout)) {
            *slot = index.map_or(0.0, |index| {
                self.glyph_bearing(engines, &layout.glyphs[index])
            });
        }
    }

    /// Computes bearings at run boundaries where a non-blank word-final grapheme is followed by
    /// blank whitespace starting an adjacent shaped run.
    fn boundary_bearings(
        &self,
        text: &str,
        starts: &[usize],
        paragraphs: &[ShapedParagraph],
    ) -> Vec<(usize, f32)> {
        let blank = |g: usize| is_blank(&text[starts[g]..starts[g + 1]]);
        let mut out = Vec::new();
        for pair in paragraphs.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            if before.end != after.first || before.end == before.first {
                continue;
            }
            let last = before.end - 1;
            if blank(last) || !blank(after.first) {
                continue;
            }
            let local: Vec<usize> = starts[before.first..=before.end]
                .iter()
                .map(|s| s - before.base)
                .collect();
            let index = Self::glyph_of_graphemes(&local, &before.layout)[last - before.first];
            let bearing = index
                .and_then(|index| after.layout.glyphs.get(index))
                .filter(|glyph| glyph.glyph_id != 0)
                .map_or(0.0, |glyph| self.glyph_bearing(&after.engines, glyph));
            out.push((last, bearing));
        }
        out
    }

    /// Splices IME pre-edit text into `self.text` at `self.preedit_pos`.
    fn composite_text(&self) -> String {
        #[cfg(test)]
        tests::COMPOSITE_BUILDS.with(|c| c.set(c.get() + 1));
        if self.preedit_text.is_empty() {
            return self.text.clone();
        }
        let pos = TextPosition::from_grapheme(&self.text, self.preedit_pos);
        let byte_split = pos.byte.0.min(self.text.len());
        format!(
            "{}{}{}",
            &self.text[..byte_split],
            self.preedit_text,
            &self.text[byte_split..]
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::line::CursorPosition;
    use std::cell::Cell;

    thread_local! {
        /// Number of `composite_text` calls on this thread.
        pub(super) static COMPOSITE_BUILDS: Cell<usize> = const { Cell::new(0) };
        /// Number of graphemes inspected by `first_word_overflows` on this thread.
        pub(super) static FIRST_WORD_SCANNED: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn do_layout_builds_the_composite_text_once() {
        let mut layout = TextLayout::new(
            "one\u{2028}two\u{2028}three\u{2028}four\u{2028}five",
            Font::new("Segoe UI", 12.0),
        );
        layout.set_preedit_area(3, "ime");
        COMPOSITE_BUILDS.with(|c| c.set(0));
        layout.do_layout();
        assert_eq!(layout.line_count(), 5);
        assert_eq!(
            COMPOSITE_BUILDS.with(Cell::get),
            1,
            "one composite per layout, not per line"
        );
    }

    #[test]
    fn cached_composite_text_follows_text_and_preedit_changes() {
        let mut layout = TextLayout::new("ab\u{2028}cd", Font::new("Segoe UI", 12.0));
        layout.do_layout();
        assert_eq!(layout.line_count(), 2);
        layout.set_text("ab\u{2028}cd\u{2028}ef");
        layout.do_layout();
        assert_eq!(layout.line_count(), 3);
        layout.set_preedit_area(2, "X\u{2028}Y");
        layout.do_layout();
        assert_eq!(layout.line_count(), 4);
        assert_eq!(
            layout.line_at(1).map(|l| l.text_length),
            Some(2),
            "second line is \"Y\u{2028}\""
        );
    }

    #[test]
    fn trailing_line_separator_adds_an_empty_last_line() {
        let mut layout = TextLayout::new("ab\u{2028}", Font::new("Segoe UI", 12.0));
        layout.do_layout();
        assert_eq!(layout.line_count(), 2);
        let last = layout.line_at(1).unwrap();
        assert_eq!((last.text_start(), last.text_length()), (3, 0));
        assert!(last.y() > layout.line_at(0).unwrap().y());
        assert_eq!(
            layout.line_for_text_position(3).map(|l| l.line_number()),
            Some(1)
        );
    }

    #[test]
    fn line_for_text_position_end_is_exclusive_except_on_the_last_line() {
        let mut layout = TextLayout::new("ab\u{2028}cd", Font::new("Segoe UI", 12.0));
        layout.do_layout();
        assert_eq!(layout.line_count(), 2);
        let line_of = |p| layout.line_for_text_position(p).map(|l| l.line_number());
        assert_eq!(line_of(0), Some(0));
        assert_eq!(line_of(2), Some(0));
        assert_eq!(line_of(3), Some(1), "boundary belongs to the next line");
        assert_eq!(line_of(5), Some(1), "end of text belongs to the last line");
        assert_eq!(line_of(99), Some(1));
    }

    #[test]
    fn line_advances_follow_shaped_widths() {
        let font = Font::new("Segoe UI", 12.0);
        let metrics = FontMetrics::from_font(&font);
        let mut layout = TextLayout::new("Wi", font.clone());
        layout.do_layout();
        let line = layout.line_at(0).unwrap();
        let expected = metrics.horizontal_advance_exact("Wi", &font);
        assert!((line.natural_text_width() - expected).abs() < 1e-3);
    }

    /// Returns the embedded test font and a kerned letter pair (`"AV"`).
    fn kerned_pair() -> (Font, &'static str) {
        let font = oracle_font();
        let pair = "AV";
        let metrics = FontMetrics::from_font(&font);
        let whole = metrics.horizontal_advance_exact(pair, &font);
        let apart: f32 = pair
            .chars()
            .map(|c| metrics.horizontal_advance_exact(&c.to_string(), &font))
            .sum();
        assert!(
            (whole - apart).abs() > 0.25,
            "precondition: test font kerns {pair} ({whole} vs {apart})"
        );
        (font, pair)
    }

    #[test]
    fn grapheme_advances_are_shaped_not_summed_per_grapheme() {
        let (font, pair) = kerned_pair();
        let metrics = FontMetrics::from_font(&font);
        let advances = metrics.grapheme_advances(pair, &font);
        let whole = metrics.horizontal_advance_exact(pair, &font);
        assert_eq!(advances.len(), 2);
        assert!((advances.iter().sum::<f32>() - whole).abs() < 1e-3);
        let first_alone = metrics.horizontal_advance_exact(&pair[..1], &font);
        assert!(
            (advances[0] - first_alone).abs() > 0.25,
            "the kern lives on the first letter: {advances:?} vs alone {first_alone}"
        );
    }

    #[test]
    fn wrapping_measures_kerned_runs_as_shaped() {
        let (font, pair) = kerned_pair();
        let metrics = FontMetrics::from_font(&font);
        let text = pair.repeat(8);
        let advances = metrics.grapheme_advances(&text, &font);
        let shaped: f32 = advances[..8].iter().sum();
        let apart: f32 = text
            .chars()
            .take(8)
            .map(|c| metrics.horizontal_advance_exact(&c.to_string(), &font))
            .sum();
        assert!(
            apart > shaped + 0.5,
            "precondition: kerning narrows the run ({apart} vs {shaped})"
        );

        let mut layout = TextLayout::new(text.clone(), font);
        layout.set_wrap_mode(WrapMode::WrapAnywhere);
        layout.set_wrap_width(Some(shaped + 0.001));
        layout.do_layout();
        let first = layout.line_at(0).unwrap();
        assert_eq!(
            first.text_length(),
            8,
            "eight kerned graphemes fit; summing letters cuts earlier"
        );

        let mut next = 0;
        for i in 0..layout.line_count() {
            let line = layout.line_at(i).unwrap();
            assert_eq!(line.text_start(), next);
            assert_eq!(
                line.byte_length(),
                line.text_length(),
                "ASCII: one byte per grapheme"
            );
            next += line.text_length();
        }
        assert_eq!(next, text.len());
    }

    #[test]
    fn cursor_positions_follow_shaped_grapheme_boundaries() {
        let (font, pair) = kerned_pair();
        let metrics = FontMetrics::from_font(&font);
        let text = pair.repeat(3);
        let advances = metrics.grapheme_advances(&text, &font);
        let mut layout = TextLayout::new(text.clone(), font.clone());
        layout.do_layout();
        assert_eq!(layout.line_count(), 1);
        let line = layout.line_at(0).unwrap();

        let mut x = 0.0f32;
        for (i, advance) in advances.iter().enumerate() {
            assert!(
                (line.cursor_to_x(i, Edge::Leading) - x).abs() < 1e-3,
                "boundary {i}"
            );
            assert_eq!(
                line.x_to_cursor(x, CursorPosition::CursorBetweenCharacters),
                i,
                "boundary {i} maps back to its grapheme"
            );
            x += advance;
        }
        assert!((line.cursor_to_x(advances.len(), Edge::Leading) - x).abs() < 1e-3);
        let first_alone = metrics.horizontal_advance_exact(&pair[..1], &font);
        assert!((line.cursor_to_x(1, Edge::Leading) - first_alone).abs() > 0.25);
    }

    #[test]
    fn cursor_positions_of_a_combining_sequence_stay_on_grapheme_boundaries() {
        let text = "e\u{301}xy";
        let mut layout = TextLayout::new(text, Font::new("Segoe UI", 12.0));
        layout.do_layout();
        let line = layout.line_at(0).unwrap();
        assert_eq!(line.text_length(), 3);
        assert_eq!(line.byte_length(), text.len());
        let xs: Vec<f32> = (0..=3)
            .map(|i| line.cursor_to_x(i, Edge::Leading))
            .collect();
        assert_eq!(xs[0], 0.0);
        assert!(xs.windows(2).all(|w| w[1] > w[0]), "{xs:?}");
        assert!((xs[3] - line.natural_text_width()).abs() < 1e-3);
    }

    #[test]
    fn draw_cursor_places_caret_at_leading_edge() {
        use crate::paint::pixmap::Pixmap;
        let font = oracle_font();
        let mut layout = TextLayout::new("AV", font);
        layout.do_layout();
        let mut pm = Pixmap::new(64, 32).unwrap();
        {
            let mut painter = Painter::begin(&mut pm);
            layout.draw_cursor(&mut painter, PointF::new(4.0, 2.0), 1, 2.0);
        }
        assert!(pm.data().iter().any(|&b| b != 0));
    }

    fn glyph(cluster: usize, x: f32, advance: f32) -> PositionedGlyph {
        PositionedGlyph {
            glyph_id: 1,
            font_index: 0,
            x,
            y: 0.0,
            cluster,
            advance,
        }
    }

    fn synthetic(text: &str, glyphs: Vec<PositionedGlyph>) -> (TextLayout, CompositeText) {
        let layout = TextLayout::new(text, Font::new("Arial", 16.0));
        let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(i, _)| i).collect();
        starts.push(text.len());
        let width = glyphs.iter().map(|g| g.advance).sum();
        let glyph_layout = GlyphLayout { glyphs, width };
        let advances = glyph_layout.grapheme_advances(&starts);
        let mut pen = vec![0.0f32];
        for a in &advances {
            pen.push(pen.last().unwrap() + a);
        }
        let logical_order = glyph_layout
            .glyphs
            .windows(2)
            .all(|w| w[0].cluster <= w[1].cluster);
        let paragraph = ShapedParagraph {
            first: 0,
            end: advances.len(),
            base: 0,
            engines: Vec::new(),
            layout: glyph_layout,
            pen,
            logical_order,
        };
        let break_before = vec![false; starts.len()];
        let composite = CompositeText {
            text: text.to_owned(),
            starts,
            advances,
            bearings: Vec::new(),
            space_bearings: Vec::new(),
            paragraphs: vec![paragraph],
            break_before,
            levels: Vec::new(),
            base_rtl: false,
        };
        (layout, composite)
    }

    fn xs(run: &(Color, Vec<PositionedGlyph>)) -> Vec<f32> {
        run.1.iter().map(|g| g.x).collect()
    }

    fn red() -> Color {
        Color::from_rgba8(255, 0, 0, 255)
    }

    fn red_from(start: usize, length: usize) -> FormatRange {
        use crate::text::format::TextCharFormat;
        FormatRange::new(
            start,
            length,
            TextCharFormat::default().with_foreground(red()),
        )
    }

    #[test]
    fn a_ligature_is_drawn_as_one_glyph_at_its_first_grapheme() {
        let (layout, composite) = synthetic("ffi!", vec![glyph(0, 0.0, 9.0), glyph(3, 9.0, 2.0)]);
        let paragraph = &composite.paragraphs[0];
        let runs = layout.span_runs(&composite, paragraph, 0..4, Color::BLACK);
        assert_eq!(runs.len(), 1);
        assert_eq!(
            xs(&runs[0]),
            vec![0.0, 9.0],
            "two glyphs for four graphemes"
        );
        assert_eq!(composite.advances, vec![3.0, 3.0, 3.0, 2.0]);

        let tail = layout.span_runs(&composite, paragraph, 3..4, Color::BLACK);
        assert_eq!(xs(&tail[0]), vec![0.0]);
        let head = layout.span_runs(&composite, paragraph, 0..2, Color::BLACK);
        assert_eq!(xs(&head[0]), vec![0.0]);
        let inside = layout.span_runs(&composite, paragraph, 2..4, Color::BLACK);
        assert_eq!(inside.len(), 1);
        assert!(inside[0].1.iter().all(|g| g.cluster == 3));
    }

    #[test]
    fn drawn_positions_follow_the_shaped_pen_not_the_grapheme_widths() {
        let (layout, composite) = synthetic(
            "AVA",
            vec![glyph(0, 0.0, 7.0), glyph(1, 7.0, 8.0), glyph(2, 15.0, 8.0)],
        );
        let paragraph = &composite.paragraphs[0];
        let runs = layout.span_runs(&composite, paragraph, 0..3, Color::BLACK);
        assert_eq!(xs(&runs[0]), vec![0.0, 7.0, 15.0]);
        assert_eq!(xs(&runs[0]), paragraph.pen[..3].to_vec());
    }

    #[test]
    fn runs_split_at_format_boundaries_and_keep_their_positions() {
        let (mut layout, composite) = synthetic(
            "AVAV",
            vec![
                glyph(0, 0.0, 7.0),
                glyph(1, 7.0, 8.0),
                glyph(2, 15.0, 7.0),
                glyph(3, 22.0, 8.0),
            ],
        );
        layout.set_formats(vec![red_from(1, 2)]);
        let runs = layout.span_runs(&composite, &composite.paragraphs[0], 0..4, Color::BLACK);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].0, Color::BLACK);
        assert_eq!(runs[1].0, red());
        assert_eq!(runs[2].0, Color::BLACK);
        let all: Vec<f32> = runs.iter().flat_map(xs).collect();
        assert_eq!(
            all,
            vec![0.0, 7.0, 15.0, 22.0],
            "splitting does not move a glyph"
        );
    }

    #[test]
    fn a_ligature_takes_the_colour_of_the_grapheme_it_starts_in() {
        let (mut layout, composite) =
            synthetic("ffi!", vec![glyph(0, 0.0, 9.0), glyph(3, 9.0, 2.0)]);
        layout.set_formats(vec![red_from(1, 3)]);
        let runs = layout.span_runs(&composite, &composite.paragraphs[0], 0..4, Color::BLACK);
        assert_eq!(runs.len(), 2);
        assert_eq!(
            runs[0].0,
            Color::BLACK,
            "the ligature starts in an unformatted grapheme"
        );
        assert_eq!(xs(&runs[0]), vec![0.0]);
        assert_eq!(runs[1].0, red());
        assert_eq!(xs(&runs[1]), vec![9.0]);
    }

    #[test]
    fn a_mark_is_drawn_with_its_base_grapheme() {
        let (layout, composite) = synthetic(
            "e\u{301}x",
            vec![glyph(0, 0.0, 5.0), glyph(0, -1.0, 0.0), glyph(3, 5.0, 4.0)],
        );
        let runs = layout.span_runs(&composite, &composite.paragraphs[0], 0..2, Color::BLACK);
        assert_eq!(runs.len(), 1);
        assert_eq!(xs(&runs[0]), vec![0.0, -1.0, 5.0]);
    }

    #[test]
    fn right_to_left_glyphs_are_positioned_from_the_leftmost_glyph_of_the_line() {
        let (layout, composite) = synthetic(
            "\u{5d0}\u{5d1}\u{5d2}",
            vec![glyph(4, 0.0, 3.0), glyph(2, 3.0, 2.0), glyph(0, 5.0, 1.0)],
        );
        let paragraph = &composite.paragraphs[0];
        assert!(!paragraph.logical_order);
        let runs = layout.span_runs(&composite, paragraph, 0..3, Color::BLACK);
        assert_eq!(xs(&runs[0]), vec![0.0, 3.0, 5.0]);
        let first_two = layout.span_runs(&composite, paragraph, 0..2, Color::BLACK);
        assert_eq!(xs(&first_two[0]), vec![0.0, 2.0]);
    }

    #[test]
    fn glyph_slices_match_scanning_every_glyph_on_a_many_line_paragraph() {
        let mut text = String::new();
        let mut glyphs = Vec::new();
        let mut pen = 0.0f32;
        let mut byte = 0;
        for i in 0..150 {
            text.push_str("ab");
            if i % 3 == 0 {
                glyphs.push(glyph(byte, pen, 7.0));
                pen += 7.0;
            } else {
                glyphs.push(glyph(byte, pen, 4.0));
                glyphs.push(glyph(byte + 1, pen + 4.0, 5.0));
                pen += 9.0;
            }
            byte += 2;
        }
        let (layout, composite) = synthetic(&text, glyphs);
        let paragraph = &composite.paragraphs[0];
        assert!(paragraph.logical_order);
        let count = composite.grapheme_count();
        let mut lines = 0;
        for width in [1, 2, 7, 13, 64] {
            let mut start = 0;
            while start < count {
                let end = (start + width).min(count);
                let (lo, hi) = (composite.starts[start], composite.starts[end]);
                assert_eq!(
                    paragraph.glyphs_in(lo, hi),
                    paragraph.glyphs_in_by_scan(lo, hi),
                    "graphemes {start}..{end}"
                );
                let runs = layout.span_runs(&composite, paragraph, start..end, Color::BLACK);
                let drawn: usize = runs.iter().map(|r| r.1.len()).sum();
                assert_eq!(drawn, paragraph.glyphs_in_by_scan(lo, hi).len());
                start = end;
                lines += 1;
            }
        }
        assert!(lines > 500);
    }

    fn arial(size: f32) -> Font {
        let raw = crate::text::font_database::with_global_font_database(|db| {
            db.get_raw_font_data("Arial")
        })
        .expect("Arial is installed");
        Font::new("Arial", size).with_font_data(raw)
    }

    #[test]
    fn shaped_glyphs_of_a_kerned_pair_sit_at_the_cursor_positions() {
        let font = arial(16.0);
        let mut layout = TextLayout::new("AVAVAV", font.clone());
        layout.do_layout();
        let line = layout.line_at(0).unwrap();
        let composite = layout.composite.0.as_deref().unwrap();
        let paragraph = composite
            .paragraph_of(0)
            .expect("Arial shapes the paragraph");
        assert_eq!(paragraph.layout.glyphs.len(), 6, "one glyph per grapheme");

        let runs = layout.span_runs(composite, paragraph, 0..6, Color::BLACK);
        assert_eq!(runs.len(), 1);
        let metrics = FontMetrics::from_font(&font);
        let kern = metrics.horizontal_advance_exact("AV", &font)
            - metrics.horizontal_advance_exact("A", &font)
            - metrics.horizontal_advance_exact("V", &font);
        let offset =
            |i: usize| runs[0].1[i].x - (line.cursor_to_x(i, Edge::Leading) - line.position.x);
        assert!(offset(0).abs() < 1e-3, "glyph 0: {}", offset(0));
        for i in 1..6 {
            assert!(
                (offset(i) - offset(1)).abs() < 1e-3,
                "glyph {i}: offset {} vs {}",
                offset(i),
                offset(1)
            );
        }
        let kern_26_6 = (f64::from(kern) * 64.0).round() as i64;
        let second_half = (kern_26_6 - (kern_26_6 >> 1)) as f32 / 64.0;
        assert!(
            offset(1).abs() < 1e-3 || (offset(1) - second_half).abs() < 1e-3,
            "offset {} is neither 0 nor the second half of the kern {second_half}",
            offset(1)
        );
        #[cfg(windows)]
        {
            let metrics = FontMetrics::from_font(&font);
            let a_alone = metrics.horizontal_advance_exact("A", &font);
            assert!(
                (runs[0].1[1].x - a_alone).abs() > 0.25,
                "AV is kerned: {}",
                runs[0].1[1].x
            );
        }
    }

    #[test]
    fn drawing_a_layout_matches_drawing_its_text_as_one_shaped_string() {
        use crate::paint::pixmap::Pixmap;
        let font = arial(16.0);
        let text = "AVAV To Wa fi";
        let mut layout = TextLayout::new(text, font.clone());
        layout.do_layout();
        let line = layout.line_at(0).unwrap();
        let baseline = PointF::new(4.0, 2.0 + line.position.y + line.ascent);

        let mut by_layout = Pixmap::new(200, 40).unwrap();
        {
            let mut painter = Painter::begin(&mut by_layout);
            layout.draw(&mut painter, PointF::new(4.0, 2.0), &[]);
        }
        let mut by_text = Pixmap::new(200, 40).unwrap();
        {
            let mut painter = Painter::begin(&mut by_text);
            painter.draw_text_colored(baseline, text, &font, Color::BLACK);
        }
        assert!(
            by_text.data().iter().any(|&b| b != 0),
            "the reference draws something"
        );
        assert_eq!(by_layout.data(), by_text.data());
    }

    #[test]
    fn a_format_boundary_does_not_move_drawn_glyphs() {
        use crate::paint::pixmap::Pixmap;
        let font = arial(16.0);
        let text = "AVAVAV";
        let mut plain = TextLayout::new(text, font.clone());
        plain.do_layout();
        let mut formatted = plain.clone();
        formatted.set_formats(vec![red_from(2, 2)]);

        let render = |layout: &TextLayout| {
            let mut pm = Pixmap::new(120, 30).unwrap();
            {
                let mut painter = Painter::begin(&mut pm);
                layout.draw(&mut painter, PointF::new(2.0, 2.0), &[]);
            }
            pm
        };
        let (a, b) = (render(&plain), render(&formatted));
        let covered =
            |pm: &Pixmap| -> Vec<bool> { pm.data().chunks(4).map(|p| p[3] != 0).collect() };
        assert_eq!(covered(&a), covered(&b));
        assert_ne!(a.data(), b.data(), "the formatted run is red");
    }

    fn bearing_composite(
        text: &str,
        advances: &[f32],
        bearings: &[f32],
        space_bearings: Vec<(usize, f32)>,
        breaks: &[usize],
    ) -> CompositeText {
        let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(i, _)| i).collect();
        starts.push(text.len());
        assert_eq!(advances.len(), starts.len() - 1);
        let mut break_before = vec![false; starts.len()];
        for &g in breaks {
            break_before[g] = true;
        }
        CompositeText {
            text: text.to_owned(),
            starts,
            advances: advances.to_vec(),
            bearings: bearings.to_vec(),
            space_bearings,
            paragraphs: Vec::new(),
            break_before,
            levels: Vec::new(),
            base_rtl: false,
        }
    }

    #[test]
    fn a_grapheme_reads_the_first_glyph_of_the_cluster_it_is_in() {
        let of = |starts: &[usize], clusters: &[usize]| {
            let glyphs = clusters.iter().map(|&c| glyph(c, 0.0, 1.0)).collect();
            TextLayout::glyph_of_graphemes(starts, &GlyphLayout { glyphs, width: 0.0 })
        };
        assert_eq!(
            of(&[0, 1, 2, 3, 4], &[0, 3]),
            vec![Some(0), Some(0), Some(0), Some(1)]
        );
        assert_eq!(
            of(&[0, 2, 4, 6], &[4, 2, 0]),
            vec![Some(2), Some(1), Some(0)]
        );
        assert_eq!(of(&[0, 3, 4], &[0, 0, 3]), vec![Some(0), Some(2)]);
    }

    #[test]
    fn a_word_ends_before_white_space_a_break_or_the_end() {
        let c = bearing_composite("ab cd-ef", &[1.0; 8], &[0.0; 8], Vec::new(), &[3, 6]);
        let ends: Vec<bool> = (0..8).map(|g| c.ends_chunk(g)).collect();
        assert_eq!(
            ends,
            [false, true, true, false, false, true, false, true],
            "a, b (a space follows), the space (a break follows), c, d, - (a break follows), e, f"
        );
        let c = bearing_composite("a \nb", &[1.0; 4], &[0.0; 4], Vec::new(), &[]);
        let ends: Vec<bool> = (0..4).map(|g| c.ends_chunk(g)).collect();
        assert_eq!(ends, [true, true, false, true]);
    }

    #[test]
    fn the_bearing_ending_a_line_follows_the_run_of_the_space_after_the_word() {
        let c = bearing_composite(
            "ab cd",
            &[4.0, 4.0, 3.0, 4.0, 4.0],
            &[0.0, 0.5, 0.0, 0.0, 1.0],
            vec![(1, 0.25), (4, 9.0)],
            &[3],
        );
        assert_eq!(c.end_bearing(1), 0.25);
        assert_eq!(c.end_bearing(4), 1.0);
        assert_eq!(c.end_bearing(0), 0.0);
    }

    #[test]
    fn the_first_word_is_too_wide_by_its_advances_and_the_bearing_that_ends_its_line() {
        let words = bearing_composite(
            "ab cd",
            &[4.0, 4.0, 3.0, 4.0, 4.0],
            &[0.0, 0.5, 0.0, 0.0, 1.0],
            Vec::new(),
            &[3],
        );
        assert!(words.first_word_overflows(0, 0.0, 8.25));
        assert!(!words.first_word_overflows(0, 0.0, 8.5));
        assert!(words.first_word_overflows(0, 6.0, 14.25));
        assert!(!words.first_word_overflows(0, 6.0, 14.5));

        let spaces = bearing_composite(
            "ab  ",
            &[4.0, 4.0, 3.0, 3.0],
            &[0.0, 0.5, 0.0, 0.0],
            Vec::new(),
            &[],
        );
        assert!(!spaces.first_word_overflows(0, 0.0, 8.0));
        assert!(spaces.first_word_overflows(0, 0.0, 7.75));

        let separated = bearing_composite(
            "ab\u{2028}",
            &[4.0, 4.0, 0.0],
            &[0.0, 0.5, 0.0],
            Vec::new(),
            &[],
        );
        assert!(separated.first_word_overflows(0, 0.0, 8.25));

        let ending = bearing_composite("ab", &[4.0, 4.0], &[0.0, 0.5], Vec::new(), &[]);
        assert!(ending.first_word_overflows(0, 0.0, 8.25));
        assert!(!ending.first_word_overflows(0, 0.0, 8.5));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn the_first_word_scan_stops_at_the_width_not_at_the_end_of_the_word() {
        let n = 2_000;
        let text = "a".repeat(n);
        let c = bearing_composite(&text, &vec![1.0; n], &vec![0.0; n], Vec::new(), &[]);
        FIRST_WORD_SCANNED.with(|s| s.set(0));
        for from in (0..n).step_by(10) {
            assert!(c.first_word_overflows(from, 0.0, 10.0 - 0.5));
        }
        let scanned = FIRST_WORD_SCANNED.with(Cell::get);
        assert!(scanned <= n, "scanned {scanned} graphemes for {n}");
    }

    fn oracle_font() -> Font {
        use crate::text::font::SharedFontData;
        Font::new("FerrokitOracleText", 16.0).with_font_data(SharedFontData::from_vec(
            include_bytes!("../../tests/data/oracle_text.ttf").to_vec(),
        ))
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn a_long_word_is_wrapped_in_work_linear_in_its_length() {
        let count = |n: usize| {
            let mut layout = TextLayout::new("abcdefghij".repeat(n / 10), oracle_font());
            layout.set_wrap_mode(WrapMode::WrapAtWordBoundaryOrAnywhere);
            layout.set_wrap_width(Some(100.0));
            FIRST_WORD_SCANNED.with(|s| s.set(0));
            layout.do_layout();
            assert!(
                layout.line_count() > n / 30,
                "the word is cut into many lines"
            );
            FIRST_WORD_SCANNED.with(Cell::get)
        };
        let (small, large) = (count(4_000), count(16_000));
        assert!(small > 0, "the scan is reached");
        assert!(
            large <= 5 * small,
            "4x the text scanned {large} graphemes against {small}: not linear"
        );
    }

    #[test]
    fn a_document_block_is_laid_out_once() {
        let mut doc = crate::text::document::TextDocument::from_plain_text("ab\tcd ef gh");
        doc.set_default_font(oracle_font());
        doc.set_tab_stop_distance(30.0);
        doc.set_text_width(40.0);
        let block = doc.block_at(0).unwrap();
        COMPOSITE_BUILDS.with(|c| c.set(0));
        let layout = doc.block_layout(block);
        assert!(layout.line_count() > 1);
        assert_eq!(COMPOSITE_BUILDS.with(Cell::get), 1);
    }
}
