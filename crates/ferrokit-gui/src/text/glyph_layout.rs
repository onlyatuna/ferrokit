// SPDX-License-Identifier: MIT OR Apache-2.0
//! Glyph shaping, font-run partitioning, glyph bitmap caching, and layout metrics.

use crate::text::color_glyph;
use crate::text::font::{Font, FontTag, SharedFontData};
use crate::text::font_database;
use crate::text::glyph_face::{GlyphMetrics, SharedGlyphFace};
use crate::text::shaping_plan::{self, KernSource};
use rustybuzz::ttf_parser::{Tag, kern as ttf_kern};
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use unicode_script::{Script, UnicodeScript};
use unicode_segmentation::UnicodeSegmentation;

const MONO_GLYPH_CACHE_LIMIT: usize = 4096;
const COLOR_GLYPH_CACHE_LIMIT: usize = 1024;
const SHAPING_FACE_CACHE_LIMIT: usize = 64;

thread_local! {
    static SHAPING_FACE_PARSES: Cell<usize> = const { Cell::new(0) };
}

/// Returns the number of times a `ShapingFace` has been parsed on the current thread.
#[doc(hidden)]
pub fn shaping_face_parse_count() -> usize {
    SHAPING_FACE_PARSES.with(Cell::get)
}

/// Slab-backed O(1) least-recently-used cache with fixed capacity.
struct LruNode<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
}

struct LruCache<K, V> {
    nodes: Vec<LruNode<K, V>>,
    index: HashMap<K, usize>,
    head: Option<usize>,
    tail: Option<usize>,
    limit: usize,
}

impl<K: Eq + Hash + Clone, V> LruCache<K, V> {
    fn new(limit: usize) -> Self {
        Self {
            nodes: Vec::new(),
            index: HashMap::new(),
            head: None,
            tail: None,
            limit,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn len(&self) -> usize {
        self.nodes.len()
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let idx = *self.index.get(key)?;
        self.move_to_front(idx);
        Some(&self.nodes[idx].value)
    }

    fn insert(&mut self, key: K, value: V) {
        if self.limit == 0 {
            return;
        }
        if let Some(&idx) = self.index.get(&key) {
            self.nodes[idx].value = value;
            self.move_to_front(idx);
            return;
        }
        if self.nodes.len() < self.limit {
            let idx = self.nodes.len();
            self.index.insert(key.clone(), idx);
            self.nodes.push(LruNode {
                key,
                value,
                prev: None,
                next: None,
            });
            self.link_front(idx);
            return;
        }
        if let Some(evict_idx) = self.tail {
            self.index.remove(&self.nodes[evict_idx].key);
            self.unlink(evict_idx);
            self.nodes[evict_idx].key = key.clone();
            self.nodes[evict_idx].value = value;
            self.index.insert(key, evict_idx);
            self.link_front(evict_idx);
        }
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.unlink(idx);
        self.link_front(idx);
    }

    fn unlink(&mut self, idx: usize) {
        let prev = self.nodes[idx].prev.take();
        let next = self.nodes[idx].next.take();
        match prev {
            Some(p) => self.nodes[p].next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.nodes[n].prev = prev,
            None => self.tail = prev,
        }
    }

    fn link_front(&mut self, idx: usize) {
        self.nodes[idx].prev = None;
        self.nodes[idx].next = self.head;
        match self.head {
            Some(h) => self.nodes[h].prev = Some(idx),
            None => self.tail = Some(idx),
        }
        self.head = Some(idx);
    }
}

/// A single positioned glyph produced by text shaping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionedGlyph {
    pub glyph_id: u16,
    pub font_index: u8,
    pub x: f32,
    pub y: f32,
    pub cluster: usize,
    pub advance: f32,
}

/// Cached HarfBuzz shaping face paired with its backing font bytes.
pub struct ShapingFace {
    // Field order is load-bearing for drop safety: `face` borrows the bytes
    // owned by `_data`, so `face` MUST be declared first to drop before `_data`.
    face: rustybuzz::Face<'static>,
    _data: SharedFontData,
}

impl ShapingFace {
    /// Parses a HarfBuzz shaping face from shared font bytes at `face_index` and `ppem`.
    pub(crate) fn new(data: SharedFontData, face_index: u32, ppem: u16) -> Option<Self> {
        SHAPING_FACE_PARSES.with(|count| count.set(count.get().saturating_add(1)));
        let bytes: &[u8] = data.as_ref();
        // SAFETY:
        // 1. `SharedFontData` is an `Arc`-backed shared buffer whose heap allocation
        //    remains at a stable address even if `ShapingFace` is moved.
        // 2. `face` is declared before `_data`, so Rust's deterministic field drop
        //    order guarantees `face` is dropped before `_data` releases the bytes.
        // 3. `face()` only exposes `&rustybuzz::Face<'_>` tied to `&self`, never `'static`.
        let static_bytes: &'static [u8] =
            unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) };
        let mut face = rustybuzz::Face::from_slice(static_bytes, face_index)?;
        face.set_pixels_per_em(Some((ppem, ppem)));
        Some(Self { face, _data: data })
    }

    /// Returns a borrow of the underlying `rustybuzz::Face` tied to `self`.
    pub fn face(&self) -> &rustybuzz::Face<'_> {
        &self.face
    }
}

/// Returns `true` if `c` has the Unicode 16 `Emoji_Presentation` property.
pub(crate) fn is_emoji_presentation(c: char) -> bool {
    matches!(
        c as u32,
        0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F1E6..=0x1F1FF
            | 0x1F201
            | 0x1F21A
            | 0x1F22F
            | 0x1F232..=0x1F236
            | 0x1F238..=0x1F23A
            | 0x1F250..=0x1F251
            | 0x1F300..=0x1F320
            | 0x1F32D..=0x1F335
            | 0x1F337..=0x1F37C
            | 0x1F37E..=0x1F393
            | 0x1F3A0..=0x1F3CA
            | 0x1F3CF..=0x1F3D3
            | 0x1F3E0..=0x1F3F0
            | 0x1F3F4
            | 0x1F3F8..=0x1F43E
            | 0x1F440
            | 0x1F442..=0x1F4FC
            | 0x1F4FF..=0x1F53D
            | 0x1F54B..=0x1F54E
            | 0x1F550..=0x1F567
            | 0x1F57A
            | 0x1F595..=0x1F596
            | 0x1F5A4
            | 0x1F5FB..=0x1F64F
            | 0x1F680..=0x1F6C5
            | 0x1F6CC
            | 0x1F6D0..=0x1F6D2
            | 0x1F6D5..=0x1F6D8
            | 0x1F6DC..=0x1F6DF
            | 0x1F6EB..=0x1F6EC
            | 0x1F6F4..=0x1F6FC
            | 0x1F7E0..=0x1F7EB
            | 0x1F7F0
            | 0x1F90C..=0x1F93A
            | 0x1F93C..=0x1F945
            | 0x1F947..=0x1F9FF
            | 0x1FA70..=0x1FA7C
            | 0x1FA80..=0x1FA8A
            | 0x1FA8E..=0x1FAC6
            | 0x1FAC8
            | 0x1FACD..=0x1FADC
            | 0x1FADF..=0x1FAEA
            | 0x1FAEF..=0x1FAF8
    )
}

fn is_pictographic(c: char) -> bool {
    is_emoji_presentation(c)
        || matches!(
            c as u32,
            0x00A9
                | 0x00AE
                | 0x203C
                | 0x2049
                | 0x2122
                | 0x2139
                | 0x2194..=0x2199
                | 0x21A9..=0x21AA
                | 0x2328
                | 0x23CF
                | 0x23ED..=0x23EF
                | 0x23F1..=0x23F2
                | 0x23F8..=0x23FA
                | 0x24C2
                | 0x25AA..=0x25AB
                | 0x25B6
                | 0x25C0
                | 0x25FB..=0x25FC
                | 0x2600..=0x27BF
                | 0x2934..=0x2935
                | 0x2B05..=0x2B07
                | 0x3030
                | 0x303D
                | 0x3297
                | 0x3299
                | 0x1F000..=0x1FAFF
        )
}

fn is_emoji_base(c: char) -> bool {
    is_pictographic(c) || matches!(c, '0'..='9' | '#' | '*')
}

pub type ScriptChains = HashMap<&'static str, Vec<usize>>;

