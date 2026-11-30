// SPDX-License-Identifier: MIT OR Apache-2.0
//! Unicode Bidirectional Algorithm (UAX #9) helpers for paragraph base direction,
//! per-grapheme embedding levels, level runs, and visual reordering.

use unicode_bidi::{BidiClass, BidiInfo, Level, bidi_class};

/// Determines whether a paragraph has a right-to-left base direction according to
/// UAX #9 rules P2 and P3, scanning the full string while tracking explicit
/// directional isolate nesting depth.
pub(crate) fn is_rtl(text: &str) -> bool {
    if text.is_ascii() {
        return false;
    }

    let mut depth: usize = 0;
    for ch in text.chars() {
        match bidi_class(ch) {
            BidiClass::RLI | BidiClass::LRI | BidiClass::FSI => {
                depth = depth.saturating_add(1);
            }
            BidiClass::PDI => {
                depth = depth.saturating_sub(1);
            }
            BidiClass::L if depth == 0 => return false,
            BidiClass::R | BidiClass::AL if depth == 0 => return true,
            _ => {}
        }
    }

    false
}

/// Computes UAX #9 embedding levels for each grapheme cluster in `text`.
///
/// `starts` must contain the starting byte offset of each grapheme followed by
/// `text.len()`. Returns an empty vector when `starts.len() < 2` or when every
/// grapheme resolves to level `0`.
pub(crate) fn grapheme_levels(text: &str, starts: &[usize], base_rtl: bool) -> Vec<u8> {
    if starts.len() < 2 {
        return Vec::new();
    }

    if !base_rtl
        && !text.chars().any(|c| {
            c as u32 >= 0x590
                && matches!(
                    bidi_class(c),
                    BidiClass::R
                        | BidiClass::AN
                        | BidiClass::LRE
                        | BidiClass::LRO
                        | BidiClass::AL
                        | BidiClass::RLE
                        | BidiClass::RLO
                        | BidiClass::PDF
                        | BidiClass::LRI
                        | BidiClass::RLI
                        | BidiClass::FSI
                        | BidiClass::PDI
                )
        })
    {
        return Vec::new();
    }

    let base_level = if base_rtl { Level::rtl() } else { Level::ltr() };
    let info = BidiInfo::new(text, Some(base_level));

    let mut offsets = Vec::new();
    let mut classes = Vec::new();
    let mut levels = Vec::new();
    for (byte_idx, _) in text.char_indices() {
        offsets.push(byte_idx);
        classes.push(info.original_classes[byte_idx]);
        levels.push(info.levels[byte_idx].number());
    }

    if offsets.is_empty() {
        return Vec::new();
    }

    let base = u8::from(base_rtl);

    // Apply UAX #9 Rule L1 from the end of the text.
    let mut reset = true;
    for i in (0..levels.len()).rev() {
        match classes[i] {
            BidiClass::B | BidiClass::S => {
                levels[i] = base;
                reset = true;
            }
            BidiClass::WS
            | BidiClass::LRI
            | BidiClass::RLI
            | BidiClass::FSI
            | BidiClass::PDI
            | BidiClass::LRE
            | BidiClass::RLE
            | BidiClass::LRO
            | BidiClass::RLO
            | BidiClass::PDF
            | BidiClass::BN => {
                if reset {
                    levels[i] = base;
                }
            }
            _ => {
                reset = false;
            }
        }
    }

    // Equalize explicit formatting / boundary neutral runs to the minimum level
    // of their two bounding non-BN neighbors (using `base` at text boundaries).
    let mut i = 0;
    while i < levels.len() {
        if is_bn_or_explicit(classes[i]) {
            let start = i;
            while i < levels.len() && is_bn_or_explicit(classes[i]) {
                i += 1;
            }
            let left = if start == 0 { base } else { levels[start - 1] };
            let right = if i == levels.len() { base } else { levels[i] };
            let equalized = left.min(right);
            for level in &mut levels[start..i] {
                *level = equalized;
            }
        } else {
            i += 1;
        }
    }

    let mut result = Vec::with_capacity(starts.len() - 1);
    for &start in &starts[..starts.len() - 1] {
        let idx = offsets
            .binary_search(&start)
            .unwrap_or_else(|pos| pos.saturating_sub(1));
        result.push(levels[idx]);
    }

    if result.iter().all(|&level| level == 0) {
        Vec::new()
    } else {
        result
    }
}

fn is_bn_or_explicit(class: BidiClass) -> bool {
    matches!(
        class,
        BidiClass::LRE
            | BidiClass::RLE
            | BidiClass::LRO
            | BidiClass::RLO
            | BidiClass::PDF
            | BidiClass::BN
    )
}

