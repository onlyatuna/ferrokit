// SPDX-License-Identifier: LGPL-3.0-only
//! Linux font registry, fontconfig integration, and per-script fallback resolution.

use super::*;
use crate::text::box_face::BoxFace;
use crate::text::fontconfig_catalog::{Family, Handle, Registry, Request, Slant};
use crate::text::fontconfig_ffi;
use crate::text::glyph_layout::{
    ScriptChains, emoji_sequence_flags, item_script_key, skips_fallback,
};
use crate::text::outline_face::OutlineFace;
use rustybuzz::ttf_parser::{Face, Tag, name::Name};

const FULL_CHAIN_PROBE: &str = "Aa \u{3a9}\u{3c9} \u{42f}\u{44f} \u{531}\u{561} \u{5d0}\u{5d1} \u{639}\u{628} \u{710} \u{780} \u{928} \u{995} \u{b95} \u{c15} \u{d15} \u{dc3} \u{e01} \u{e81} \u{f40} \u{1000} \u{10d0} \u{1780} \u{3042}\u{30ab} \u{4e2d} \u{d55c} \u{a9}\u{20ac}\u{2192}\u{2211}\u{2605}\u{2713}\u{2665} \u{1F600}";

/// Linux font catalog state and resolved-family tracking.
pub(super) struct LinuxFonts {
    registry: Option<Registry>,
    resolved_families: HashMap<String, String>,
    base_search_paths: usize,
}

impl LinuxFonts {
    pub(super) fn new(base_search_paths: usize) -> Self {
        Self {
            registry: None,
            resolved_families: HashMap::new(),
            base_search_paths,
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.registry = None;
        self.resolved_families.clear();
    }

    pub(super) fn registry(&mut self, search_paths: &[PathBuf]) -> &mut Registry {
        if self.registry.is_none() {
            let mut reg = if fontconfig_ffi::is_available()
                && let Some(faces) = fontconfig_ffi::list_fonts()
            {
                let mut reg = Registry::from_fontconfig(&faces);
                if search_paths.len() > self.base_search_paths {
                    register_scanned_faces(&mut reg, &search_paths[self.base_search_paths..]);
                }
                reg
            } else {
                let mut reg = Registry::without_fontconfig();
                register_scanned_faces(&mut reg, search_paths);
                reg
            };
            let _ = &mut reg;
            self.registry = Some(reg);
        }
        self.registry.as_mut().expect("registry initialized")
    }

    pub(super) fn registered_faces(&mut self, search_paths: &[PathBuf]) -> Vec<FontFamilyInfo> {
        self.registry(search_paths)
            .fonts()
            .map(|(family, handle, weight, slant)| FontFamilyInfo {
                family: family.name.clone(),
                path: Some(handle.path.clone()),
                face_index: handle.face_index(),
                fixed_pitch: family.fixed_pitch,
                weight,
                italic: slant != Slant::Normal,
                stretch: 100,
            })
            .collect()
    }
}

fn register_scanned_faces(reg: &mut Registry, paths: &[PathBuf]) {
    for info in scan_font_directories(paths) {
        let Some(path) = info.path else {
            continue;
        };
        let slant = if info.italic {
            Slant::Italic
        } else {
            Slant::Normal
        };
        reg.add_font(
            &info.family,
            info.weight,
            slant,
            info.stretch,
            info.fixed_pitch,
            Handle {
                path,
                index: info.face_index as i32,
            },
        );
    }
}

/// Resolved font face together with its backing bytes and canonical family name.
pub(super) struct Found {
    family: String,
    raw_data: SharedFontData,
    face: SharedGlyphFace,
}

impl Found {
    pub(super) fn family(&self) -> &str {
        &self.family
    }
}

/// Extracts the style/subfamily name from sfnt `OS/2` and `name` tables.
pub(super) fn sfnt_style_name(data: &[u8], index: u32) -> String {
    let Ok(face) = Face::parse(data, index) else {
        return String::new();
    };
    let Some(name_table) = face.tables().name else {
        return String::new();
    };

    let wws_consistent = face
        .raw_face()
        .table(Tag::from_bytes(b"OS/2"))
        .filter(|t| t.len() >= 78)
        .is_some_and(|os2| u16::from_be_bytes([os2[62], os2[63]]) & 0x100 != 0);

    let name_ids: &[u16] = if wws_consistent {
        &[17, 2]
    } else {
        &[22, 17, 2]
    };

    for &target_id in name_ids {
        let mut win_english: Option<Name<'_>> = None;
        let mut win_first: Option<Name<'_>> = None;
        let mut apple_english: Option<Name<'_>> = None;
        let mut apple_roman: Option<Name<'_>> = None;
        let mut has_apple = false;
        let mut unicode_iso: Option<Name<'_>> = None;

        for rec in name_table.names {
            if rec.name_id != target_id {
                continue;
            }
            match rec.platform_id {
                PlatformId::Windows if matches!(rec.encoding_id, 0 | 1 | 10) => {
                    if win_first.is_none() {
                        win_first = Some(rec);
                    }
                    if rec.language_id & 0x3ff == 0x009 && win_english.is_none() {
                        win_english = Some(rec);
                    }
                }
                PlatformId::Macintosh => {
                    has_apple = true;
                    if rec.language_id == 0 && apple_english.is_none() {
                        apple_english = Some(rec);
                    }
                    if rec.encoding_id == 0 && apple_roman.is_none() {
                        apple_roman = Some(rec);
                    }
                }
                PlatformId::Unicode | PlatformId::Iso if unicode_iso.is_none() => {
                    unicode_iso = Some(rec);
                }
                _ => {}
            }
        }

        let chosen = win_english
            .or_else(|| (!has_apple).then_some(win_first).flatten())
            .or(apple_english)
            .or(apple_roman)
            .or(win_first)
            .or(unicode_iso);

        if let Some(rec) = chosen {
            let decoded = decode_sfnt_name(&rec);
            if !decoded.is_empty() {
                return decoded;
            }
        }
    }

    String::new()
}

fn decode_sfnt_name(rec: &Name<'_>) -> String {
    let raw_str = if rec.platform_id == PlatformId::Macintosh {
        rec.name.iter().map(|&b| b as char).collect::<String>()
    } else {
        let (pairs, _) = rec.name.as_chunks::<2>();
        let units = pairs.iter().map(|&c| u16::from_be_bytes(c));
        char::decode_utf16(units)
            .map(|r| r.unwrap_or('?'))
            .collect::<String>()
    };
    raw_str
        .chars()
        .map(|c| {
            if (32..=127).contains(&(c as u32)) {
                c
            } else {
                '?'
            }
        })
        .collect()
}

fn slant_from_style(style: FaceStyle) -> Slant {
    if style.oblique {
        Slant::Oblique
    } else if style.italic {
        Slant::Italic
    } else {
        Slant::Normal
    }
}

fn request_from_style(style: FaceStyle, color: bool) -> Request<'static> {
    let mut req = Request::new(style.weight, slant_from_style(style));
    req.color = color;
    req
}

