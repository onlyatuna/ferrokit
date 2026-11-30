// SPDX-License-Identifier: MIT OR Apache-2.0
//! Single-line bidirectional itemization, shaping, and visual ordering.

use crate::application::LayoutDirection;
use crate::text::bidi;
use crate::text::font::Font;
use crate::text::font_database::resolve_font_engines_for_text_global;
use crate::text::font_metrics::FontMetrics;
use crate::text::glyph_layout::{FontEngine, GlyphLayout, PositionedGlyph};
use crate::text::layout::{is_unshaped, tab_width};
use unicode_segmentation::UnicodeSegmentation;

/// Paragraph-level layout options for single-line text measurement and drawing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextOption {
    pub text_direction: LayoutDirection,
    pub tab_stop_distance: f32,
}

impl Default for TextOption {
    fn default() -> Self {
        Self {
            text_direction: LayoutDirection::LayoutDirectionAuto,
            tab_stop_distance: -1.0,
        }
    }
}

/// Shaped or blank content carried by a single directional [`Item`].
pub(crate) enum ItemContent {
    Glyphs {
        engines: Vec<FontEngine>,
        glyphs: Vec<PositionedGlyph>,
    },
    Blank,
}

/// One uniform-direction item produced by line itemization.
pub(crate) struct Item {
    pub level: u8,
    pub width: f32,
    pub content: ItemContent,
}

/// A sequence of directional items for a single line, stored in logical order.
pub(crate) struct LineItems {
    items: Vec<Item>,
}

/// Truncates `value` toward zero to 26.6 fixed-point precision (1/64 px).
pub(crate) fn trunc_fixed_26_6(value: f32) -> f32 {
    (f64::from(value) * 64.0).trunc() as f32 / 64.0
}

impl LineItems {
    /// Itemizes and shapes `text` for a single line using `font` and `option`.
    pub(crate) fn new(text: &str, font: &Font, option: &TextOption) -> Self {
        if text.is_empty() {
            return Self { items: Vec::new() };
        }

        let base_rtl = match option.text_direction {
            LayoutDirection::LeftToRight => false,
            LayoutDirection::RightToLeft => true,
            LayoutDirection::LayoutDirectionAuto => bidi::is_rtl(text),
        };

        let engines = resolve_font_engines_for_text_global(font, text);

        if !base_rtl && text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Self {
                items: vec![shaped_item(text, 0..text.len(), font, 0, &engines)],
            };
        }

        let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(idx, _)| idx).collect();
        starts.push(text.len());
        let levels = bidi::grapheme_levels(text, &starts, base_rtl);

        let mut items = Vec::new();
        let mut total_width = 0.0_f32;
        let mut run_start: Option<usize> = None;
        let mut run_level: u8 = 0;

        for g in 0..starts.len() - 1 {
            let byte_start = starts[g];
            let byte_end = starts[g + 1];
            let piece = &text[byte_start..byte_end];
            let level = levels.get(g).copied().unwrap_or(0);

            if piece == "\t" {
                if let Some(start) = run_start.take() {
                    let item = shaped_item(text, start..byte_start, font, run_level, &engines);
                    total_width += item.width;
                    items.push(item);
                }
                let width = tab_width(total_width, option.tab_stop_distance);
                total_width += width;
                items.push(Item {
                    level,
                    width,
                    content: ItemContent::Blank,
                });
            } else if is_unshaped(piece) {
                if let Some(start) = run_start.take() {
                    let item = shaped_item(text, start..byte_start, font, run_level, &engines);
                    total_width += item.width;
                    items.push(item);
                }
                items.push(Item {
                    level,
                    width: 0.0,
                    content: ItemContent::Blank,
                });
            } else if let Some(start) = run_start {
                if level != run_level {
                    let item = shaped_item(text, start..byte_start, font, run_level, &engines);
                    total_width += item.width;
                    items.push(item);
                    run_start = Some(byte_start);
                    run_level = level;
                }
            } else {
                run_start = Some(byte_start);
                run_level = level;
            }
        }

        if let Some(start) = run_start {
            let item = shaped_item(text, start..text.len(), font, run_level, &engines);
            items.push(item);
        }

        Self { items }
    }

    /// Returns the total advance width across all logical items.
    pub(crate) fn width(&self) -> f32 {
        self.items.iter().map(|item| item.width).sum()
    }

    /// Returns items in UAX #9 visual order paired with their left-edge x offset starting at `0.0`.
    pub(crate) fn visual(&self) -> Vec<(f32, &Item)> {
        let levels: Vec<u8> = self.items.iter().map(|item| item.level).collect();
        let order = bidi::visual_order(&levels);
        let mut x = 0.0_f32;
        let mut result = Vec::with_capacity(order.len());
        for idx in order {
            let item = &self.items[idx];
            result.push((x, item));
            x += item.width;
        }
        result
    }
}

fn shaped_item(
    text: &str,
    range: std::ops::Range<usize>,
    font: &Font,
    level: u8,
    engines: &[FontEngine],
) -> Item {
    let run_text = &text[range.clone()];
    if engines.is_empty() {
        let width = FontMetrics::from_font(font).horizontal_advance(run_text, font);
        return Item {
            level,
            width,
            content: ItemContent::Blank,
        };
    }

    let layout = GlyphLayout::shape_piece(text, range, font, engines, Some(level % 2 == 1));
    let glyphs = layout
        .glyphs
        .into_iter()
        .filter(|glyph| {
            !run_text
                .get(glyph.cluster..)
                .is_some_and(|tail| tail.starts_with('\u{ad}') || tail.starts_with('\u{c}'))
        })
        .collect();

    Item {
        level,
        width: layout.width,
        content: ItemContent::Glyphs {
            engines: engines.to_vec(),
            glyphs,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pen_positions_keep_a_64th_of_a_pixel() {
        assert_eq!(trunc_fixed_26_6(0.0), 0.0);
        assert_eq!(trunc_fixed_26_6(1.5), 1.5);
        assert_eq!(trunc_fixed_26_6(-1.5), -1.5);
        // 1/64 = 0.015625; 1/128 = 0.0078125 truncates to 0.0.
        assert_eq!(trunc_fixed_26_6(1.0 / 64.0), 1.0 / 64.0);
        assert_eq!(trunc_fixed_26_6(1.0 / 128.0), 0.0);
        assert_eq!(trunc_fixed_26_6(-1.0 / 128.0), 0.0);
        assert_eq!(trunc_fixed_26_6(10.0 + 3.0 / 128.0), 10.0 + 1.0 / 64.0);
        assert_eq!(
            trunc_fixed_26_6(-(10.0 + 3.0 / 128.0)),
            -(10.0 + 1.0 / 64.0)
        );
    }
}
