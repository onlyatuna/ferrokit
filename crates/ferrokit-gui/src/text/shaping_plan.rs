// SPDX-License-Identifier: MIT OR Apache-2.0
//! Kerning source selection for shaped text runs based on OpenType layout tables and script rules.
//!
//! A text string is segmented into Unicode script runs, and each run is shaped with its resolved
//! script. For kerning, the shaper uses GPOS `kern` under the run's selected script and language
//! system (or `kerx` when present), falling back to a legacy `kern` table only when the script's
//! shaper supports fallback positioning.

use rustybuzz::ttf_parser::Tag;
use rustybuzz::ttf_parser::opentype_layout::LayoutTable;
use unicode_script::{Script, UnicodeScript};

/// Kerning source selected for a shaped run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KernSource {
    /// Handled by the shaper (via `kerx`, GPOS `kern`, or when no `kern` table exists).
    Shaper,
    /// Legacy `kern` table applied after shaping.
    KernTable,
    /// No kerning: a `kern` table exists, but the run's shaper does not apply fallback kerning.
    Nothing,
}

/// Converts a Unicode `Script` to the corresponding `rustybuzz::Script` via its 4-byte ISO 15924 tag.
pub(crate) fn buzz_script(script: Script) -> Option<rustybuzz::Script> {
    let tag: [u8; 4] = script.short_name().as_bytes().try_into().ok()?;
    rustybuzz::Script::from_iso15924_tag(Tag::from_bytes(&tag))
}

/// Splits `text` into `(byte_offset, Script)` runs.
///
/// Neutral scripts (`Common`, `Inherited`, `Unknown`) remain in the current run; if the current run
/// is still neutral, it adopts the first non-neutral script encountered. Combining marks never
/// start a new run.
pub(crate) fn script_items(text: &str) -> Vec<(usize, Script)> {
    let is_neutral = |s: Script| matches!(s, Script::Common | Script::Inherited | Script::Unknown);
    let mut items = Vec::new();
    let mut run_start = 0;
    let mut current = Script::Common;

    for (offset, ch) in text.char_indices() {
        let next = ch.script();
        if next == current || is_neutral(next) {
            continue;
        }
        if is_neutral(current) {
            current = next;
            continue;
        }
        if is_combining_mark(ch) {
            continue;
        }
        items.push((run_start, current));
        run_start = offset;
        current = next;
    }

    items.push((run_start, current));
    items
}

/// Returns the script runs covering `&paragraph[range]`, with byte offsets relative to
/// `range.start`.
///
/// Itemizing the full paragraph ensures that leading neutral characters at `range.start` inherit
/// the script of preceding text.
pub(crate) fn script_items_in(
    paragraph: &str,
    range: std::ops::Range<usize>,
) -> Vec<(usize, Script)> {
    let items = script_items(paragraph);
    let first = items.partition_point(|&(start, _)| start <= range.start) - 1;
    let mut result = vec![(0, items[first].1)];
    result.extend(
        items[first + 1..]
            .iter()
            .take_while(|&&(start, _)| start < range.end)
            .map(|&(start, script)| (start - range.start, script)),
    );
    result
}

fn is_combining_mark(ch: char) -> bool {
    unicode_linebreak::break_property(ch as u32) == unicode_linebreak::BreakClass::CombiningMark
        || unicode_bidi::bidi_class(ch) == unicode_bidi::BidiClass::NSM
}

/// Returns the ordered list of OpenType script tags tried for `script` and the number of valid
/// entries in the array.
fn script_tags(script: Script) -> ([Tag; 3], usize) {
    let short = script.short_name().as_bytes();
    let mut tags = [Tag::from_bytes(b"DFLT"); 3];
    let mut count = 0;

    let v2_tag = match script {
        Script::Bengali => Some(b"bng2"),
        Script::Devanagari => Some(b"dev2"),
        Script::Gujarati => Some(b"gjr2"),
        Script::Gurmukhi => Some(b"gur2"),
        Script::Kannada => Some(b"knd2"),
        Script::Malayalam => Some(b"mlm2"),
        Script::Oriya => Some(b"ory2"),
        Script::Tamil => Some(b"tml2"),
        Script::Telugu => Some(b"tel2"),
        Script::Myanmar => Some(b"mym2"),
        _ => None,
    };

    if let Some(v2) = v2_tag {
        // Indic scripts try v3 before v2; Myanmar uses only v2 before the legacy tag.
        if v2 != b"mym2" {
            tags[count] = Tag::from_bytes(&[v2[0], v2[1], v2[2], b'3']);
            count += 1;
        }
        tags[count] = Tag::from_bytes(v2);
        count += 1;
    }

    let legacy = match script {
        Script::Hiragana | Script::Katakana => *b"kana",
        Script::Lao => *b"lao ",
        Script::Yi => *b"yi  ",
        Script::Nko => *b"nko ",
        Script::Vai => *b"vai ",
        _ => [short[0].to_ascii_lowercase(), short[1], short[2], short[3]],
    };
    tags[count] = Tag::from_bytes(&legacy);
    count += 1;

    (tags, count)
}