fn load_handle_cached(
    file_cache: &mut HashMap<PathBuf, SharedFontData>,
    handle: &Handle,
    style: FaceStyle,
) -> Option<(SharedFontData, SharedGlyphFace)> {
    let canonical = handle
        .path
        .canonicalize()
        .unwrap_or_else(|_| handle.path.clone());
    let shared = match file_cache.get(&canonical) {
        Some(existing) => existing.clone(),
        None => {
            let loaded = SharedFontData::from_file(&canonical).ok()?;
            file_cache.insert(canonical, loaded.clone());
            loaded
        }
    };
    let face_index = handle.face_index();
    let face = parse_face_for_request(
        &shared,
        face_index,
        style.hint_style,
        style.weight,
        style.italic,
    )
    .ok()?;
    Some((shared, face))
}

impl FontDatabase {
    pub(super) fn resolve_registered(&mut self, family: &str, style: FaceStyle) -> Option<Found> {
        let request = request_from_style(style, false);
        let reg = self.linux.registry(&self.search_paths);
        let mut loaded: Option<(String, SharedFontData, SharedGlyphFace)> = None;
        let mut blacklist = Vec::new();
        let matched = reg.find_exact(
            family,
            &request,
            &mut blacklist,
            &mut |fam: &Family, handle: &Handle| {
                if let Some((raw_data, face)) =
                    load_handle_cached(&mut self.file_cache, handle, style)
                {
                    loaded = Some((fam.name.clone(), raw_data, face));
                    true
                } else {
                    false
                }
            },
        )?;
        let (resolved_family, raw_data, face) = loaded.or_else(|| {
            let fam_name = reg.family(&matched).name.clone();
            let handle = reg.handle(&matched)?;
            let (raw_data, face) = load_handle_cached(&mut self.file_cache, handle, style)?;
            Some((fam_name, raw_data, face))
        })?;
        Some(Found {
            family: resolved_family,
            raw_data,
            face,
        })
    }