/// Returns the fallback script key for `ch` (`"Emoji"` when in an emoji sequence or emoji presentation).
pub(crate) fn fallback_script_key(ch: char, script: Script, in_sequence: bool) -> &'static str {
    if in_sequence || is_emoji_presentation(ch) {
        "Emoji"
    } else {
        script.short_name()
    }
}

/// Returns the script item key for `ch`, collapsing `"Latn"`, `"Zinh"`, and `"Zzzz"` to `"Zyyy"`.
pub(crate) fn item_script_key(ch: char, script: Script, in_sequence: bool) -> &'static str {
    let key = fallback_script_key(ch, script, in_sequence);
    match key {
        "Latn" | "Zinh" | "Zzzz" => "Zyyy",
        _ => key,
    }
}

/// Returns a per-character flag indicating whether each character belongs to a multi-char emoji sequence.
pub(crate) fn emoji_sequence_flags(text: &str) -> Vec<bool> {
    let mut flags = Vec::with_capacity(text.chars().count());
    for cluster in text.graphemes(true) {
        let count = cluster.chars().count();
        let in_seq = count > 1 && GlyphLayout::has_emoji_sequence(cluster);
        flags.extend(std::iter::repeat_n(in_seq, count));
    }
    flags
}

type MonoCache = LruCache<(u16, u32, u32, i32), (GlyphMetrics, Arc<[u8]>)>;
type LcdCache = LruCache<(u16, u32, u32, i32), Option<(GlyphMetrics, Arc<[u8]>)>>;
type ColorCache = LruCache<(u16, u32), Option<(GlyphMetrics, Arc<tiny_skia::Pixmap>)>>;

/// Font face wrapper with per-engine glyph bitmap caches, shaping face cache, and fallback chains.
#[derive(Clone)]
pub struct FontEngine {
    pub face: SharedGlyphFace,
    pub raw_data: Option<SharedFontData>,
    pub face_index: u32,
    color_cache: Arc<Mutex<ColorCache>>,
    mono_cache: Arc<Mutex<MonoCache>>,
    lcd_cache: Arc<Mutex<LcdCache>>,
    shaping_faces: Arc<Mutex<HashMap<u16, Option<Arc<ShapingFace>>>>>,
    has_color_table: Arc<Mutex<Option<bool>>>,
    script_chains: Option<Arc<ScriptChains>>,
    item_chains: Option<Arc<ScriptChains>>,
}

impl FontEngine {
    /// Creates a new `FontEngine` wrapping `face` with empty glyph and shaping caches.
    pub fn new(face: SharedGlyphFace) -> Self {
        Self {
            face,
            raw_data: None,
            face_index: 0,
            color_cache: Arc::new(Mutex::new(LruCache::new(COLOR_GLYPH_CACHE_LIMIT))),
            mono_cache: Arc::new(Mutex::new(LruCache::new(MONO_GLYPH_CACHE_LIMIT))),
            lcd_cache: Arc::new(Mutex::new(LruCache::new(MONO_GLYPH_CACHE_LIMIT))),
            shaping_faces: Arc::new(Mutex::new(HashMap::new())),
            has_color_table: Arc::new(Mutex::new(None)),
            script_chains: None,
            item_chains: None,
        }
    }

    /// Attaches raw font bytes and resets cached shaping faces and color-table status.
    pub fn with_raw_data(mut self, raw_data: impl Into<SharedFontData>) -> Self {
        self.raw_data = Some(raw_data.into());
        self.shaping_faces = Arc::new(Mutex::new(HashMap::new()));
        self.has_color_table = Arc::new(Mutex::new(None));
        self
    }

    /// Returns a cached `ShapingFace` for `ppem`, parsing from `raw_data` on cache miss.
    pub fn shaping_face(&self, ppem: u16) -> Option<Arc<ShapingFace>> {
        {
            let cache = self.shaping_faces.lock().unwrap();
            if let Some(entry) = cache.get(&ppem) {
                return entry.clone();
            }
        }
        let raw = self.raw_data.as_ref()?;
        let parsed = ShapingFace::new(raw.clone(), self.face_index, ppem).map(Arc::new);
        let mut cache = self.shaping_faces.lock().unwrap();
        if cache.len() >= SHAPING_FACE_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(ppem, parsed.clone());
        parsed
    }

    /// Sets the font collection `face_index` and resets cached shaping faces and color-table status.
    pub fn with_face_index(mut self, face_index: u32) -> Self {
        self.face_index = face_index;
        self.shaping_faces = Arc::new(Mutex::new(HashMap::new()));
        self.has_color_table = Arc::new(Mutex::new(None));
        self
    }

    /// Attaches per-script fallback chains for run partitioning.
    pub fn with_script_chains(mut self, chains: ScriptChains) -> Self {
        self.script_chains = Some(Arc::new(chains));
        self
    }

    /// Attaches per-item script fallback chains for run partitioning.
    pub fn with_item_chains(mut self, chains: ScriptChains) -> Self {
        self.item_chains = Some(Arc::new(chains));
        self
    }

    #[cfg(all(test, windows))]
    pub(crate) fn script_chains(&self) -> Option<&ScriptChains> {
        self.script_chains.as_deref()
    }

    /// Returns `true` if `glyph_id` has a color representation in this font.
    pub fn is_color_glyph(&self, glyph_id: u16) -> bool {
        let mut guard = self.has_color_table.lock().unwrap();
        let has_color = *guard.get_or_insert_with(|| {
            self.raw_data
                .as_ref()
                .is_some_and(|data| color_glyph::has_colr_table(data.as_ref(), self.face_index))
        });
        drop(guard);
        if !has_color {
            return false;
        }
        self.rasterize_color_glyph(glyph_id, 16.0).is_some()
    }

    /// Rasterizes a color glyph at `px_size`, caching the result by `(glyph_id, fixed_px_size)`.
    pub fn rasterize_color_glyph(
        &self,
        glyph_id: u16,
        px_size: f32,
    ) -> Option<(GlyphMetrics, Arc<tiny_skia::Pixmap>)> {
        let key = (glyph_id, (px_size * 64.0).round() as u32);
        {
            let mut cache = self.color_cache.lock().unwrap();
            if let Some(hit) = cache.get(&key) {
                return hit.clone();
            }
        }
        let data = self.raw_data.as_ref()?;
        let rendered = color_glyph::rasterize_color_glyph(
            data.as_ref(),
            self.face_index,
            glyph_id,
            &*self.face,
            px_size,
        )
        .map(|(metrics, pixmap)| (metrics, Arc::new(pixmap)));
        let mut cache = self.color_cache.lock().unwrap();
        cache.insert(key, rendered.clone());
        rendered
    }

    /// Rasterizes a grayscale glyph at integer pixel origin.
    pub fn rasterize_glyph(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
    ) -> (GlyphMetrics, Arc<[u8]>) {
        self.rasterize_glyph_inner(glyph_id, size, scale, 0)
    }

    /// Returns `true` if the underlying font backend supports horizontal subpixel glyph positioning.
    pub fn supports_horizontal_subpixel_positions(&self) -> bool {
        self.face.supports_horizontal_subpixel_positions()
    }

    /// Rasterizes a grayscale glyph at horizontal position `x` (in 26.6 fixed-point or pixel units).
    pub fn rasterize_glyph_at(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        x: i64,
    ) -> (GlyphMetrics, Arc<[u8]>) {
        if self.supports_horizontal_subpixel_positions() {
            let subpixel = self.face.subpixel_position(glyph_id, size, scale, x);
            self.rasterize_glyph_inner(glyph_id, size, scale, subpixel)
        } else {
            self.rasterize_glyph(glyph_id, size, scale)
        }
    }

    /// Rasterizes an LCD subpixel-antialiased glyph at integer pixel origin.
    pub fn rasterize_lcd_glyph(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
    ) -> Option<(GlyphMetrics, Arc<[u8]>)> {
        self.rasterize_lcd_glyph_inner(glyph_id, size, scale, 0)
    }

    /// Rasterizes an LCD subpixel-antialiased glyph at horizontal position `x`.
    pub fn rasterize_lcd_glyph_at(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        x: i64,
    ) -> Option<(GlyphMetrics, Arc<[u8]>)> {
        if self.supports_horizontal_subpixel_positions() {
            let subpixel = self.face.subpixel_position(glyph_id, size, scale, x);
            self.rasterize_lcd_glyph_inner(glyph_id, size, scale, subpixel)
        } else {
            self.rasterize_lcd_glyph(glyph_id, size, scale)
        }
    }