/// Selects the first matching script tag from `tags`, falling back to `DFLT`, `dflt`, and `latn`.
fn select_script(table: Option<&LayoutTable>, tags: &[Tag]) -> Option<(u16, Tag)> {
    let table = table?;
    let fallbacks = [
        Tag::from_bytes(b"DFLT"),
        Tag::from_bytes(b"dflt"),
        Tag::from_bytes(b"latn"),
    ];
    tags.iter()
        .chain(fallbacks.iter())
        .find_map(|&tag| table.scripts.index(tag).map(|index| (index, tag)))
}

/// Returns `true` if the font at `(data, face_index)` supports `script` via AAT (`mort`/`morx`) or
/// an explicit OpenType GSUB script tag for `script`.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn font_supports_open_type_script(data: &[u8], face_index: u32, script: Script) -> bool {
    let Ok(face) = rustybuzz::ttf_parser::Face::parse(data, face_index) else {
        return false;
    };
    let raw = face.raw_face();
    if raw.table(Tag::from_bytes(b"mort")).is_some()
        || raw.table(Tag::from_bytes(b"morx")).is_some()
    {
        return true;
    }
    let Some(gsub) = face.tables().gsub else {
        return false;
    };
    let (tags, count) = script_tags(script);
    tags[..count]
        .iter()
        .any(|&tag| gsub.scripts.index(tag).is_some())
}

/// Returns `true` if the GPOS table defines a `kern` feature under the selected script and
/// language system (`dflt` preferred over the default language system).
fn gpos_has_kern(gpos: Option<&LayoutTable>, tags: &[Tag]) -> bool {
    let Some(gpos) = gpos else {
        return false;
    };
    let Some((index, _)) = select_script(Some(gpos), tags) else {
        return false;
    };
    let Some(script) = gpos.scripts.get(index) else {
        return false;
    };
    let system = script
        .languages
        .find(Tag::from_bytes(b"dflt"))
        .or(script.default_language);
    let kern = Tag::from_bytes(b"kern");
    system.is_some_and(|system| {
        system
            .feature_indices
            .into_iter()
            .any(|idx| gpos.features.get(idx).is_some_and(|f| f.tag == kern))
    })
}

/// Returns `true` if the shaper selected for `(script, gsub_script)` applies a legacy `kern` table.
fn shaper_applies_kern_table(script: Script, gsub_script: Option<Tag>) -> bool {
    let matches_any = |tags: &[&[u8; 4]]| {
        gsub_script.is_some_and(|tag| tags.iter().any(|t| tag == Tag::from_bytes(t)))
    };
    match script {
        Script::Thai | Script::Lao | Script::Khmer => false,
        Script::Myanmar => matches_any(&[b"DFLT", b"latn", b"mymr"]),
        Script::Bengali
        | Script::Devanagari
        | Script::Gujarati
        | Script::Gurmukhi
        | Script::Kannada
        | Script::Malayalam
        | Script::Oriya
        | Script::Tamil
        | Script::Telugu => matches_any(&[b"DFLT", b"latn"]),
        s if uses_universal_shaper(s) => matches_any(&[b"DFLT", b"latn"]),
        _ => true,
    }
}

/// Returns `true` if `script` is routed to the Universal Shaping Engine.
fn uses_universal_shaper(script: Script) -> bool {
    matches!(
        script.short_name(),
        "Tibt"
            | "Mong"
            | "Sinh"
            | "Buhd"
            | "Hano"
            | "Tglg"
            | "Tagb"
            | "Limb"
            | "Tale"
            | "Bugi"
            | "Khar"
            | "Sylo"
            | "Tfng"
            | "Bali"
            | "Nkoo"
            | "Phag"
            | "Cham"
            | "Kali"
            | "Lepc"
            | "Rjng"
            | "Saur"
            | "Sund"
            | "Egyp"
            | "Java"
            | "Kthi"
            | "Mtei"
            | "Lana"
            | "Tavt"
            | "Batk"
            | "Brah"
            | "Mand"
            | "Cakm"
            | "Plrd"
            | "Shrd"
            | "Takr"
            | "Dupl"
            | "Gran"
            | "Khoj"
            | "Sind"
            | "Mahj"
            | "Mani"
            | "Modi"
            | "Hmng"
            | "Phlp"
            | "Sidd"
            | "Tirh"
            | "Ahom"
            | "Mult"
            | "Adlm"
            | "Bhks"
            | "Marc"
            | "Newa"
            | "Gonm"
            | "Soyo"
            | "Zanb"
            | "Dogr"
            | "Gong"
            | "Rohg"
            | "Maka"
            | "Medf"
            | "Sogo"
            | "Sogd"
            | "Elym"
            | "Nand"
            | "Hmnp"
            | "Wcho"
            | "Chrs"
            | "Diak"
            | "Kits"
            | "Yezi"
            | "Cpmn"
            | "Ougr"
            | "Tnsa"
            | "Toto"
            | "Vith"
            | "Kawi"
            | "Nagm"
            | "Gara"
            | "Gukh"
            | "Krai"
            | "Onao"
            | "Sunu"
            | "Todr"
            | "Tutg"
            | "Berf"
            | "Sidt"
            | "Tayo"
            | "Tols"
            | "Jurc"
            | "Pcun"
            | "Seal"
    )
}