    pub(super) fn resolve_substitute(
        &mut self,
        family: &str,
        style: FaceStyle,
        hint: StyleHint,
    ) -> Option<Found> {
        let request = request_from_style(style, false);
        let reg = self.linux.registry(&self.search_paths);
        let mut loaded: Option<(String, SharedFontData, SharedGlyphFace)> = None;
        let mut blacklist = Vec::new();
        let matched = reg.find_substitute(
            family,
            &request,
            hint,
            &mut blacklist,
            &mut |fam: &Family, handle: &Handle| {
                if let Some((raw_data, face)) =
                    load_handle_cached(&mut self.file_cache, handle, style)
                {
                    loaded = Some((fam.name.clone(), raw_data, face));
                    true
                } else {
                    false
                }
            },
        )?;
        let (resolved_family, raw_data, face) = loaded.or_else(|| {
            let fam_name = reg.family(&matched).name.clone();
            let handle = reg.handle(&matched)?;
            let (raw_data, face) = load_handle_cached(&mut self.file_cache, handle, style)?;
            Some((fam_name, raw_data, face))
        })?;
        Some(Found {
            family: resolved_family,
            raw_data,
            face,
        })
    }

    pub(super) fn store_resolved(&mut self, style_key: String, found: Found) -> SharedGlyphFace {
        self.linux
            .resolved_families
            .insert(style_key.clone(), found.family);
        self.cache
            .insert(style_key.clone(), Arc::clone(&found.face));
        self.raw_cache.insert(style_key, found.raw_data);
        found.face
    }

    pub(super) fn store_substitute(
        &mut self,
        style_key: String,
        own_key: String,
        mut found: Found,
    ) -> SharedGlyphFace {
        if let (Some(face), Some(raw)) = (
            self.cache.get(&own_key).cloned(),
            self.raw_cache.get(&own_key).cloned(),
        ) {
            found.face = face;
            found.raw_data = raw;
        } else {
            self.cache.insert(own_key.clone(), Arc::clone(&found.face));
            self.raw_cache.insert(own_key, found.raw_data.clone());
        }
        self.store_resolved(style_key, found)
    }

    pub(super) fn copy_resolved_family(&mut self, src_key: &str, dst_key: String) {
        if let Some(fam) = self.linux.resolved_families.get(src_key).cloned() {
            self.linux.resolved_families.insert(dst_key, fam);
        }
    }

    pub(super) fn find_and_load_font_file(
        &mut self,
        family_key: &str,
        style: FaceStyle,
    ) -> Option<(SharedFontData, SharedGlyphFace)> {
        self.resolve_registered(family_key, style)
            .map(|found| (found.raw_data, found.face))
    }

    pub(super) fn registry_families(&mut self) -> Vec<String> {
        let mut names: Vec<String> = self
            .linux
            .registry(&self.search_paths)
            .families()
            .iter()
            .map(|f| f.name.clone())
            .chain(self.application_faces.iter().map(|f| f.family.clone()))
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
    }

    pub(super) fn registry_has_family(&mut self, family: &str) -> bool {
        self.linux.registry(&self.search_paths).has_family(family)
    }

    pub(super) fn exact_family(
        &mut self,
        family: &str,
        style: FaceStyle,
    ) -> Option<SharedGlyphFace> {
        let key = style.cache_key(&family.to_ascii_lowercase(), StyleHint::AnyStyle);
        if let Some(face) = self.cache.get(&key) {
            return Some(Arc::clone(face));
        }
        if let Some(found) = self.resolve_registered(family, style) {
            return Some(self.store_resolved(key, found));
        }
        None
    }

    pub(super) fn primary_family(&self, font: &Font) -> String {
        let key = FaceStyle::of(font).cache_key(&font.family.to_ascii_lowercase(), font.style_hint);
        self.linux
            .resolved_families
            .get(&key)
            .cloned()
            .unwrap_or_else(|| font.family.clone())
    }

    pub(super) fn box_engine(&self) -> FontEngine {
        let face: SharedGlyphFace = Arc::new(BoxFace);
        FontEngine::new(face).with_raw_data(crate::text::box_face::shaping_font())
    }

    pub(super) fn fallback_engine_index(
        &mut self,
        engines: &mut Vec<FontEngine>,
        family: &str,
        style: FaceStyle,
        style_name: &str,
    ) -> Option<usize> {
        if !style_name.is_empty() {
            let base_req = request_from_style(style, false);
            let named_req = Request {
                style_name,
                ..base_req
            };
            let reg = self.linux.registry(&self.search_paths);
            if let Some(matched) = reg.find(family, "", &named_req, &[])
                && Some(&matched) != reg.find(family, "", &base_req, &[]).as_ref()
                && let Some(handle) = reg.handle(&matched).cloned()
                && let Some((raw, face)) = load_handle_cached(&mut self.file_cache, &handle, style)
            {
                if let Some(idx) = engines.iter().position(|e| Arc::ptr_eq(&e.face, &face)) {
                    return Some(idx);
                }
                let engine = FontEngine::new(face)
                    .with_face_index(handle.face_index())
                    .with_raw_data(raw);
                engines.push(engine);
                return Some(engines.len() - 1);
            }
        }
        let face = self.exact_family(family, style)?;
        if let Some(idx) = engines.iter().position(|e| Arc::ptr_eq(&e.face, &face)) {
            return Some(idx);
        }
        self.try_add_engine(engines, family, style, StyleHint::AnyStyle)
            .then(|| engines.len() - 1)
    }