    fn rasterize_glyph_inner(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        subpixel: i32,
    ) -> (GlyphMetrics, Arc<[u8]>) {
        let key = (glyph_id, size.to_bits(), scale.to_bits(), subpixel);
        {
            let mut cache = self.mono_cache.lock().unwrap();
            if let Some(hit) = cache.get(&key) {
                return hit.clone();
            }
        }
        let (metrics, bitmap) = self
            .face
            .rasterize_subpixel(glyph_id, size, scale, subpixel);
        let result = (metrics, Arc::<[u8]>::from(bitmap));
        let mut cache = self.mono_cache.lock().unwrap();
        cache.insert(key, result.clone());
        result
    }

    fn rasterize_lcd_glyph_inner(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        subpixel: i32,
    ) -> Option<(GlyphMetrics, Arc<[u8]>)> {
        let key = (glyph_id, size.to_bits(), scale.to_bits(), subpixel);
        {
            let mut cache = self.lcd_cache.lock().unwrap();
            if let Some(hit) = cache.get(&key) {
                return hit.clone();
            }
        }
        let rendered = self
            .face
            .rasterize_lcd_subpixel(glyph_id, size, scale, subpixel)
            .map(|(metrics, bitmap)| (metrics, Arc::<[u8]>::from(bitmap)));
        let mut cache = self.lcd_cache.lock().unwrap();
        cache.insert(key, rendered.clone());
        rendered
    }
}

impl From<SharedGlyphFace> for FontEngine {
    fn from(face: SharedGlyphFace) -> Self {
        Self::new(face)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontRun<'a> {
    pub text: &'a str,
    pub engine_index: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GlyphLayout {
    pub glyphs: Vec<PositionedGlyph>,
    pub width: f32,
}

/// Returns `true` if `c` should remain on the current/primary font rather than triggering fallback.
pub(crate) fn skips_fallback(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{fe00}'..='\u{fe0f}')
}

/// Returns `true` if `c` is a default-ignorable zero-width formatting character.
pub(crate) fn is_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
    )
}

fn letter_spacing_26_6(spacing: f32) -> f32 {
    ((f64::from(spacing) * 64.0) as i32) as f32 / 64.0
}

fn font_multiplier(size: f32, upem: i32) -> i64 {
    if upem <= 0 {
        0
    } else {
        (((f64::from(size) * 64.0) as i64) << 16) / i64::from(upem)
    }
}

fn scale_font_units(units: i64, mult: i64) -> i64 {
    (units * mult + 32768) >> 16
}

#[cfg(any(target_os = "macos", test))]
fn hb_trak_value(sizes: &[f32], values: &[i16], ptem: f32) -> f32 {
    let n = sizes.len().min(values.len());
    if n == 0 {
        return 0.0;
    }
    if n == 1 {
        return f32::from(values[0]);
    }
    for i in 0..(n - 1) {
        let (mut s0, mut v0) = (sizes[i], f32::from(values[i]));
        let (mut s1, mut v1) = (sizes[i + 1], f32::from(values[i + 1]));
        if s0 > s1 {
            std::mem::swap(&mut s0, &mut s1);
            std::mem::swap(&mut v0, &mut v1);
        }
        if ptem >= s0 && ptem <= s1 {
            if (s1 - s0).abs() < f32::EPSILON {
                return v0;
            }
            return v0 + (v1 - v0) * ((ptem - s0) / (s1 - s0));
        }
    }
    if ptem <= sizes[0] {
        f32::from(values[0])
    } else {
        f32::from(values[n - 1])
    }
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn hb_tracking_units(data: &rustybuzz::ttf_parser::trak::TrackData<'_>, ptem: f32) -> f32 {
    let sizes: Vec<f32> = data.sizes.into_iter().map(|s| s.0).collect();
    if sizes.is_empty() || data.tracks.is_empty() {
        return 0.0;
    }
    let tracks: Vec<_> = data.tracks.into_iter().collect();
    for pair in tracks.windows(2) {
        let t0 = pair[0].value;
        let t1 = pair[1].value;
        if (t0 - 0.0).abs() < f32::EPSILON {
            let vals: Vec<i16> = pair[0].values.into_iter().collect();
            return hb_trak_value(&sizes, &vals, ptem);
        }
        if (t1 - 0.0).abs() < f32::EPSILON {
            let vals: Vec<i16> = pair[1].values.into_iter().collect();
            return hb_trak_value(&sizes, &vals, ptem);
        }
        if (t0 < 0.0 && t1 > 0.0) || (t0 > 0.0 && t1 < 0.0) {
            let v0_list: Vec<i16> = pair[0].values.into_iter().collect();
            let v1_list: Vec<i16> = pair[1].values.into_iter().collect();
            let v0 = hb_trak_value(&sizes, &v0_list, ptem);
            let v1 = hb_trak_value(&sizes, &v1_list, ptem);
            let frac = (0.0 - t0) / (t1 - t0);
            return v0 + (v1 - v0) * frac;
        }
    }
    if tracks.len() == 1 && tracks[0].value.abs() < f32::EPSILON {
        let vals: Vec<i16> = tracks[0].values.into_iter().collect();
        return hb_trak_value(&sizes, &vals, ptem);
    }
    0.0
}

#[cfg(any(target_os = "macos", test))]
fn hb_scale_tracking(units: f32, size: f32, upem: i32) -> i64 {
    if upem <= 0 {
        return 0;
    }
    let x_scale = (f64::from(size) * 64.0) as i32;
    let multiplier = x_scale as f32 / upem as f32;
    (units * multiplier + 0.5).floor() as i64
}

#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn hb_tracking(face: &rustybuzz::Face<'_>, ptem: f32, size: f32) -> i64 {
    let upem = face.units_per_em();
    if upem <= 0 {
        return 0;
    }
    let has_stat = face
        .raw_face()
        .table(Tag::from_bytes(b"STAT"))
        .is_some_and(|t| t.len() >= 4 && t[..4] != [0, 0, 0, 0]);
    if !has_stat {
        return 0;
    }
    let Some(trak) = face.tables().trak else {
        return 0;
    };
    let ptem = if ptem > 0.0 { ptem } else { 12.0 };
    let units = hb_tracking_units(&trak.horizontal, ptem);
    hb_scale_tracking(units, size, upem)
}

#[cfg(target_os = "macos")]
fn layout_tracking(face: &rustybuzz::Face<'_>, size: f32) -> i64 {
    hb_tracking(face, size, size)
}

#[cfg(not(target_os = "macos"))]
fn layout_tracking(_face: &rustybuzz::Face<'_>, _size: f32) -> i64 {
    0
}

#[cfg(windows)]
fn system_shaping_language() -> Option<rustybuzz::Language> {
    crate::text::directwrite_catalog::system_language()
}

#[cfg(not(windows))]
fn system_shaping_language() -> Option<rustybuzz::Language> {
    None
}

fn script_item_ranges(
    paragraph: &str,
    range: std::ops::Range<usize>,
) -> Vec<(std::ops::Range<usize>, Script)> {
    let items = shaping_plan::script_items_in(paragraph, range.clone());
    let len = range.len();
    items
        .iter()
        .enumerate()
        .map(|(i, &(start, script))| {
            let end = items.get(i + 1).map_or(len, |&(next, _)| next.min(len));
            (range.start + start..range.start + end, script)
        })
        .collect()
}

#[cfg(windows)]
fn split_runs_for_shaping<'a>(
    paragraph: &'a str,
    range: std::ops::Range<usize>,
    runs: Vec<FontRun<'a>>,
) -> Vec<(FontRun<'a>, usize, Option<Script>)> {
    let items = script_item_ranges(paragraph, range.clone());
    if items.is_empty() {
        return runs
            .into_iter()
            .scan(0usize, |offset, run| {
                let start = *offset;
                *offset += run.text.len();
                Some((run, start, None))
            })
            .collect();
    }
    let mut out = Vec::new();
    let mut run_rel_start = 0usize;
    for run in runs {
        let run_abs_start = range.start + run_rel_start;
        let run_abs_end = run_abs_start + run.text.len();
        let mut cursor = run_abs_start;
        for (item_range, script) in &items {
            let ov_start = cursor.max(item_range.start);
            let ov_end = run_abs_end.min(item_range.end);
            if ov_start < ov_end {
                let slice_start = ov_start - run_abs_start;
                let slice_end = ov_end - run_abs_start;
                out.push((
                    FontRun {
                        text: &run.text[slice_start..slice_end],
                        engine_index: run.engine_index,
                    },
                    ov_start - range.start,
                    Some(*script),
                ));
                cursor = ov_end;
            }
        }
        if cursor < run_abs_end {
            let slice_start = cursor - run_abs_start;
            out.push((
                FontRun {
                    text: &run.text[slice_start..],
                    engine_index: run.engine_index,
                },
                cursor - range.start,
                None,
            ));
        }
        run_rel_start += run.text.len();
    }
    out
}