/// A maximal contiguous run of items sharing the same UAX #9 embedding level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LevelRun {
    pub start: usize,
    pub end: usize,
    pub level: u8,
}

impl LevelRun {
    /// Returns `true` if this run has an odd (right-to-left) embedding level.
    pub fn is_rtl(&self) -> bool {
        self.level % 2 == 1
    }
}

/// Groups `levels` into maximal contiguous runs of equal embedding level in logical order.
pub(crate) fn level_runs(levels: &[u8]) -> Vec<LevelRun> {
    let mut runs = Vec::new();
    let mut start = 0;
    while start < levels.len() {
        let level = levels[start];
        let mut end = start + 1;
        while end < levels.len() && levels[end] == level {
            end += 1;
        }
        runs.push(LevelRun { start, end, level });
        start = end;
    }
    runs
}

/// Computes visual reordering indices from logical embedding levels using UAX #9 Rule L2.
pub(crate) fn visual_order(levels: &[u8]) -> Vec<usize> {
    if levels.is_empty() {
        return Vec::new();
    }

    let mut order: Vec<usize> = (0..levels.len()).collect();
    let highest = levels.iter().copied().max().unwrap_or(0);
    let lowest = levels.iter().copied().min().unwrap_or(0);
    let stop = lowest + u8::from(lowest % 2 == 0);

    for level in (stop..=highest).rev() {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= level {
                let start = i;
                while i < order.len() && levels[order[i]] >= level {
                    i += 1;
                }
                order[start..i].reverse();
            } else {
                i += 1;
            }
        }
    }

    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_segmentation::UnicodeSegmentation;

    fn grapheme_starts(text: &str) -> Vec<usize> {
        let mut starts: Vec<usize> = text.grapheme_indices(true).map(|(idx, _)| idx).collect();
        starts.push(text.len());
        starts
    }

    #[test]
    fn is_rtl_empty_and_ascii() {
        assert!(!is_rtl(""));
        assert!(!is_rtl("hello world 123\n"));
    }

    #[test]
    fn is_rtl_strong_characters() {
        assert!(is_rtl("שלום"));
        assert!(is_rtl("123 שלום"));
        assert!(!is_rtl("hello שלום"));
        assert!(is_rtl("مرحبا hello"));
    }

    #[test]
    fn is_rtl_respects_isolate_nesting() {
        // RLI ... PDI wraps an RTL run; the first depth-0 strong char is 'a' (L).
        let ltr_outer = "\u{2067}שלום\u{2069}a";
        assert!(!is_rtl(ltr_outer));

        // LRI ... PDI wraps an LTR run; the first depth-0 strong char is Hebrew (R).
        let rtl_outer = "\u{2066}abc\u{2069}ש";
        assert!(is_rtl(rtl_outer));

        // Unclosed isolate never returns to depth 0.
        let unclosed = "\u{2066}abc שלום";
        assert!(!is_rtl(unclosed));
    }

    #[test]
    fn grapheme_levels_fast_paths() {
        assert!(grapheme_levels("", &[0], false).is_empty());
        assert!(grapheme_levels("a", &[0], false).is_empty());
        let text = "Hello, world!";
        let starts = grapheme_starts(text);
        assert!(grapheme_levels(text, &starts, false).is_empty());
    }

    #[test]
    fn grapheme_levels_ltr_base_with_rtl_run() {
        let text = "hi שלום!";
        let starts = grapheme_starts(text);
        let levels = grapheme_levels(text, &starts, false);
        // 'h', 'i', ' ' -> 0; four Hebrew letters -> 1; trailing '!' -> 0 (L1/neutral at LTR end)
        assert_eq!(levels, vec![0, 0, 0, 1, 1, 1, 1, 0]);
    }

    #[test]
    fn grapheme_levels_rtl_base_trailing_whitespace_resets() {
        let text = "abc ";
        let starts = grapheme_starts(text);
        let levels = grapheme_levels(text, &starts, true);
        // 'a', 'b', 'c' -> 2; trailing space resets to base level 1 per L1.
        assert_eq!(levels, vec![2, 2, 2, 1]);
    }

    #[test]
    fn grapheme_levels_l1_resets_before_paragraph_separator() {
        let text = "abc \nש";
        let starts = grapheme_starts(text);
        let levels = grapheme_levels(text, &starts, true);
        // 'abc' -> 2, ' ' before '\n' -> 1, '\n' -> 1, 'ש' -> 1
        assert_eq!(levels, vec![2, 2, 2, 1, 1, 1]);
    }

    #[test]
    fn grapheme_levels_equalizes_explicit_formatting() {
        let text = "a\u{202B}ש\u{202C}b";
        let starts = grapheme_starts(text);
        let levels = grapheme_levels(text, &starts, false);
        // 'a' (0), RLE (min(0,1)=0), 'ש' (1), PDF (min(1,0)=0), 'b' (0)
        assert_eq!(levels, vec![0, 0, 1, 0, 0]);
    }

    #[test]
    fn level_runs_groups_contiguous_levels() {
        assert!(level_runs(&[]).is_empty());
        let runs = level_runs(&[0, 0, 1, 1, 1, 2, 0]);
        assert_eq!(
            runs,
            vec![
                LevelRun {
                    start: 0,
                    end: 2,
                    level: 0
                },
                LevelRun {
                    start: 2,
                    end: 5,
                    level: 1
                },
                LevelRun {
                    start: 5,
                    end: 6,
                    level: 2
                },
                LevelRun {
                    start: 6,
                    end: 7,
                    level: 0
                },
            ]
        );
        assert!(!runs[0].is_rtl());
        assert!(runs[1].is_rtl());
        assert!(!runs[2].is_rtl());
    }

    fn starts(text: &str) -> Vec<usize> {
        let mut starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        starts.push(text.len());
        starts
    }

    #[test]
    fn left_to_right_text_needs_no_levels() {
        assert!(grapheme_levels("abc def", &starts("abc def"), false).is_empty());
        assert!(grapheme_levels("a \u{e9}b", &starts("a \u{e9}b"), false).is_empty());
    }

    #[test]
    fn hebrew_letters_are_one_right_to_left_run() {
        let text = "abc \u{5d0}\u{5d1}\u{5d2} def";
        let levels = grapheme_levels(text, &starts(text), false);
        assert_eq!(levels, vec![0, 0, 0, 0, 1, 1, 1, 0, 0, 0, 0]);
        let runs = level_runs(&levels);
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[1].start, runs[1].end, runs[1].is_rtl()), (4, 7, true));
    }

    #[test]
    fn the_first_strong_character_sets_the_base_direction() {
        assert!(!is_rtl("abc \u{5d0}"));
        assert!(is_rtl("\u{5d0}\u{5d1} abc"));
        assert!(is_rtl("12 \u{5d0}"));
        assert!(!is_rtl("12 345"));
        let text = "\u{5d0}\u{5d1} abc";
        assert_eq!(
            grapheme_levels(text, &starts(text), true),
            vec![1, 1, 1, 2, 2, 2]
        );
    }

    #[test]
    fn digits_inside_right_to_left_text_go_up_one_level() {
        let text = "\u{5d0}12\u{5d1}";
        assert_eq!(grapheme_levels(text, &starts(text), true), vec![1, 2, 2, 1]);
    }

    #[test]
    fn visual_order_reverses_odd_runs_and_nested_runs_twice() {
        assert_eq!(visual_order(&[0, 1, 0]), vec![0, 1, 2]);
        assert_eq!(
            visual_order(&[1, 1]),
            vec![0, 1].into_iter().rev().collect::<Vec<_>>()
        );
        assert_eq!(visual_order(&[1, 2, 1]), vec![2, 1, 0]);
        assert_eq!(visual_order(&[0, 1, 2, 1, 0]), vec![0, 3, 2, 1, 4]);
        assert_eq!(visual_order(&[0, 0]), vec![0, 1]);
    }

    #[test]
    fn white_space_before_a_tab_or_the_end_goes_back_to_the_base_level() {
        // UAX #9 Rule L1 across the full text: whitespace before a tab or at the end resets to base.
        let text = "ab \tcd e ";
        assert_eq!(
            grapheme_levels(text, &starts(text), true),
            vec![2, 2, 1, 1, 2, 2, 2, 2, 1]
        );
    }

    #[test]
    fn boundary_neutrals_take_the_lower_level_of_their_neighbours() {
        let text = "\u{5d0}\u{200d}ab";
        assert_eq!(
            grapheme_levels(text, &starts(text), false),
            vec![1, 0, 0, 0]
        );
        let text = "ab\u{200d}\u{5d0}";
        assert_eq!(
            grapheme_levels(text, &starts(text), false),
            vec![0, 0, 0, 1]
        );
    }

    #[test]
    fn isolates_hide_their_text_from_the_base_direction() {
        assert!(!is_rtl("\u{2067}\u{5d0}\u{2069}abc"));
        assert!(is_rtl("\u{2066}abc\u{2069}\u{5d0}"));
        assert!(is_rtl("\u{2067}\u{2066}abc\u{2069}\u{5d0}\u{2069} \u{5d1}"));
    }
}
