// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;

impl FontDatabase {
    /// Resolves the primary font engine and its platform-aware fallback chain.
    ///
    /// Engines are ordered as:
    /// 1. Primary requested font (or in-memory font data from `font.font_data`)
    /// 2. CJK / multilingual script fallback fonts
    /// 3. Symbol and emoji fallback fonts
    ///
    /// On Linux, fallback selection is script-dependent via fontconfig; when no text is provided,
    /// representative probe characters per script are used (see
    /// [`resolve_font_engines_for_text`](Self::resolve_font_engines_for_text)).
    pub fn resolve_font_engines(&mut self, font: &Font) -> Vec<FontEngine> {
        let _t = crate::startup_trace::span_min(0.5, || {
            format!("resolve_font_engines({:?})", font.family)
        });
        let mut engines = self.resolve_primary_engine(font);
        #[cfg(all(unix, not(target_os = "macos")))]
        self.append_probe_fallback_engines(&mut engines, font);
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        self.append_fallback_engines(&mut engines, None, FaceStyle::of(font));
        engines
    }

    /// Resolves the primary font engine and only the fallback engines needed so every character
    /// in `text` has a glyph, returning a prefix of the full fallback chain.
    pub fn resolve_font_engines_for_text(&mut self, font: &Font, text: &str) -> Vec<FontEngine> {
        let _t = crate::startup_trace::span_min(0.5, || {
            format!("resolve_font_engines_for_text({:?})", font.family)
        });
        let mut engines = self.resolve_primary_engine(font);
        #[cfg(windows)]
        if self.append_script_fallback_engines(&mut engines, text, font) {
            return engines;
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        self.append_script_fallback_engines(&mut engines, text, font);
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        self.append_fallback_engines(&mut engines, Some(text), FaceStyle::of(font));
        engines
    }

    /// Resolves only the primary engine requested by `font` (empty if the family cannot be loaded).
    pub(super) fn resolve_primary_engine(&mut self, font: &Font) -> Vec<FontEngine> {
        let mut engines: Vec<FontEngine> = Vec::with_capacity(4);

        if let Some(shared) = &font.font_data
            && let Some(face) =
                self.memory_face(shared, face_hint_style(font.hinting_preference), 400, false)
        {
            engines.push(
                FontEngine::new(face)
                    .with_raw_data(shared.clone())
                    .with_face_index(0),
            );
        }

        if engines.is_empty() {
            self.try_add_engine(
                &mut engines,
                &font.family,
                FaceStyle::of(font),
                font.style_hint,
            );
        }
        engines
    }

    /// Returns a cached or newly parsed face for in-memory `shared` font data under `hint_style`,
    /// `weight`, and `italic`, retaining the face in `recent_memory_faces`.
    pub(super) fn memory_face(
        &mut self,
        shared: &SharedFontData,
        hint_style: HintStyle,
        weight: u16,
        italic: bool,
    ) -> Option<SharedGlyphFace> {
        self.memory_faces.retain(|(_, f)| f.strong_count() > 0);
        let key = memory_face_key(shared, hint_style, weight, italic);
        let cached = self
            .memory_faces
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, f)| f.upgrade());
        let face = match cached {
            Some(face) => Some(face),
            None => parse_face_for_request(shared, 0, hint_style, weight, italic)
                .ok()
                .inspect(|face| {
                    self.memory_faces.push((key, Arc::downgrade(face)));
                }),
        }?;
        self.recent_memory_faces.retain(|f| !Arc::ptr_eq(f, &face));
        if self.recent_memory_faces.len() >= RECENT_MEMORY_FACES {
            self.recent_memory_faces.remove(0);
        }
        self.recent_memory_faces.push(face.clone());
        Some(face)
    }

    /// Returns the primary [`SharedGlyphFace`] for `font` (from `font.font_data` or `font.family`).
    pub(super) fn primary_face(&mut self, font: &Font) -> Option<SharedGlyphFace> {
        if let Some(shared) = &font.font_data
            && let Some(face) =
                self.memory_face(shared, face_hint_style(font.hinting_preference), 400, false)
        {
            return Some(face);
        }
        self.load_font_styled(&font.family, FaceStyle::of(font), font.style_hint)
    }

    /// Appends platform fallback engines in priority order (CJK first, then emoji/symbols).
    /// When `needed_for` is `Some(text)`, stops early once all non-whitespace/non-skipped
    /// characters in `text` are covered by `engines` (and no emoji sequence requires a color font).
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    pub(super) fn append_fallback_engines(
        &mut self,
        engines: &mut Vec<FontEngine>,
        needed_for: Option<&str>,
        style: FaceStyle,
    ) {
        #[cfg(target_os = "windows")]
        const SLOTS: &[&[&str]] = &[
            &["Microsoft JhengHei", "Microsoft YaHei"],
            &["Segoe UI Emoji", "Segoe UI Symbol"],
        ];
        #[cfg(target_os = "macos")]
        const SLOTS: &[&[&str]] = &[
            &["PingFang TC", "PingFang SC", "Heiti TC"],
            &["Apple Color Emoji", "Apple Symbols"],
        ];

        for slot in SLOTS {
            if let Some(text) = needed_for {
                let covered = !engines.is_empty()
                    && !crate::text::glyph_layout::GlyphLayout::has_emoji_sequence(text)
                    && text.chars().all(|ch| {
                        matches!(ch, ' ' | '\t' | '\n' | '\r')
                            || crate::text::glyph_layout::skips_fallback(ch)
                            || engines.iter().any(|e| e.face.glyph_index(ch) != 0)
                    });
                if covered {
                    break;
                }
            }
            for family in *slot {
                if self.try_add_engine(engines, family, style, StyleHint::AnyStyle) {
                    break;
                }
            }
        }
    }

    /// Resolves per-script fallback engines on Windows via the DirectWrite catalog and attaches
    /// ordered [`ScriptChains`] to `engines[0]`.
    #[cfg(windows)]
    pub(super) fn append_script_fallback_engines(
        &mut self,
        engines: &mut Vec<FontEngine>,
        text: &str,
        font: &Font,
    ) -> bool {
        use crate::text::directwrite_catalog as dw;
        use crate::text::glyph_layout::{
            ScriptChains, emoji_sequence_flags, fallback_script_key, skips_fallback,
        };
        let Some(catalog) = dw::catalog() else {
            return false;
        };
        if engines.is_empty() {
            return false;
        }
        let style = FaceStyle::of(font);
        self.fallback_memo.for_generation(font_generation());
        let context = self.fallback_memo.context(catalog, font);
        let primary = engines[0].clone();
        let mut found: HashMap<&'static str, Vec<(usize, usize)>> = HashMap::new();
        let mut misses: HashSet<(&'static str, char)> = HashSet::new();
        let items = crate::text::shaping_plan::script_items(text);
        let emoji_flags = emoji_sequence_flags(text);
        let mut position = 0usize;
        for (n, &(start, script)) in items.iter().enumerate() {
            let end = items.get(n + 1).map_or(text.len(), |next| next.0);
            for ch in text[start..end].chars() {
                let index = position;
                position += 1;
                if matches!(ch, '\t' | '\n' | '\r')
                    || skips_fallback(ch)
                    || (primary.face.glyph_index(ch) != 0 && !emoji_flags[index])
                {
                    continue;
                }
                let key = fallback_script_key(ch, script, emoji_flags[index]);
                if !misses.insert((key, ch)) {
                    continue;
                }
                let list_key = fallback_list_key(
                    context.hint,
                    style.italic,
                    context.symbol_family,
                    key,
                    script,
                );
                let pick = self.fallback_pick(catalog, list_key, style, ch);
                for (at, (list_position, name)) in pick.covering.iter().enumerate() {
                    let Some(engine) = self.fallback_engine_index(engines, name, style) else {
                        continue;
                    };
                    if !(pick.has_glyph && at + 1 == pick.covering.len()) {
                        continue;
                    }
                    let chain = found.entry(key).or_default();
                    if !chain.iter().any(|&(_, i)| i == engine) {
                        chain.push((*list_position, engine));
                    }
                }
            }
        }
        let mut chains = ScriptChains::new();
        for (key, mut chain) in found {
            chain.sort_by_key(|&(position, _)| position);
            chains.insert(key, chain.into_iter().map(|(_, index)| index).collect());
        }
        engines[0] = engines[0].clone().with_script_chains(chains);
        true
    }

    /// Finds and memoizes the ordered families in `list_key` that cover `ch` up to the first
    /// loaded face with a non-zero glyph index for `ch`.
    #[cfg(windows)]
    pub(super) fn fallback_pick(
        &mut self,
        catalog: &crate::text::directwrite_catalog::Catalog,
        list_key: crate::text::directwrite_catalog::FallbackListKey,
        style: FaceStyle,
        ch: char,
    ) -> Arc<FallbackPick> {
        let key = FallbackPickKey {
            list: list_key,
            style,
            ch,
        };
        if let Some(pick) = self.fallback_memo.picks.get(&key) {
            return pick.clone();
        }
        let list = windows_fallback_families(catalog, list_key);
        let mut covering = Vec::new();
        let mut has_glyph = false;
        for (position, name) in list.iter(catalog).enumerate() {
            if !catalog.covers(name, style.weight, style.italic, ch) {
                continue;
            }
            let Some(face) = self.load_font_styled(name, style, StyleHint::AnyStyle) else {
                continue;
            };
            covering.push((position, Arc::<str>::from(name)));
            if face.glyph_index(ch) != 0 {
                has_glyph = true;
                break;
            }
        }
        let pick = Arc::new(FallbackPick {
            covering,
            has_glyph,
        });
        self.fallback_memo.insert_pick(key, pick.clone());
        pick
    }

    /// Returns the index in `engines` for `name`, loading and appending it if not already present.
    #[cfg(windows)]
    pub(super) fn fallback_engine_index(
        &mut self,
        engines: &mut Vec<FontEngine>,
        name: &str,
        style: FaceStyle,
    ) -> Option<usize> {
        let face = self.load_font_styled(name, style, StyleHint::AnyStyle)?;
        if let Some(index) = engines.iter().position(|e| Arc::ptr_eq(&e.face, &face)) {
            return Some(index);
        }
        self.try_add_engine(engines, name, style, StyleHint::AnyStyle)
            .then(|| engines.len() - 1)
    }

    /// Loads `fam` with `style` and `hint` and appends its [`FontEngine`] to `engines` if not
    /// already present, reusing cached engine instances to preserve glyph caches across calls.
    pub(super) fn try_add_engine(
        &mut self,
        engines: &mut Vec<FontEngine>,
        fam: &str,
        style: FaceStyle,
        hint: StyleHint,
    ) -> bool {
        let Some(font_face) = self.load_font_styled(fam, style, hint) else {
            return false;
        };
        if engines.iter().any(|e| Arc::ptr_eq(&e.face, &font_face)) {
            return false;
        }
        let engine_key = style.cache_key(fam, hint);
        if let Some(engine) = self
            .engines
            .get(&engine_key)
            .filter(|e| Arc::ptr_eq(&e.face, &font_face))
        {
            engines.push(engine.clone());
            return true;
        }
        let raw_data = self.get_raw_font_data_styled(fam, style, hint);
        let face_index = font_face.face_index();
        let mut engine = FontEngine::new(font_face).with_face_index(face_index);
        if let Some(raw) = raw_data {
            engine = engine.with_raw_data(raw);
        }
        self.engines.insert(engine_key, engine.clone());
        engines.push(engine);
        true
    }
}