#[cfg(not(windows))]
fn split_runs_for_shaping<'a>(
    _paragraph: &'a str,
    _range: std::ops::Range<usize>,
    runs: Vec<FontRun<'a>>,
) -> Vec<(FontRun<'a>, usize, Option<Script>)> {
    runs.into_iter()
        .scan(0usize, |offset, run| {
            let start = *offset;
            *offset += run.text.len();
            Some((run, start, None))
        })
        .collect()
}

struct KernPlan<'a> {
    shaper: bool,
    subtables: Vec<ttf_kern::Subtable<'a>>,
}

fn legacy_kern_table<'a>(face: &'a rustybuzz::Face<'a>) -> KernPlan<'a> {
    let tables = face.tables();
    let kern_tag = Tag::from_bytes(b"kern");
    let has_gpos_kern = tables
        .gpos
        .is_some_and(|gpos| gpos.features.into_iter().any(|f| f.tag == kern_tag));
    if tables.kerx.is_some() || has_gpos_kern {
        return KernPlan {
            shaper: true,
            subtables: Vec::new(),
        };
    }
    let subtables = kern_table_subtables(face);
    KernPlan {
        shaper: subtables.is_empty(),
        subtables,
    }
}

fn kern_table_subtables<'a>(face: &'a rustybuzz::Face<'a>) -> Vec<ttf_kern::Subtable<'a>> {
    let Some(kern) = face.tables().kern else {
        return Vec::new();
    };
    let mut subtables = Vec::new();
    for sub in kern.subtables {
        if sub.variable || !sub.horizontal {
            continue;
        }
        if sub.has_cross_stream || sub.has_state_machine {
            return Vec::new();
        }
        subtables.push(sub);
    }
    subtables
}

fn kern_plan<'a>(
    face: &'a rustybuzz::Face<'a>,
    script: Option<Script>,
    backward: bool,
) -> KernPlan<'a> {
    let Some(script) = script else {
        return legacy_kern_table(face);
    };
    if backward {
        return KernPlan {
            shaper: true,
            subtables: Vec::new(),
        };
    }
    match shaping_plan::kern_source(face, script) {
        KernSource::Shaper => KernPlan {
            shaper: true,
            subtables: Vec::new(),
        },
        KernSource::KernTable => KernPlan {
            shaper: false,
            subtables: kern_table_subtables(face),
        },
        KernSource::Nothing => KernPlan {
            shaper: false,
            subtables: Vec::new(),
        },
    }
}

fn user_features(font: &Font) -> Vec<rustybuzz::Feature> {
    font.features()
        .iter()
        .map(|(tag, val)| {
            rustybuzz::Feature::new(
                rustybuzz::ttf_parser::Tag::from_bytes(&tag.to_bytes()),
                *val,
                ..,
            )
        })
        .collect()
}

fn shaping_features(font: &Font, kern_by_hand: bool) -> Vec<rustybuzz::Feature> {
    let mut features = user_features(font);
    let kern_tag = Tag::from_bytes(b"kern");
    let liga_tag = Tag::from_bytes(b"liga");
    let clig_tag = Tag::from_bytes(b"clig");

    let mut has_kern = false;
    let mut has_liga = false;
    let mut has_clig = false;
    for feat in &mut features {
        if feat.tag == kern_tag {
            has_kern = true;
            if kern_by_hand && feat.value != 0 {
                feat.value = 0;
            }
        } else if feat.tag == liga_tag {
            has_liga = true;
        } else if feat.tag == clig_tag {
            has_clig = true;
        }
    }

    if !has_kern {
        let val = if kern_by_hand || !font.kerning_enabled() {
            0
        } else {
            1
        };
        features.push(rustybuzz::Feature::new(kern_tag, val, ..));
    }

    if font.letter_spacing != 0.0 {
        if !has_liga {
            features.push(rustybuzz::Feature::new(liga_tag, 0, ..));
        }
        if !has_clig {
            features.push(rustybuzz::Feature::new(clig_tag, 0, ..));
        }
    }

    features
}

fn ignorable_glyphs(
    run_text: &str,
    infos: &[rustybuzz::GlyphInfo],
    hidden_glyph: u16,
) -> Vec<bool> {
    let mut result = vec![false; infos.len()];
    for (i, info) in infos.iter().enumerate() {
        let start = info.cluster as usize;
        if let Some(ch) = run_text.get(start..).and_then(|s| s.chars().next())
            && is_zero_width(ch)
        {
            result[i] = true;
            continue;
        }
        if i > 0 && infos[i - 1].cluster == info.cluster && info.glyph_id as u16 == hidden_glyph {
            let end = infos
                .iter()
                .filter(|other| other.cluster > info.cluster)
                .map(|other| other.cluster as usize)
                .min()
                .unwrap_or(run_text.len());
            if let Some(slice) = run_text.get(start..end)
                && slice.chars().skip(1).any(is_zero_width)
            {
                result[i] = true;
            }
        }
    }
    result
}

fn is_gdef_mark(face: &rustybuzz::Face<'_>, glyph_id: u16) -> bool {
    face.tables().gdef.is_some_and(|gdef| {
        gdef.glyph_class(rustybuzz::ttf_parser::GlyphId(glyph_id))
            == Some(rustybuzz::ttf_parser::gdef::GlyphClass::Mark)
    })
}

fn round_26_6_to_whole(v: i64) -> i64 {
    (v + 32) & -64
}

fn keep_emoji_sequences_in_one_font(
    text: &str,
    engines: &[FontEngine],
    char_engines: &mut [(usize, usize, usize)],
) {
    if engines.len() < 2 || !GlyphLayout::has_emoji_sequence(text) {
        return;
    }
    for (cluster_start, cluster) in text.grapheme_indices(true) {
        if cluster.chars().count() <= 1 || !GlyphLayout::has_emoji_sequence(cluster) {
            continue;
        }
        let cluster_end = cluster_start + cluster.len();
        let chosen = (1..engines.len()).find(|&idx| {
            let face = &engines[idx].face;
            if face.glyph_index('\u{1F600}') == 0 {
                return false;
            }
            cluster
                .chars()
                .filter(|&c| !matches!(c, '\u{200d}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0020}'..='\u{e007f}'))
                .all(|c| face.glyph_index(c) != 0)
        });
        if let Some(engine_idx) = chosen {
            for entry in char_engines.iter_mut() {
                if entry.0 >= cluster_start && entry.0 < cluster_end {
                    entry.2 = engine_idx;
                }
            }
        }
    }
}