    pub(super) fn item_font(
        &mut self,
        family: &str,
        font: &Font,
        script_key: &'static str,
        ch: char,
        style_name: &str,
        engines: &mut Vec<FontEngine>,
    ) -> Option<usize> {
        use unicode_script::Script;
        let style = FaceStyle::of(font);
        let hint = font.style_hint;
        let script = Script::from_short_name(script_key).unwrap_or(Script::Common);
        let needs_ot = matches!(
            script,
            Script::Syriac
                | Script::Thaana
                | Script::Devanagari
                | Script::Bengali
                | Script::Gurmukhi
                | Script::Gujarati
                | Script::Oriya
                | Script::Tamil
                | Script::Telugu
                | Script::Kannada
                | Script::Malayalam
                | Script::Sinhala
                | Script::Khmer
                | Script::Nko
        );
        let slant = slant_from_style(style);
        let fallbacks = self
            .linux
            .registry(&self.search_paths)
            .fallbacks_for_family(family, slant, hint, script_key);

        for fb_family in fallbacks {
            if !self
                .linux
                .registry(&self.search_paths)
                .fallback_may_have(&fb_family, ch)
            {
                continue;
            }
            let Some(idx) = self.fallback_engine_index(engines, &fb_family, style, style_name)
            else {
                continue;
            };
            if needs_ot
                && let Some(raw) = engines[idx].raw_data.as_ref()
                && !crate::text::shaping_plan::font_supports_open_type_script(
                    raw.as_slice(),
                    engines[idx].face_index,
                    script,
                )
            {
                continue;
            }
            let has_glyph = engines[idx].face.glyph_index(ch) != 0;
            let is_symbol = engines[idx].raw_data.as_ref().is_some_and(|raw| {
                OutlineFace::is_symbol_font(raw.as_slice(), engines[idx].face_index)
            });
            if has_glyph || is_symbol {
                return Some(idx);
            }
        }
        None
    }

    pub(super) fn append_script_fallback_engines(
        &mut self,
        engines: &mut Vec<FontEngine>,
        text: &str,
        font: &Font,
    ) {
        if engines.is_empty() || !is_fontconfig_available() {
            return;
        }
        let primary_family = self.primary_family(font);
        let primary = engines[0].clone();
        let primary_style_name = primary
            .raw_data
            .as_ref()
            .map(|raw| sfnt_style_name(raw.as_slice(), primary.face_index))
            .unwrap_or_default();
        let items = crate::text::shaping_plan::script_items(text);
        let emoji_flags = emoji_sequence_flags(text);

        let mut chains = ScriptChains::new();
        let mut seen_misses: std::collections::HashSet<(&'static str, char)> =
            std::collections::HashSet::new();
        let mut box_idx: Option<usize> = None;
        let mut position = 0usize;

        for (n, &(start, script)) in items.iter().enumerate() {
            let end = items.get(n + 1).map_or(text.len(), |next| next.0);
            for ch in text[start..end].chars() {
                let idx = position;
                position += 1;
                if matches!(ch, '\t' | '\n' | '\r')
                    || skips_fallback(ch)
                    || (primary.face.glyph_index(ch) != 0 && !emoji_flags[idx])
                {
                    continue;
                }
                let key = item_script_key(ch, script, emoji_flags[idx]);
                if !seen_misses.insert((key, ch)) {
                    continue;
                }
                let found_idx = if let Some(existing_idx) = engines
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, e)| e.face.glyph_index(ch) != 0)
                    .map(|(i, _)| i)
                {
                    Some(existing_idx)
                } else {
                    self.item_font(&primary_family, font, key, ch, &primary_style_name, engines)
                };

                let target_idx = match found_idx {
                    Some(i) => i,
                    None => match box_idx {
                        Some(i) => i,
                        None => {
                            let i = engines.len();
                            engines.push(self.box_engine());
                            box_idx = Some(i);
                            i
                        }
                    },
                };
                let chain = chains.entry(key).or_insert_with(|| vec![0]);
                if !chain.contains(&target_idx) {
                    chain.push(target_idx);
                }
            }
        }

        engines[0] = engines[0].clone().with_item_chains(chains);
    }

    pub(super) fn append_probe_fallback_engines(
        &mut self,
        engines: &mut Vec<FontEngine>,
        font: &Font,
    ) {
        self.append_script_fallback_engines(engines, FULL_CHAIN_PROBE, font);
    }
}