/// Determines which kerning source applies to a run of `script` in `face`.
pub(crate) fn kern_source(face: &rustybuzz::Face, script: Script) -> KernSource {
    let tables = face.tables();
    if tables.kerx.is_some() {
        return KernSource::Shaper;
    }
    let (tags, count) = script_tags(script);
    let tags = &tags[..count];
    if tables.gpos.is_some() && gpos_has_kern(tables.gpos.as_ref(), tags) {
        return KernSource::Shaper;
    }
    if tables.kern.is_none() {
        return KernSource::Shaper;
    }
    let gsub_script = select_script(tables.gsub.as_ref(), tags).map(|(_, tag)| tag);
    if shaper_applies_kern_table(script, gsub_script) {
        KernSource::KernTable
    } else {
        KernSource::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(script: Script) -> Vec<[u8; 4]> {
        let (tags, count) = script_tags(script);
        tags[..count].iter().map(|t| t.to_bytes()).collect()
    }

    #[test]
    fn script_items_group_neutral_and_combining_marks() {
        assert_eq!(script_items("12 ab"), [(0, Script::Latin)]);
        assert_eq!(
            script_items("ab 12 \u{05d0}\u{05d1} 3"),
            [(0, Script::Latin), (6, Script::Hebrew)]
        );
        assert_eq!(
            script_items("a\u{0483}\u{0300}b"),
            [(0, Script::Latin)],
            "combining marks stay with their base script run"
        );
        assert_eq!(
            script_items("日本語テキスト"),
            [(0, Script::Han), (9, Script::Katakana)]
        );
        assert_eq!(script_items("123"), [(0, Script::Common)]);
    }

    #[test]
    fn script_items_in_inherits_preceding_context() {
        let paragraph = "abc 123 \u{05d0}\u{05d1}";
        assert_eq!(
            script_items_in(paragraph, 4..paragraph.len()),
            [(0, Script::Latin), (4, Script::Hebrew)]
        );
    }

    #[test]
    fn script_tags_follow_opentype_mappings() {
        assert_eq!(tags(Script::Latin), [*b"latn"]);
        assert_eq!(tags(Script::Arabic), [*b"arab"]);
        assert_eq!(tags(Script::Common), [*b"zyyy"]);
        assert_eq!(tags(Script::Devanagari), [*b"dev3", *b"dev2", *b"deva"]);
        assert_eq!(tags(Script::Myanmar), [*b"mym2", *b"mymr"]);
        assert_eq!(tags(Script::Hiragana), [*b"kana"]);
        assert_eq!(tags(Script::Katakana), [*b"kana"]);
        assert_eq!(tags(Script::Lao), [*b"lao "]);
        assert_eq!(tags(Script::Han), [*b"hani"]);
    }

    #[test]
    fn only_fallback_shapers_apply_kern_table() {
        let dflt = Some(Tag::from_bytes(b"DFLT"));
        let none = None;
        assert!(shaper_applies_kern_table(Script::Latin, none));
        assert!(shaper_applies_kern_table(Script::Hangul, none));
        assert!(shaper_applies_kern_table(Script::Arabic, none));
        assert!(!shaper_applies_kern_table(Script::Thai, dflt));
        assert!(!shaper_applies_kern_table(Script::Khmer, dflt));
        assert!(shaper_applies_kern_table(Script::Devanagari, dflt));
        assert!(!shaper_applies_kern_table(Script::Devanagari, none));
        assert!(!shaper_applies_kern_table(
            Script::Devanagari,
            Some(Tag::from_bytes(b"dev2"))
        ));
        assert!(shaper_applies_kern_table(
            Script::Myanmar,
            Some(Tag::from_bytes(b"mymr"))
        ));
        assert!(!shaper_applies_kern_table(Script::Tibetan, none));
        assert!(shaper_applies_kern_table(Script::Tibetan, dflt));
    }
}