fn partition_piece<'a>(
    paragraph: &'a str,
    range: std::ops::Range<usize>,
    engines: &[FontEngine],
) -> Vec<FontRun<'a>> {
    let text = &paragraph[range.clone()];
    if text.is_empty() || engines.is_empty() {
        return Vec::new();
    }
    let primary = &engines[0];
    let item_chains = primary.item_chains.as_deref();
    let script_chains = primary.script_chains.as_deref();
    let seq_flags = emoji_sequence_flags(text);
    let script_items = if item_chains.is_some() || script_chains.is_some() {
        script_item_ranges(paragraph, range.clone())
    } else {
        Vec::new()
    };

    let mut char_engines: Vec<(usize, usize, usize)> = Vec::with_capacity(text.chars().count());
    let mut last_fallback_idx: usize = 0;
    let mut item_fallback: Option<usize> = None;
    let mut item_cursor = 0usize;

    for (char_idx, (byte_off, ch)) in text.char_indices().enumerate() {
        let abs_off = range.start + byte_off;
        while item_cursor < script_items.len() && script_items[item_cursor].0.end <= abs_off {
            item_cursor += 1;
        }
        let item_script = script_items
            .get(item_cursor)
            .filter(|(r, _)| r.contains(&abs_off))
            .map(|&(_, s)| s)
            .unwrap_or_else(|| ch.script());

        let previous_fallback = if item_chains.is_some() {
            item_fallback
        } else {
            char_engines
                .last()
                .map(|&(_, _, idx)| idx)
                .filter(|&idx| idx > 0)
        };
        if matches!(ch, '\u{200d}' | '\u{200c}')
            && let Some(fallback) = previous_fallback
            && engines
                .get(fallback)
                .is_some_and(|e| e.face.glyph_index(ch) != 0)
        {
            char_engines.push((byte_off, ch.len_utf8(), fallback));
            continue;
        }

        let resolved = if let Some(chains) = item_chains {
            let in_seq = seq_flags.get(char_idx).copied().unwrap_or(false);
            let key = item_script_key(ch, item_script, in_seq);
            let chain = chains.get(key).map(Vec::as_slice).unwrap_or(&[]);
            let own = chain.first().copied().unwrap_or(0);
            let chosen = if skips_fallback(ch)
                || engines
                    .get(own)
                    .is_some_and(|e| e.face.glyph_index(ch) != 0)
            {
                own
            } else {
                chain
                    .iter()
                    .copied()
                    .find(|&idx| {
                        engines
                            .get(idx)
                            .is_some_and(|e| e.face.glyph_index(ch) != 0)
                    })
                    .unwrap_or(own)
            };
            item_fallback = (chosen != own).then_some(chosen);
            chosen
        } else if primary.face.glyph_index(ch) == 0
            && (ch != ' ' || script_chains.is_some())
            && !skips_fallback(ch)
        {
            if let Some(chains) = script_chains {
                let in_seq = seq_flags.get(char_idx).copied().unwrap_or(false);
                let key = fallback_script_key(ch, item_script, in_seq);
                chains
                    .get(key)
                    .and_then(|chain| {
                        chain.iter().copied().find(|&idx| {
                            engines
                                .get(idx)
                                .is_some_and(|e| e.face.glyph_index(ch) != 0)
                        })
                    })
                    .unwrap_or(0)
            } else if last_fallback_idx > 0
                && engines
                    .get(last_fallback_idx)
                    .is_some_and(|e| e.face.glyph_index(ch) != 0)
            {
                last_fallback_idx
            } else if let Some(idx) = (1..engines.len())
                .find(|&idx| idx != last_fallback_idx && engines[idx].face.glyph_index(ch) != 0)
            {
                last_fallback_idx = idx;
                idx
            } else {
                0
            }
        } else {
            0
        };

        char_engines.push((byte_off, ch.len_utf8(), resolved));
    }

    keep_emoji_sequences_in_one_font(text, engines, &mut char_engines);

    let mut runs = Vec::new();
    let mut current_start = 0usize;
    let mut current_end = 0usize;
    let mut current_engine = char_engines[0].2;

    for &(byte_off, len, engine_idx) in &char_engines {
        if engine_idx == current_engine {
            current_end = byte_off + len;
        } else {
            runs.push(FontRun {
                text: &text[current_start..current_end],
                engine_index: current_engine,
            });
            current_start = byte_off;
            current_end = byte_off + len;
            current_engine = engine_idx;
        }
    }
    runs.push(FontRun {
        text: &text[current_start..current_end],
        engine_index: current_engine,
    });
    runs
}

impl GlyphLayout {
    pub fn empty() -> Self {
        Self {
            glyphs: Vec::new(),
            width: 0.0,
        }
    }

    /// Distributes shaped cluster advances evenly across the grapheme boundaries in `starts`.
    pub fn grapheme_advances(&self, starts: &[usize]) -> Vec<f32> {
        let count = starts.len().saturating_sub(1);
        if count == 0 {
            return Vec::new();
        }
        let mut advances = vec![0.0_f32; count];
        if self.glyphs.is_empty() {
            return advances;
        }

        let mut sorted: Vec<(usize, f32)> =
            self.glyphs.iter().map(|g| (g.cluster, g.advance)).collect();
        sorted.sort_by_key(|&(cluster, _)| cluster);

        let grapheme_starts = &starts[..count];
        let mut i = 0;
        while i < sorted.len() {
            let cluster = sorted[i].0;
            let mut sum = 0.0_f32;
            while i < sorted.len() && sorted[i].0 == cluster {
                sum += sorted[i].1;
                i += 1;
            }
            let first = grapheme_starts
                .partition_point(|&s| s <= cluster)
                .saturating_sub(1);
            let last = if i < sorted.len() {
                let next_cluster = sorted[i].0;
                let next_first = grapheme_starts
                    .partition_point(|&s| s <= next_cluster)
                    .saturating_sub(1);
                if next_first > first {
                    next_first - 1
                } else {
                    first
                }
            } else {
                count - 1
            };
            let span = (last - first + 1) as f32;
            let share = sum / span;
            for slot in &mut advances[first..=last] {
                *slot += share;
            }
        }
        advances
    }

    pub fn shape(text: &str, font: &Font, face: SharedGlyphFace) -> Self {
        Self::shape_with_face(text, font, face)
    }

    pub fn shape_with_rustybuzz(text: &str, font: &Font, rb_face: &rustybuzz::Face) -> Self {
        if text.is_empty() {
            return Self::empty();
        }
        let upem = rb_face.units_per_em();
        let scale = if upem > 0 {
            font.size / upem as f32
        } else {
            0.0
        };
        let mut buffer = rustybuzz::UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        let mut features = user_features(font);
        let kern_tag = Tag::from_bytes(b"kern");
        if !features.iter().any(|f| f.tag == kern_tag) {
            features.push(rustybuzz::Feature::new(kern_tag, 1, ..));
        }
        let output = rustybuzz::shape(rb_face, &features, buffer);
        let infos = output.glyph_infos();
        let positions = output.glyph_positions();

        let mut glyphs = Vec::with_capacity(infos.len());
        let mut pen_x = 0.0_f32;
        for (info, pos) in infos.iter().zip(positions.iter()) {
            let advance = pos.x_advance as f32 * scale;
            let x = pen_x + pos.x_offset as f32 * scale;
            let y = -(pos.y_offset as f32 * scale);
            glyphs.push(PositionedGlyph {
                glyph_id: info.glyph_id as u16,
                font_index: 0,
                x,
                y,
                cluster: info.cluster as usize,
                advance,
            });
            pen_x += advance;
        }
        Self {
            glyphs,
            width: pen_x,
        }
    }

    pub fn shape_with_face(text: &str, font: &Font, face: SharedGlyphFace) -> Self {
        Self::shape_with_engines(text, font, &[FontEngine::new(face)])
    }

    pub fn shape_with_faces(text: &str, font: &Font, faces: &[SharedGlyphFace]) -> Self {
        let engines: Vec<FontEngine> = faces.iter().cloned().map(FontEngine::new).collect();
        Self::shape_with_engines(text, font, &engines)
    }

    /// Returns `true` if `text` contains an emoji ZWJ, keycap, variation-selector, tag, or flag sequence.
    pub(crate) fn has_emoji_sequence(text: &str) -> bool {
        let mut prev: Option<char> = None;
        let mut base: Option<char> = None;
        let mut pending_zwj = false;

        for c in text.chars() {
            if pending_zwj {
                if is_pictographic(c) {
                    return true;
                }
                pending_zwj = false;
            }
            if c == '\u{200d}' {
                if base.is_some_and(is_pictographic) || prev.is_some_and(is_pictographic) {
                    return true;
                }
                pending_zwj = true;
            } else if c == '\u{fe0f}' {
                if base.is_some_and(is_emoji_base) {
                    return true;
                }
            } else if c == '\u{20e3}' {
                if base.is_some_and(|b| matches!(b, '0'..='9' | '#' | '*')) {
                    return true;
                }
            } else if matches!(c, '\u{e0020}'..='\u{e007f}') {
                if base.is_some_and(is_pictographic) {
                    return true;
                }
            } else if matches!(c, '\u{1f1e6}'..='\u{1f1ff}')
                && prev.is_some_and(|p| matches!(p, '\u{1f1e6}'..='\u{1f1ff}'))
            {
                return true;
            }

            prev = Some(c);
            let is_modifier = matches!(
                c,
                '\u{fe00}'..='\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0020}'..='\u{e007f}'
            );
            if !is_modifier {
                base = Some(c);
            }
        }
        false
    }

    /// Partitions `text` into contiguous runs assigned to the first matching font engine.
    pub fn partition_into_runs<'a>(text: &'a str, engines: &[FontEngine]) -> Vec<FontRun<'a>> {
        partition_piece(text, 0..text.len(), engines)
    }

    pub fn shape_with_engines(text: &str, font: &Font, engines: &[FontEngine]) -> Self {
        Self::shape_with_engines_directed(text, font, engines, None)
    }

    pub fn shape_with_engines_directed(
        text: &str,
        font: &Font,
        engines: &[FontEngine],
        right_to_left: Option<bool>,
    ) -> Self {
        Self::shape_piece(text, 0..text.len(), font, engines, right_to_left)
    }

    pub(crate) fn shape_piece(
        paragraph: &str,
        range: std::ops::Range<usize>,
        font: &Font,
        engines: &[FontEngine],
        right_to_left: Option<bool>,
    ) -> Self {
        if range.is_empty() || engines.is_empty() {
            return Self::empty();
        }
        let ppem = font.size as u16;
        let subpixel = font_database::layout_has_subpixel_advances();
        let spacing = letter_spacing_26_6(font.letter_spacing);

        let raw_runs = partition_piece(paragraph, range.clone(), engines);
        let mut runs = split_runs_for_shaping(paragraph, range, raw_runs);
        if right_to_left == Some(true) {
            runs.reverse();
        }

        let mut glyphs = Vec::new();
        let mut pen_x = 0.0_f32;

        for (run, run_offset, item_script) in runs {
            let engine = &engines[run.engine_index];
            let font_index = run.engine_index as u8;

            if let Some(shaping_face) = engine.shaping_face(ppem) {
                let rb_face = shaping_face.face();
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.push_str(run.text);
                if let Some(hb_script) = item_script.and_then(shaping_plan::buzz_script) {
                    buffer.set_script(hb_script);
                }
                if let Some(lang) = system_shaping_language() {
                    buffer.set_language(lang);
                }
                if let Some(rtl) = right_to_left {
                    buffer.set_direction(if rtl {
                        rustybuzz::Direction::RightToLeft
                    } else {
                        rustybuzz::Direction::LeftToRight
                    });
                }
                buffer.guess_segment_properties();

                let backward = matches!(
                    buffer.direction(),
                    rustybuzz::Direction::RightToLeft | rustybuzz::Direction::BottomToTop
                );
                let plan = kern_plan(rb_face, item_script, backward);
                let features = shaping_features(font, !plan.shaper);
                let output = rustybuzz::shape(rb_face, &features, buffer);
                let infos = output.glyph_infos();
                let positions = output.glyph_positions();

                let hidden_glyph = rb_face.glyph_index(' ').map_or(0, |g| g.0);
                let ignorable = ignorable_glyphs(run.text, infos, hidden_glyph);
                let upem = rb_face.units_per_em();
                let mult = font_multiplier(font.size, upem);
                let round_whole = if engine.face.freetype_engine() {
                    !engine.face.supports_horizontal_subpixel_positions()
                } else {
                    !subpixel
                };

                let mut metrics: Vec<(i64, i64)> = Vec::with_capacity(infos.len());
                for (i, (info, pos)) in infos.iter().zip(positions.iter()).enumerate() {
                    if ignorable[i] {
                        metrics.push((0, 0));
                        continue;
                    }
                    let gid = info.glyph_id as u16;
                    let adv = if pos.x_advance == 0 {
                        0
                    } else if let Some(engine_adv) =
                        engine.face.layout_advance_width(gid, font.size, subpixel)
                    {
                        let design_adv = i64::from(
                            rb_face
                                .glyph_hor_advance(rustybuzz::ttf_parser::GlyphId(gid))
                                .unwrap_or(0),
                        );
                        (f64::from(engine_adv) * 64.0).round() as i64
                            + scale_font_units(i64::from(pos.x_advance) - design_adv, mult)
                    } else {
                        scale_font_units(i64::from(pos.x_advance), mult)
                    };
                    let x_off = scale_font_units(i64::from(pos.x_offset), mult);
                    metrics.push((adv, x_off));
                }

                if !plan.subtables.is_empty() && font.kerning_enabled() {
                    let mut i = 0;
                    while i < infos.len() {
                        if ignorable[i] || is_gdef_mark(rb_face, infos[i].glyph_id as u16) {
                            i += 1;
                            continue;
                        }
                        let mut j = i + 1;
                        while j < infos.len()
                            && (ignorable[j] || is_gdef_mark(rb_face, infos[j].glyph_id as u16))
                        {
                            j += 1;
                        }
                        if j < infos.len() {
                            let left = rustybuzz::ttf_parser::GlyphId(infos[i].glyph_id as u16);
                            let right = rustybuzz::ttf_parser::GlyphId(infos[j].glyph_id as u16);
                            let mut raw = 0i64;
                            for subtable in &plan.subtables {
                                if let Some(k) = subtable.glyphs_kerning(left, right) {
                                    raw += i64::from(k);
                                }
                            }
                            if raw != 0 {
                                let kern = scale_font_units(raw, mult);
                                let first = kern >> 1;
                                let second = kern - first;
                                metrics[i].0 += first;
                                metrics[j].0 += second;
                                metrics[j].1 += second;
                            }
                        }
                        i = j;
                    }
                }

                let tracking = layout_tracking(rb_face, font.size);
                if tracking != 0 {
                    for (i, info) in infos.iter().enumerate() {
                        if !ignorable[i]
                            && metrics[i].0 != 0
                            && !is_gdef_mark(rb_face, info.glyph_id as u16)
                        {
                            metrics[i].0 += tracking;
                        }
                    }
                }

                if round_whole {
                    for (adv, x_off) in &mut metrics {
                        *adv = round_26_6_to_whole(*adv);
                        *x_off = round_26_6_to_whole(*x_off);
                    }
                }

                for (i, ((info, pos), (adv_26_6, x_off_26_6))) in infos
                    .iter()
                    .zip(positions.iter())
                    .zip(metrics.iter())
                    .enumerate()
                {
                    let is_cluster_end = infos.get(i + 1).is_none_or(|n| n.cluster != info.cluster);
                    let extra_spacing = if is_cluster_end { spacing } else { 0.0 };
                    let cluster = run_offset + info.cluster as usize;

                    if ignorable[i] {
                        let advance = extra_spacing;
                        glyphs.push(PositionedGlyph {
                            glyph_id: hidden_glyph,
                            font_index,
                            x: pen_x,
                            y: 0.0,
                            cluster,
                            advance,
                        });
                        pen_x += advance;
                        continue;
                    }

                    let adv_px = *adv_26_6 as f32 / 64.0;
                    let x_off_px = *x_off_26_6 as f32 / 64.0;
                    let y_off_px = -(scale_font_units(i64::from(pos.y_offset), mult) as f32 / 64.0);
                    let advance = adv_px + extra_spacing;

                    glyphs.push(PositionedGlyph {
                        glyph_id: info.glyph_id as u16,
                        font_index,
                        x: pen_x + x_off_px,
                        y: y_off_px,
                        cluster,
                        advance,
                    });
                    pen_x += advance;
                }
            } else {
                let hidden_glyph = engine.face.glyph_index(' ');
                let tnum_enabled = run.engine_index == 0
                    && font
                        .features()
                        .iter()
                        .any(|(tag, val)| tag == &FontTag::new(b"tnum") && *val != 0);
                let tnum_width = if tnum_enabled {
                    ('0'..='9')
                        .filter_map(|d| {
                            let gid = engine.face.glyph_index(d);
                            engine.face.layout_advance_width(gid, font.size, subpixel)
                        })
                        .fold(0.0_f32, f32::max)
                } else {
                    0.0
                };

                for (byte_off, ch) in run.text.char_indices() {
                    let cluster = run_offset + byte_off;
                    if is_zero_width(ch) {
                        glyphs.push(PositionedGlyph {
                            glyph_id: hidden_glyph,
                            font_index,
                            x: pen_x,
                            y: 0.0,
                            cluster,
                            advance: spacing,
                        });
                        pen_x += spacing;
                        continue;
                    }
                    let gid = engine.face.glyph_index(ch);
                    let mut adv = if tnum_enabled && ch.is_ascii_digit() && tnum_width > 0.0 {
                        tnum_width
                    } else {
                        engine
                            .face
                            .layout_advance_width(gid, font.size, subpixel)
                            .unwrap_or(0.0)
                    };
                    if !subpixel {
                        adv = adv.round();
                    }
                    let advance = adv + spacing;
                    glyphs.push(PositionedGlyph {
                        glyph_id: gid,
                        font_index,
                        x: pen_x,
                        y: 0.0,
                        cluster,
                        advance,
                    });
                    pen_x += advance;
                }
            }
        }

        Self {
            glyphs,
            width: pen_x,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::glyph_face::GlyphFace;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockGlyphFace {
        subpixel_support: bool,
        lcd_calls: AtomicUsize,
        glyph_set: Vec<char>,
    }

    impl MockGlyphFace {
        fn new(subpixel_support: bool, glyph_set: Vec<char>) -> Self {
            Self {
                subpixel_support,
                lcd_calls: AtomicUsize::new(0),
                glyph_set,
            }
        }
    }

    impl GlyphFace for MockGlyphFace {
        fn glyph_index(&self, c: char) -> u16 {
            if c == ' ' {
                return 3;
            }
            self.glyph_set
                .iter()
                .position(|&g| g == c)
                .map_or(0, |i| (i + 10) as u16)
        }

        fn metrics_indexed(&self, _glyph_id: u16, _px: f32) -> GlyphMetrics {
            GlyphMetrics::default()
        }

        fn rasterize_indexed(&self, _glyph_id: u16, _px: f32) -> (GlyphMetrics, Vec<u8>) {
            (GlyphMetrics::default(), vec![255])
        }

        fn layout_advance_width(&self, _glyph_id: u16, size: f32, _subpixel: bool) -> Option<f32> {
            Some(size * 0.5)
        }

        fn supports_horizontal_subpixel_positions(&self) -> bool {
            self.subpixel_support
        }

        fn subpixel_position(&self, _glyph_id: u16, _size: f32, _scale: f32, x: i64) -> i32 {
            ((x & 63) / 16) as i32
        }

        fn rasterize_lcd_subpixel(
            &self,
            _glyph_id: u16,
            _size: f32,
            _scale: f32,
            subpixel: i32,
        ) -> Option<(GlyphMetrics, Vec<u8>)> {
            self.lcd_calls.fetch_add(1, Ordering::Relaxed);
            Some((GlyphMetrics::default(), vec![subpixel as u8, 0, 0]))
        }
    }

    #[test]
    fn lru_cache_eviction_and_promotion() {
        let mut cache = LruCache::new(2);
        assert_eq!(cache.len(), 0);
        cache.insert("a", 1);
        cache.insert("b", 2);
        assert_eq!(cache.len(), 2);

        // Touch "a" so "b" becomes LRU.
        assert_eq!(cache.get(&"a"), Some(&1));
        cache.insert("c", 3);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.get(&"c"), Some(&3));

        // Update existing key in place.
        cache.insert("a", 10);
        assert_eq!(cache.get(&"a"), Some(&10));
    }

    #[test]
    fn lcd_glyph_at_caches_by_subpixel_position() {
        let face = Arc::new(MockGlyphFace::new(true, vec!['A']));
        let engine = FontEngine::new(face.clone());

        let (_, b0) = engine.rasterize_lcd_glyph_at(10, 16.0, 1.0, 0).unwrap();
        let (_, b1) = engine.rasterize_lcd_glyph_at(10, 16.0, 1.0, 16).unwrap();
        let (_, b0_hit) = engine.rasterize_lcd_glyph_at(10, 16.0, 1.0, 0).unwrap();

        assert_eq!(b0[0], 0);
        assert_eq!(b1[0], 1);
        assert_eq!(b0_hit[0], 0);
        assert_eq!(face.lcd_calls.load(Ordering::Relaxed), 2);

        // Without subpixel support, all x positions collapse to subpixel = 0.
        let no_sub_face = Arc::new(MockGlyphFace::new(false, vec!['A']));
        let no_sub_engine = FontEngine::new(no_sub_face.clone());
        let (_, n0) = no_sub_engine
            .rasterize_lcd_glyph_at(10, 16.0, 1.0, 0)
            .unwrap();
        let (_, n1) = no_sub_engine
            .rasterize_lcd_glyph_at(10, 16.0, 1.0, 32)
            .unwrap();
        assert_eq!(n0[0], 0);
        assert_eq!(n1[0], 0);
        assert_eq!(no_sub_face.lcd_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn zero_width_characters_have_no_advance_without_opentype_data() {
        let face = Arc::new(MockGlyphFace::new(
            false,
            vec![
                'a', 'b', '\u{200b}', '\u{200d}', '\u{fe0f}', '\u{feff}', '\u{ad}',
            ],
        ));
        let engine = FontEngine::new(face);
        let font = Font::new("Mock", 16.0);
        let text = "a\u{200b}\u{200d}\u{fe0f}\u{feff}\u{ad}b";
        let layout = GlyphLayout::shape_with_engines(text, &font, &[engine]);

        assert_eq!(layout.glyphs.len(), 7);
        assert_eq!(layout.glyphs[0].advance, 8.0);
        for g in &layout.glyphs[1..6] {
            assert_eq!(g.glyph_id, 3);
            assert_eq!(g.advance, 0.0);
        }
        assert_eq!(layout.glyphs[6].advance, 8.0);
        assert_eq!(layout.width, 16.0);
    }

    #[test]
    fn hb_trak_value_interpolates_and_clamps() {
        assert_eq!(hb_trak_value(&[], &[], 12.0), 0.0);
        assert_eq!(hb_trak_value(&[12.0], &[-10], 24.0), -10.0);

        let sizes = [10.0, 20.0];
        let values = [-20, 20];
        assert_eq!(hb_trak_value(&sizes, &values, 5.0), -20.0);
        assert_eq!(hb_trak_value(&sizes, &values, 15.0), 0.0);
        assert_eq!(hb_trak_value(&sizes, &values, 25.0), 20.0);

        // Out-of-order pair is swapped before interpolation.
        let swapped_sizes = [20.0, 10.0];
        let swapped_values = [20, -20];
        assert_eq!(hb_trak_value(&swapped_sizes, &swapped_values, 15.0), 0.0);
        assert_eq!(hb_scale_tracking(10.0, 16.0, 1000), 10);
    }

    #[test]
    fn emoji_helpers_and_run_partitioning() {
        assert!(is_emoji_presentation('😀'));
        assert!(!is_emoji_presentation('A'));
        assert!(GlyphLayout::has_emoji_sequence("👩\u{200d}🔬"));
        assert!(GlyphLayout::has_emoji_sequence("1\u{fe0f}\u{20e3}"));
        assert!(GlyphLayout::has_emoji_sequence("🇺🇸"));
        assert!(!GlyphLayout::has_emoji_sequence("Hello"));

        assert_eq!(fallback_script_key('A', Script::Latin, false), "Latn");
        assert_eq!(fallback_script_key('😀', Script::Common, false), "Emoji");
        assert_eq!(item_script_key('A', Script::Latin, false), "Zyyy");
        assert_eq!(item_script_key('😀', Script::Common, false), "Emoji");

        let flags = emoji_sequence_flags("A🇺🇸B");
        assert_eq!(flags, vec![false, true, true, false]);

        let primary = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['A', 'B'])));
        let fallback = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['😀'])));
        let runs = GlyphLayout::partition_into_runs("A😀B", &[primary, fallback]);
        assert_eq!(runs.len(), 3);
        assert_eq!(
            runs[0],
            FontRun {
                text: "A",
                engine_index: 0
            }
        );
        assert_eq!(
            runs[1],
            FontRun {
                text: "😀",
                engine_index: 1
            }
        );
        assert_eq!(
            runs[2],
            FontRun {
                text: "B",
                engine_index: 0
            }
        );

        let layout = GlyphLayout {
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 1,
                    font_index: 0,
                    x: 0.0,
                    y: 0.0,
                    cluster: 0,
                    advance: 10.0,
                },
                PositionedGlyph {
                    glyph_id: 2,
                    font_index: 0,
                    x: 10.0,
                    y: 0.0,
                    cluster: 2,
                    advance: 6.0,
                },
            ],
            width: 16.0,
        };
        assert_eq!(layout.grapheme_advances(&[0, 1, 2, 3]), vec![5.0, 5.0, 6.0]);
    }

    #[test]
    fn grapheme_advances_of_empty_text_are_empty() {
        assert!(GlyphLayout::empty().grapheme_advances(&[0]).is_empty());
        assert!(GlyphLayout::empty().grapheme_advances(&[]).is_empty());
    }

    #[test]
    fn grapheme_advances_divide_a_ligature_evenly() {
        let layout = GlyphLayout {
            glyphs: vec![PositionedGlyph {
                glyph_id: 10,
                font_index: 0,
                x: 0.0,
                y: 0.0,
                cluster: 0,
                advance: 12.0,
            }],
            width: 12.0,
        };
        assert_eq!(layout.grapheme_advances(&[0, 1, 2]), vec![6.0, 6.0]);
    }

    #[test]
    fn grapheme_advances_keep_kerning_on_the_first_glyph_of_the_pair() {
        let layout = GlyphLayout {
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 1,
                    font_index: 0,
                    x: 0.0,
                    y: 0.0,
                    cluster: 0,
                    advance: 7.5,
                },
                PositionedGlyph {
                    glyph_id: 2,
                    font_index: 0,
                    x: 7.5,
                    y: 0.0,
                    cluster: 1,
                    advance: 8.0,
                },
            ],
            width: 15.5,
        };
        assert_eq!(layout.grapheme_advances(&[0, 1, 2]), vec![7.5, 8.0]);
    }

    #[test]
    fn grapheme_advances_are_in_logical_order_for_right_to_left_glyphs() {
        let layout = GlyphLayout {
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 2,
                    font_index: 0,
                    x: 0.0,
                    y: 0.0,
                    cluster: 2,
                    advance: 9.0,
                },
                PositionedGlyph {
                    glyph_id: 1,
                    font_index: 0,
                    x: 9.0,
                    y: 0.0,
                    cluster: 0,
                    advance: 5.0,
                },
            ],
            width: 14.0,
        };
        assert_eq!(layout.grapheme_advances(&[0, 2, 4]), vec![5.0, 9.0]);
    }

    #[test]
    fn grapheme_advances_merge_marks_into_their_base_grapheme() {
        let layout = GlyphLayout {
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 1,
                    font_index: 0,
                    x: 0.0,
                    y: 0.0,
                    cluster: 0,
                    advance: 7.0,
                },
                PositionedGlyph {
                    glyph_id: 2,
                    font_index: 0,
                    x: 7.0,
                    y: 0.0,
                    cluster: 0,
                    advance: 0.0,
                },
                PositionedGlyph {
                    glyph_id: 3,
                    font_index: 0,
                    x: 7.0,
                    y: 0.0,
                    cluster: 3,
                    advance: 6.0,
                },
            ],
            width: 13.0,
        };
        assert_eq!(layout.grapheme_advances(&[0, 3, 4]), vec![7.0, 6.0]);
    }

    #[test]
    fn lcd_glyph_at_ignores_the_pen_position_without_subpixel_positions() {
        let face = Arc::new(MockGlyphFace::new(false, vec!['A']));
        let engine = FontEngine::new(face.clone());
        let first = engine.rasterize_lcd_glyph_at(10, 16.0, 1.0, 0).unwrap().1;
        let second = engine.rasterize_lcd_glyph_at(10, 16.0, 1.0, 48).unwrap().1;
        assert_eq!(first[0], 0);
        assert_eq!(second[0], 0);
        assert_eq!(face.lcd_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn lcd_glyph_at_renders_each_subpixel_offset_once() {
        let face = Arc::new(MockGlyphFace::new(true, vec!['A']));
        let engine = FontEngine::new(face.clone());
        for &x in &[0i64, 16, 32, 0, 16, 32] {
            let bmp = engine.rasterize_lcd_glyph_at(10, 16.0, 1.0, x).unwrap().1;
            assert_eq!(bmp[0], ((x & 63) / 16) as u8);
        }
        assert_eq!(face.lcd_calls.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn only_real_emoji_sequences_need_the_emoji_fallback() {
        assert!(GlyphLayout::has_emoji_sequence("👩\u{200d}🔬"));
        assert!(GlyphLayout::has_emoji_sequence("1\u{fe0f}\u{20e3}"));
        assert!(GlyphLayout::has_emoji_sequence("🇺🇸"));
        assert!(GlyphLayout::has_emoji_sequence("❤\u{fe0f}"));

        assert!(!GlyphLayout::has_emoji_sequence("Hello"));
        assert!(!GlyphLayout::has_emoji_sequence("ب\u{200d}ت"));
        assert!(!GlyphLayout::has_emoji_sequence("a\u{fe0f}"));
        assert!(!GlyphLayout::has_emoji_sequence("🇺"));
    }

    #[test]
    fn unrounded_layout_advances_are_rounded_once_without_subpixel_advances() {
        let face = Arc::new(MockGlyphFace::new(false, vec!['a', 'b']));
        let engine = FontEngine::new(face);
        let font = Font::new("Mock", 15.0);
        let layout = GlyphLayout::shape_with_engines("ab", &font, &[engine]);
        let expected = if crate::text::font_database::layout_has_subpixel_advances() {
            7.5
        } else {
            8.0
        };
        assert_eq!(layout.glyphs.len(), 2);
        assert_eq!(layout.glyphs[0].advance, expected);
        assert_eq!(layout.glyphs[1].advance, expected);
        assert_eq!(layout.width, expected * 2.0);
    }

    #[test]
    fn test_glyph_layout_empty_and_whitespace() {
        let face: SharedGlyphFace = Arc::new(MockGlyphFace::new(false, vec!['a']));
        let font = Font::new("Mock", 16.0);
        let empty = GlyphLayout::shape_with_face("", &font, Arc::clone(&face));
        assert!(empty.glyphs.is_empty());
        assert_eq!(empty.width, 0.0);

        let ws = GlyphLayout::shape_with_face("   ", &font, face);
        assert_eq!(ws.glyphs.len(), 3);
        assert!(ws.width > 0.0);
    }

    #[test]
    fn test_glyph_layout_partition_into_runs() {
        let primary = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['a', 'b'])));
        let fallback = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['α', 'β'])));
        let runs = GlyphLayout::partition_into_runs("abαβa", &[primary, fallback]);
        assert_eq!(
            runs,
            vec![
                FontRun {
                    text: "ab",
                    engine_index: 0,
                },
                FontRun {
                    text: "αβ",
                    engine_index: 1,
                },
                FontRun {
                    text: "a",
                    engine_index: 0,
                },
            ]
        );
    }

    #[test]
    fn test_glyph_layout_emoji_fallback() {
        let primary = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['a', 'b'])));
        let emoji = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['😀'])));
        let font = Font::new("Mock", 16.0);
        let layout = GlyphLayout::shape_with_engines("a😀b", &font, &[primary, emoji]);
        assert_eq!(layout.glyphs.len(), 3);
        assert_eq!(layout.glyphs[0].font_index, 0);
        assert_eq!(layout.glyphs[1].font_index, 1);
        assert_eq!(layout.glyphs[2].font_index, 0);
    }

    #[test]
    fn test_glyph_layout_fontdue_shaping() {
        let face: SharedGlyphFace = Arc::new(MockGlyphFace::new(false, vec!['H', 'i']));
        let font = Font::new("Mock", 16.0);
        let layout = GlyphLayout::shape_with_face("Hi", &font, face);
        assert_eq!(layout.glyphs.len(), 2);
        assert!(layout.glyphs[0].x <= layout.glyphs[1].x);
        let sum: f32 = layout.glyphs.iter().map(|g| g.advance).sum();
        assert!((layout.width - sum).abs() < 1e-4);
    }

    #[test]
    fn test_glyph_layout_multi_engine_raw_opentype_shaping() {
        let bytes = include_bytes!("../../tests/data/oracle_text.ttf").to_vec();
        let data = SharedFontData::from_vec(bytes);
        let primary = FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['A', 'B'])))
            .with_raw_data(data.clone());
        let fallback =
            FontEngine::new(Arc::new(MockGlyphFace::new(false, vec!['C']))).with_raw_data(data);
        let font = Font::new("FerrokitOracleText", 16.0);
        let layout = GlyphLayout::shape_with_engines("ABC", &font, &[primary, fallback]);
        assert_eq!(layout.glyphs.len(), 3);
        assert!(layout.width > 0.0);
    }

    #[test]
    fn test_glyph_layout_rustybuzz_tnum() {
        let bytes = include_bytes!("../../tests/data/oracle_text.ttf");
        let rb_face = rustybuzz::Face::from_slice(bytes, 0).expect("valid oracle font");
        let mut font = Font::new("FerrokitOracleText", 16.0);
        font.set_feature(FontTag::TNUM, 1);
        let layout = GlyphLayout::shape_with_rustybuzz("0123456789", &font, &rb_face);
        assert_eq!(layout.glyphs.len(), 10);
        assert!(layout.width > 0.0);
    }
}
