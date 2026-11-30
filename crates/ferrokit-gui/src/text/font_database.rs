// SPDX-License-Identifier: MIT OR Apache-2.0
use std::collections::HashMap;
#[cfg(windows)]
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::text::font::{Font, FontStyle, HintingPreference, SharedFontData, StyleHint};
use crate::text::glyph_face::{
    LineMetrics, SharedGlyphFace, parse_face_for_request, parse_face_with_hint_style,
};
use crate::text::glyph_layout::FontEngine;

use rustybuzz::ttf_parser::name::Table as NameTable;
use rustybuzz::ttf_parser::{PlatformId, name_id};

/// Weight, slant, and hint style requested from the font database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FaceStyle {
    /// CSS / OpenType `OS/2.usWeightClass` numeric weight in `1..=1000`.
    pub weight: u16,
    pub italic: bool,
    /// Whether the requested slant is oblique rather than true italic (`italic` is also `true`).
    /// Only a family providing both italic and oblique faces distinguishes them.
    pub oblique: bool,
    /// Effective hinting style for the face (see [`face_hint_style`]).
    pub hint_style: HintStyle,
}

impl FaceStyle {
    /// Regular face style (weight 400, upright) using the process-wide default hint style.
    pub fn regular() -> Self {
        Self {
            weight: 400,
            italic: false,
            oblique: false,
            hint_style: face_hint_style(HintingPreference::PreferDefaultHinting),
        }
    }

    /// Extracts the requested face style from `font`.
    pub fn of(font: &Font) -> Self {
        Self {
            weight: font.weight as u16,
            italic: font.style != FontStyle::Normal,
            oblique: font.style == FontStyle::Oblique,
            hint_style: face_hint_style(font.hinting_preference),
        }
    }

    /// Style-matching distance to a candidate face for an unstretched (width 100) request:
    /// weight difference in steps of 10, plus width-stretch difference (0 if the face has no
    /// stretch metadata), plus `0x1000` for a slant mismatch. Zero indicates an exact match.
    #[cfg_attr(all(unix, not(target_os = "macos")), allow(dead_code))]
    fn distance(self, weight: u16, italic: bool, stretch: u16) -> u32 {
        let weight_delta = (i32::from(self.weight) - i32::from(weight)).unsigned_abs() / 10;
        let stretch_delta = if stretch == 0 {
            0
        } else {
            (100 - i32::from(stretch)).unsigned_abs()
        };
        let slant_penalty = if self.italic != italic { 0x1000 } else { 0 };
        weight_delta + stretch_delta + slant_penalty
    }

    /// Encodes slant as `0` (upright), `1` (italic), or `2` (oblique) for [`cache_key`](Self::cache_key).
    fn slant_code(self) -> u8 {
        u8::from(self.italic) + u8::from(self.oblique)
    }

    /// Builds a cache key for `family`, this style, and `hint` so entries with different style
    /// hints or hint styles remain isolated.
    fn cache_key(self, family: &str, hint: StyleHint) -> String {
        format!(
            "{family}\u{1}{}\u{1}{}\u{1}{:?}\u{1}{:?}",
            self.weight,
            self.slant_code(),
            hint,
            self.hint_style
        )
    }
}

/// Well-known Windows bold/italic font filenames for fast lookup without directory scanning.
/// `Some(&[])` indicates a known family without a separate variant file (caller falls back to the
/// regular file); `None` indicates an unknown family.
#[cfg(not(all(unix, not(target_os = "macos"))))]
pub(super) fn known_styled_filenames(
    family_key: &str,
    style: FaceStyle,
) -> Option<&'static [&'static str]> {
    let bold = style.weight >= 550;
    Some(match (family_key, bold, style.italic) {
        ("segoe ui", true, false) => &["segoeuib.ttf"],
        ("segoe ui", false, true) => &["segoeuii.ttf"],
        ("segoe ui", true, true) => &["segoeuiz.ttf"],
        ("arial", true, false) => &["arialbd.ttf"],
        ("arial", false, true) => &["ariali.ttf"],
        ("arial", true, true) => &["arialbi.ttf"],
        ("consolas", true, false) => &["consolab.ttf"],
        ("consolas", false, true) => &["consolai.ttf"],
        ("consolas", true, true) => &["consolaz.ttf"],
        ("tahoma", true, _) => &["tahomabd.ttf"],
        ("courier new", true, false) => &["courbd.ttf"],
        ("courier new", false, true) => &["couri.ttf"],
        ("courier new", true, true) => &["courbi.ttf"],
        ("times new roman", true, false) => &["timesbd.ttf"],
        ("times new roman", false, true) => &["timesi.ttf"],
        ("times new roman", true, true) => &["timesbi.ttf"],
        ("microsoft jhenghei" | "msjh", true, _) => &["msjhbd.ttc"],
        ("microsoft yahei" | "msyh", true, _) => &["msyhbd.ttc"],
        (
            "segoe ui" | "arial" | "consolas" | "tahoma" | "courier new" | "times new roman"
            | "microsoft jhenghei" | "msjh" | "microsoft yahei" | "msyh" | "segoe ui symbol"
            | "segoe ui emoji" | "ms gothic",
            _,
            _,
        ) => &[],
        _ => return None,
    })
}

/// Family metadata parsed from an OpenType/SFNT face's `name`, `post`, and `OS/2` tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFamilyInfo {
    /// Family name (typographic family when present, legacy family otherwise).
    pub family: String,
    /// File path on disk, or `None` for in-memory application fonts.
    pub path: Option<PathBuf>,
    /// Zero-based face index within a font collection (`.ttc`/`.otc`), or `0` for single-face files.
    pub face_index: u32,
    /// `post.isFixedPitch`: `true` when all glyphs share a uniform advance width.
    pub fixed_pitch: bool,
    /// `OS/2.usWeightClass` (defaults to `400` if `OS/2` is absent).
    pub weight: u16,
    /// `OS/2.fsSelection` italic or oblique bit.
    pub italic: bool,
    /// Percentage width stretch mapped from `OS/2.usWidthClass` (e.g. `100` normal, `75` condensed).
    pub stretch: u16,
}

/// Number of recently used in-memory faces retained with strong references.
pub(super) const RECENT_MEMORY_FACES: usize = 4;

/// Cache key for an in-memory face: buffer address, byte length, hint style, and simulated
/// bold/italic flags for DirectWrite.
pub(super) type MemoryFaceKey = (usize, usize, HintStyle, bool, bool);

/// Weakly cached in-memory face paired with its [`MemoryFaceKey`].
pub(super) type MemoryFaceEntry = (
    MemoryFaceKey,
    std::sync::Weak<dyn crate::text::glyph_face::GlyphFace>,
);

/// Builds the [`MemoryFaceKey`] for `shared` under `hint_style`, `weight`, and `italic`.
/// On Windows, DirectWrite synthesizes bold (`weight >= DEMI_BOLD`) and oblique faces per request;
/// other backends share a single face regardless of weight/slant.
pub(super) fn memory_face_key(
    shared: &SharedFontData,
    hint_style: HintStyle,
    weight: u16,
    italic: bool,
) -> MemoryFaceKey {
    let (bold, italic) = if cfg!(windows) {
        (weight >= crate::text::glyph_face::DEMI_BOLD, italic)
    } else {
        (false, false)
    };
    (
        shared.as_slice().as_ptr() as usize,
        shared.len(),
        hint_style,
        bold,
        italic,
    )
}

/// System and application font cache database.
///
/// Discovers, loads, and caches font faces and raw SFNT buffers to avoid redundant disk I/O and
/// repeated font parsing.
pub struct FontDatabase {
    pub(super) cache: HashMap<String, SharedGlyphFace>,
    pub(super) raw_cache: HashMap<String, SharedFontData>,
    pub(super) file_cache: HashMap<PathBuf, SharedFontData>,
    pub(super) search_paths: Vec<PathBuf>,
    /// System faces discovered from `search_paths` (populated lazily).
    pub(super) system_faces: Option<Vec<FontFamilyInfo>>,
    /// Application-registered faces from [`FontDatabase::add_font_from_memory`].
    pub(super) application_faces: Vec<FontFamilyInfo>,
    /// Cached [`FontEngine`] instances keyed by requested family and style.
    pub(super) engines: HashMap<String, FontEngine>,
    /// Bounded strong-reference ring keeping the most recent in-memory faces alive across calls.
    pub(super) recent_memory_faces: Vec<SharedGlyphFace>,
    /// Weak cache of in-memory faces keyed by buffer address, length, and style parameters.
    pub(super) memory_faces: Vec<MemoryFaceEntry>,
    /// Memoized per-script Windows fallback lookups.
    #[cfg(windows)]
    fallback_memo: FallbackMemo,
    /// Fontconfig-backed family registry and script fallback state on Linux/Unix.
    #[cfg(all(unix, not(target_os = "macos")))]
    linux: linux::LinuxFonts,
}

/// Monotonic counter incremented whenever available fonts or global hinting/DPR settings change.
pub(super) static FONT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Returns the current font-set generation counter.
pub fn font_generation() -> u64 {
    FONT_GENERATION.load(Ordering::Acquire)
}

/// Application device pixel ratio stored as `f32::to_bits`.
static APPLICATION_DPR_BITS: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

/// Returns the recorded application device pixel ratio.
pub fn application_device_pixel_ratio() -> f32 {
    f32::from_bits(APPLICATION_DPR_BITS.load(Ordering::Relaxed))
}

/// Updates the application device pixel ratio and bumps [`font_generation`] if it changed.
pub fn set_application_device_pixel_ratio(dpr: f32) {
    let bits = dpr.to_bits();
    if APPLICATION_DPR_BITS.swap(bits, Ordering::Relaxed) != bits {
        FONT_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Returns `true` when the application device pixel ratio differs from `1.0` (fractional scale),
/// enabling sub-pixel glyph positioning and fractional advances in DirectWrite layout.
pub fn uses_directwrite_engine() -> bool {
    let dpr = f64::from(application_device_pixel_ratio());
    (dpr - 1.0).abs() * 1_000_000_000_000.0 > dpr.min(1.0).abs()
}

/// Returns `true` when text layout preserves fractional 26.6 advances and sub-pixel offsets rather
/// than rounding them to whole pixels.
///
/// CoreText on macOS always uses sub-pixel positioning; on other platforms this follows
/// [`uses_directwrite_engine`].
pub(crate) fn layout_has_subpixel_advances() -> bool {
    cfg!(target_os = "macos") || uses_directwrite_engine()
}

/// Glyph hinting style for rasterization and 26.6 fixed-point line metrics.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum HintStyle {
    /// Unhinted glyph outlines.
    HintNone = 0,
    /// Vertical / light hinting (fontconfig `hintslight`).
    #[default]
    HintLight = 1,
    /// Medium hinting (fontconfig `hintmedium`).
    HintMedium = 2,
    /// Full grid-fitted hinting (fontconfig `hintfull`).
    HintFull = 3,
}

static DEFAULT_HINT_STYLE: AtomicU8 = AtomicU8::new(initial_default_hint_style_u8());

const fn initial_default_hint_style_u8() -> u8 {
    if cfg!(target_os = "macos") {
        0
    } else if cfg!(windows) {
        3
    } else {
        1
    }
}

/// Returns the process-wide default hinting style.
///
/// Defaults to [`HintStyle::HintLight`] on Linux/Unix, [`HintStyle::HintFull`] on Windows, and
/// [`HintStyle::HintNone`] on macOS.
pub fn default_hint_style() -> HintStyle {
    match DEFAULT_HINT_STYLE.load(Ordering::Acquire) {
        0 => HintStyle::HintNone,
        1 => HintStyle::HintLight,
        2 => HintStyle::HintMedium,
        3 => HintStyle::HintFull,
        _ => HintStyle::HintLight,
    }
}

/// Sets the process-wide default hinting style and bumps [`font_generation`] on change.
pub fn set_default_hint_style(style: HintStyle) {
    if DEFAULT_HINT_STYLE.swap(style as u8, Ordering::AcqRel) != style as u8 {
        FONT_GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// Maps a [`HintingPreference`] to the effective [`HintStyle`] for face construction.
/// Only Linux/Unix FreeType backends vary face construction by hint style; Windows and macOS
/// share a single face across hinting preferences.
pub(crate) fn face_hint_style(preference: HintingPreference) -> HintStyle {
    if !cfg!(all(unix, not(target_os = "macos"))) {
        return HintStyle::default();
    }
    match preference {
        HintingPreference::PreferNoHinting => HintStyle::HintNone,
        HintingPreference::PreferVerticalHinting => HintStyle::HintLight,
        HintingPreference::PreferFullHinting => HintStyle::HintFull,
        HintingPreference::PreferDefaultHinting => default_hint_style(),
    }
}

/// Returns `true` when `font` uses sub-pixel glyph positioning and retains fractional 26.6
/// fixed-point line metrics rather than rounding them to whole pixels via [`LineMetrics::rounded`].
pub fn font_has_subpixel_positions(font: &Font) -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    match font.hinting_preference() {
        HintingPreference::PreferNoHinting | HintingPreference::PreferVerticalHinting => true,
        HintingPreference::PreferFullHinting => false,
        HintingPreference::PreferDefaultHinting => engine_has_subpixel_positions(),
    }
}

/// Returns `true` when the default font engine at the current device pixel ratio uses sub-pixel
/// glyph positions under default hinting preference.
pub fn engine_has_subpixel_positions() -> bool {
    cfg!(target_os = "macos")
        || uses_directwrite_engine()
        || matches!(
            default_hint_style(),
            HintStyle::HintNone | HintStyle::HintLight
        )
}

/// Process-wide font database shared across rendering and font-selection widgets.
static GLOBAL_FONT_DATABASE: Mutex<Option<FontDatabase>> = Mutex::new(None);

/// Executes `f` with exclusive access to the process-wide [`FontDatabase`], initializing it on
/// first use.
pub fn with_global_font_database<R>(f: impl FnOnce(&mut FontDatabase) -> R) -> R {
    let mut guard = GLOBAL_FONT_DATABASE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(guard.get_or_insert_with(FontDatabase::new))
}

/// Resolves the primary font engine and its platform fallback chain using the global database.
pub fn resolve_font_engines_global(font: &Font) -> Vec<FontEngine> {
    with_global_font_database(|db| db.resolve_font_engines(font))
}

/// Returns the primary face's [`LineMetrics`] and average character width at `font.size`, or
/// `(None, None)` if no face resolves.
pub fn primary_face_metrics(font: &Font) -> (Option<LineMetrics>, Option<f32>) {
    with_global_font_database(|db| match db.primary_face(font) {
        Some(face) => (
            face.line_metrics(font.size),
            face.average_char_width(font.size),
        ),
        None => (None, None),
    })
}

/// Returns the cap height in pixels of the face `font` resolves to.
pub fn primary_face_cap_height(font: &Font) -> Option<f32> {
    with_global_font_database(|db| {
        db.load_font_styled(&font.family, FaceStyle::of(font), font.style_hint)
            .and_then(|face| {
                face.cap_height(font.size)
                    .or_else(|| Some(face.metrics('H', font.size).height as f32))
            })
    })
}

/// Resolves the primary font engine and only the fallback engines required to cover `text`.
pub fn resolve_font_engines_for_text_global(font: &Font, text: &str) -> Vec<FontEngine> {
    with_global_font_database(|db| db.resolve_font_engines_for_text(font, text))
}

/// Returns the Windows substitute family name for `hint` when a requested family is unavailable.
#[cfg(windows)]
pub fn family_for_style_hint(hint: StyleHint) -> &'static str {
    match hint {
        StyleHint::Times => "Times New Roman",
        StyleHint::Courier | StyleHint::Monospace => "Courier New",
        StyleHint::Cursive => "Comic Sans MS",
        StyleHint::Fantasy => "Impact",
        StyleHint::OldEnglish => "Old English",
        StyleHint::Helvetica => "Arial",
        StyleHint::System | StyleHint::AnyStyle => "Tahoma",
    }
}

/// Returns the macOS substitute family name for `hint` when a requested family is unavailable.
#[cfg(target_os = "macos")]
pub fn family_for_style_hint(hint: StyleHint) -> Option<&'static str> {
    match hint {
        StyleHint::Helvetica => Some("Helvetica"),
        StyleHint::Times => Some("Times New Roman"),
        StyleHint::Monospace => Some("Menlo"),
        StyleHint::Cursive => Some("Apple Chancery"),
        StyleHint::Fantasy => Some("Zapfino"),
        StyleHint::Courier => Some("American Typewriter"),
        StyleHint::AnyStyle | StyleHint::System => Some(".AppleSystemUIFont"),
        StyleHint::OldEnglish => None,
    }
}

#[cfg(target_os = "macos")]
fn query_system_ui_font_path() -> Option<std::path::PathBuf> {
    #[link(name = "CoreText", kind = "framework")]
    unsafe extern "C" {
        fn CTFontCreateUIFontForLanguage(
            ui_type: i32,
            size: f64,
            language: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        fn CTFontCopyFontDescriptor(font: *const std::ffi::c_void) -> *const std::ffi::c_void;
        fn CTFontDescriptorCopyAttribute(
            descriptor: *const std::ffi::c_void,
            attribute: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        static kCTFontURLAttribute: *const std::ffi::c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFURLGetFileSystemRepresentation(
            url: *const std::ffi::c_void,
            resolve: u8,
            buffer: *mut u8,
            max_buf_len: isize,
        ) -> u8;
        fn CFRelease(cf: *const std::ffi::c_void);
    }

    // SAFETY: Standard CoreText/CoreFoundation calls to query kCTFontUIFontSystem (2) URL.
    unsafe {
        let font = CTFontCreateUIFontForLanguage(2, 0.0, std::ptr::null());
        if font.is_null() {
            return None;
        }
        let desc = CTFontCopyFontDescriptor(font);
        CFRelease(font);
        if desc.is_null() {
            return None;
        }
        let url = CTFontDescriptorCopyAttribute(desc, kCTFontURLAttribute);
        CFRelease(desc);
        if url.is_null() {
            return None;
        }
        let mut buf = vec![0u8; 1024];
        let ok = CFURLGetFileSystemRepresentation(url, 1, buf.as_mut_ptr(), 1024);
        CFRelease(url);
        if ok == 0 {
            return None;
        }
        let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
        let path_str = std::str::from_utf8(&buf[..len]).ok()?;
        Some(std::path::PathBuf::from(path_str))
    }
}

/// Maps `hint` to the corresponding fontconfig generic family name.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn fc_family_for_style_hint(hint: StyleHint) -> Option<&'static str> {
    match hint {
        StyleHint::Helvetica => Some("sans-serif"),
        StyleHint::Times => Some("serif"),
        StyleHint::Courier | StyleHint::Monospace => Some("monospace"),
        StyleHint::Cursive => Some("cursive"),
        StyleHint::Fantasy => Some("fantasy"),
        StyleHint::System | StyleHint::AnyStyle | StyleHint::OldEnglish => None,
    }
}

/// Returns the Linux/Unix substitute generic family name for `hint`.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn family_for_style_hint(hint: StyleHint) -> Option<&'static str> {
    fc_family_for_style_hint(hint)
}

/// Returns whether the fontconfig runtime library is available.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn is_fontconfig_available() -> bool {
    crate::text::fontconfig_ffi::is_available()
}

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;

/// Queries fontconfig fallback families for `family`, `italic`, and `hint` from the global
/// database.
#[cfg(all(test, unix, not(target_os = "macos")))]
pub(crate) fn query_fontconfig_fallbacks(
    family: &str,
    italic: bool,
    hint: StyleHint,
) -> Vec<String> {
    use crate::text::fontconfig_catalog::Slant;
    with_global_font_database(|db| {
        db.linux.registry(&db.search_paths).fallbacks_for_family(
            family,
            if italic { Slant::Italic } else { Slant::Normal },
            hint,
            "Zyyy",
        )
    })
}

impl FontDatabase {
    /// Creates a new [`FontDatabase`] configured with platform default search paths and preloads
    /// common system fonts.
    pub fn new() -> Self {
        let _t = crate::startup_trace::span(|| "FontDatabase::new".into());
        let mut search_paths = Vec::new();

        #[cfg(target_os = "windows")]
        {
            let fonts_dir = std::env::var("WINDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("C:\\Windows"))
                .join("Fonts");
            search_paths.push(fonts_dir);
        }

        #[cfg(not(target_os = "windows"))]
        {
            search_paths.push(PathBuf::from("/usr/share/fonts"));
            search_paths.push(PathBuf::from("/usr/local/share/fonts"));
            search_paths.push(PathBuf::from("/System/Library/Fonts"));
            search_paths.push(PathBuf::from("/Library/Fonts"));
            let home = std::env::var_os("HOME").map(PathBuf::from);
            match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
                Some(data) => search_paths.push(PathBuf::from(data).join("fonts")),
                None => {
                    if let Some(home) = &home {
                        search_paths.push(home.join(".local/share/fonts"));
                    }
                }
            }
            if let Some(home) = &home {
                search_paths.push(home.join(".fonts"));
                search_paths.push(home.join("Library/Fonts"));
            }
        }

        let mut db = Self {
            cache: HashMap::new(),
            raw_cache: HashMap::new(),
            file_cache: HashMap::new(),
            #[cfg(all(unix, not(target_os = "macos")))]
            linux: linux::LinuxFonts::new(search_paths.len()),
            search_paths,
            system_faces: None,
            application_faces: Vec::new(),
            engines: HashMap::new(),
            recent_memory_faces: Vec::new(),
            memory_faces: Vec::new(),
            #[cfg(windows)]
            fallback_memo: FallbackMemo::default(),
        };
        db.preload_default_fonts();
        db
    }

    /// Appends `path` to the font directory search list and invalidates cached directory scans.
    pub fn add_search_path<P: AsRef<Path>>(&mut self, path: P) {
        self.search_paths.push(path.as_ref().to_path_buf());
        self.system_faces = None;
        #[cfg(all(unix, not(target_os = "macos")))]
        self.linux.invalidate();
        FONT_GENERATION.fetch_add(1, Ordering::Relaxed);
    }

    /// Registers an in-memory font under `family` and returns its parsed face.
    pub fn add_font_from_memory(
        &mut self,
        family: &str,
        data: impl Into<SharedFontData>,
    ) -> Result<SharedGlyphFace, String> {
        let shared = data.into();
        let hint_style = face_hint_style(HintingPreference::PreferDefaultHinting);
        let font_arc = parse_face_with_hint_style(&shared, 0, hint_style)
            .map_err(|e| format!("Failed to parse font from memory: {e}"))?;
        self.memory_faces.push((
            memory_face_key(&shared, hint_style, 400, false),
            Arc::downgrade(&font_arc),
        ));
        let key = family.to_ascii_lowercase();
        let (fixed_pitch, weight, italic, stretch) =
            read_faces(&mut std::io::Cursor::new(shared.as_slice()))
                .first()
                .map(|face| (face.fixed_pitch, face.weight, face.italic, face.stretch))
                .unwrap_or((false, 400, false, 100));
        self.application_faces
            .retain(|face| !face.family.eq_ignore_ascii_case(family));
        self.application_faces.push(FontFamilyInfo {
            family: family.to_string(),
            path: None,
            face_index: 0,
            fixed_pitch,
            weight,
            italic,
            stretch,
        });
        self.cache.insert(key.clone(), Arc::clone(&font_arc));
        self.raw_cache.insert(key, shared);
        FONT_GENERATION.fetch_add(1, Ordering::Relaxed);
        Ok(font_arc)
    }

    /// Returns sorted, case-insensitively deduplicated family names of all known system and
    /// application fonts.
    pub fn families(&mut self) -> Vec<String> {
        #[cfg(all(unix, not(target_os = "macos")))]
        return self.registry_families();
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        self.collect_families(|_| true)
    }

    /// Returns sorted family names whose faces are all fixed-pitch.
    pub fn monospaced_families(&mut self) -> Vec<String> {
        let fixed = self.collect_families(|face| face.fixed_pitch);
        fixed
            .into_iter()
            .filter(|family| self.is_fixed_pitch(family))
            .collect()
    }

    /// Returns sorted family names that have at least one proportional face.
    pub fn proportional_families(&mut self) -> Vec<String> {
        self.collect_families(|face| !face.fixed_pitch)
    }

    /// Returns `true` if `family` (case-insensitive) is installed or registered.
    pub fn has_family(&mut self, family: &str) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        if self.registry_has_family(family) {
            return true;
        }
        self.faces()
            .any(|face| face.family.eq_ignore_ascii_case(family))
    }

    /// Returns `true` if every known face of `family` is fixed-pitch.
    pub fn is_fixed_pitch(&mut self, family: &str) -> bool {
        let mut found_any = false;
        for face in self.faces() {
            if face.family.eq_ignore_ascii_case(family) {
                if !face.fixed_pitch {
                    return false;
                }
                found_any = true;
            }
        }
        found_any
    }

    /// Iterates over all system and application faces, lazily populating the system index.
    pub(super) fn faces(&mut self) -> impl Iterator<Item = &FontFamilyInfo> {
        if self.system_faces.is_none() {
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                self.system_faces = Some(self.linux.registered_faces(&self.search_paths));
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            {
                self.system_faces = Some(scan_font_directories(&self.search_paths));
            }
        }
        self.system_faces
            .iter()
            .flatten()
            .chain(self.application_faces.iter())
    }

    pub(super) fn collect_families(
        &mut self,
        mut keep: impl FnMut(&FontFamilyInfo) -> bool,
    ) -> Vec<String> {
        let mut names: Vec<String> = self
            .faces()
            .filter(|face| keep(face))
            .map(|face| face.family.clone())
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
    }

    /// Loads the regular face of `family`, caching the result.
    pub fn load_font(&mut self, family: &str) -> Option<SharedGlyphFace> {
        self.load_font_styled(family, FaceStyle::regular(), StyleHint::AnyStyle)
    }

    /// Reads and caches the macOS system UI font data under a synthetic path key.
    #[cfg(target_os = "macos")]
    pub(super) fn get_system_ui_font_data(&mut self) -> Option<SharedFontData> {
        let canonical = std::path::PathBuf::from(".applesystemuifont");
        if let Some(shared) = self.file_cache.get(&canonical) {
            return Some(shared.clone());
        }
        let path = query_system_ui_font_path()
            .unwrap_or_else(|| std::path::PathBuf::from("/System/Library/Fonts/SFNS.ttf"));
        let data = SharedFontData::from_file(&path).ok()?;
        self.file_cache.insert(canonical, data.clone());
        Some(data)
    }

    /// Returns `true` if `name` refers to an installed system family or an application font.
    pub(super) fn is_installed_family(&mut self, name: &str) -> bool {
        #[cfg(windows)]
        if let Some(catalog) = crate::text::directwrite_catalog::catalog() {
            return catalog.family_traits(name).is_some()
                || self
                    .application_faces
                    .iter()
                    .any(|face| face.family.eq_ignore_ascii_case(name));
        }
        self.has_family(name)
    }

    /// Resolves a comma-separated CSS-style family list (e.g. `'Consolas', monospace`).
    /// Prefers the first listed non-generic name that is installed; if none is installed, falls
    /// back to the first non-generic name's substitute resolution.
    pub(super) fn load_first_listed(
        &mut self,
        family: &str,
        style: FaceStyle,
        hint: StyleHint,
    ) -> Option<(String, SharedGlyphFace)> {
        if !family.contains(',') {
            return None;
        }
        let names: Vec<&str> = family
            .split(',')
            .map(|name| name.trim().trim_matches('\'').trim_matches('"'))
            .filter(|name| {
                !(name.is_empty()
                    || name.eq_ignore_ascii_case("sans-serif")
                    || name.eq_ignore_ascii_case("monospace")
                    || name.eq_ignore_ascii_case("serif"))
            })
            .collect();
        for installed_only in [true, false] {
            for &name in &names {
                if installed_only && !self.is_installed_family(name) {
                    continue;
                }
                if let Some(face) = self.load_font_styled(name, style, hint) {
                    #[cfg(all(unix, not(target_os = "macos")))]
                    self.copy_resolved_family(
                        &style.cache_key(&name.to_ascii_lowercase(), hint),
                        style.cache_key(&family.to_ascii_lowercase(), hint),
                    );
                    return Some((name.to_owned(), face));
                }
            }
        }
        None
    }

    /// Loads the face of `family` closest to `style`, falling back to platform substitutes for `hint`
    /// if `family` is not present.
    pub fn load_font_styled(
        &mut self,
        family: &str,
        style: FaceStyle,
        hint: StyleHint,
    ) -> Option<SharedGlyphFace> {
        if let Some((_, face)) = self.load_first_listed(family, style, hint) {
            return Some(face);
        }

        let key = family.to_ascii_lowercase();
        let style_key = style.cache_key(&key, hint);
        if let Some(font) = self.cache.get(&style_key) {
            return Some(Arc::clone(font));
        }

        #[cfg(windows)]
        if let Some((raw_data, face)) = self.load_catalog_font(&key, style) {
            self.cache.insert(style_key.clone(), Arc::clone(&face));
            self.raw_cache.insert(style_key, raw_data);
            return Some(face);
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(found) = self.resolve_registered(family, style) {
            return Some(self.store_resolved(style_key, found));
        }

        #[cfg(not(all(unix, not(target_os = "macos"))))]
        if let Some((raw_data, face)) = self.find_and_load_font_file(&key, style) {
            self.cache.insert(style_key.clone(), Arc::clone(&face));
            self.raw_cache.insert(style_key, raw_data);
            return Some(face);
        }

        // Application fonts registered from memory carry a single buffer; re-parse for the
        // requested hint style and (on Windows) simulated weight/slant.
        if let Some(face) = self.cache.get(&key).cloned() {
            let raw = self.raw_cache.get(&key).cloned();
            let face = raw
                .as_ref()
                .and_then(|raw| self.memory_face(raw, style.hint_style, style.weight, style.italic))
                .unwrap_or(face);
            self.cache.insert(style_key.clone(), Arc::clone(&face));
            if let Some(raw) = raw {
                self.raw_cache.insert(style_key, raw);
            }
            return Some(face);
        }

        #[cfg(windows)]
        {
            let hint_family = family_for_style_hint(hint);
            let catalog = crate::text::directwrite_catalog::catalog();
            let list = catalog.map(|catalog| {
                windows_fallback_families(
                    catalog,
                    fallback_list_key(
                        hint,
                        style.italic,
                        crate::text::directwrite_catalog::supports_symbol(0),
                        "Zyyy",
                        unicode_script::Script::Common,
                    ),
                )
            });
            let listed = catalog
                .zip(list.as_deref())
                .into_iter()
                .flat_map(|(catalog, list)| list.iter(catalog));
            for substitute in std::iter::once(hint_family).chain(listed) {
                if key.eq_ignore_ascii_case(substitute) {
                    continue;
                }
                let Some(fallback) = self.load_font_styled(substitute, style, hint) else {
                    continue;
                };
                self.cache.insert(style_key.clone(), Arc::clone(&fallback));
                let sub_key = style.cache_key(&substitute.to_ascii_lowercase(), hint);
                if let Some(raw) = self.raw_cache.get(&sub_key).cloned() {
                    self.raw_cache.insert(style_key, raw);
                }
                return Some(fallback);
            }
        }

        #[cfg(target_os = "macos")]
        {
            if let Some(substitute) = family_for_style_hint(hint)
                && !key.eq_ignore_ascii_case(substitute)
                && let Some(fallback) = self.load_font_styled(substitute, style, hint)
            {
                self.cache.insert(style_key.clone(), Arc::clone(&fallback));
                let sub_key = style.cache_key(&substitute.to_ascii_lowercase(), hint);
                if let Some(raw) = self.raw_cache.get(&sub_key).cloned() {
                    self.raw_cache.insert(style_key, raw);
                }
                return Some(fallback);
            }

            if key == ".applesystemuifont"
                && let Some(sys_data) = self.get_system_ui_font_data()
                && let Ok(face) = crate::text::glyph_face::parse_system_ui_face(&sys_data)
            {
                self.cache.insert(style_key.clone(), Arc::clone(&face));
                self.raw_cache.insert(style_key, sys_data);
                return Some(face);
            }
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(found) = self.resolve_substitute(family, style, hint) {
            let own_key = style.cache_key(&found.family().to_ascii_lowercase(), hint);
            return Some(self.store_substitute(style_key, own_key, found));
        }

        #[cfg(not(windows))]
        {
            if key != "segoe ui"
                && key != "arial"
                && let Some(fallback) = self
                    .load_font_styled("segoe ui", style, hint)
                    .or_else(|| self.load_font_styled("arial", style, hint))
            {
                self.cache.insert(style_key.clone(), Arc::clone(&fallback));
                return Some(fallback);
            }
        }

        None
    }

    /// Returns the raw SFNT binary data of the regular face of `family`.
    pub fn get_raw_font_data(&mut self, family: &str) -> Option<SharedFontData> {
        self.get_raw_font_data_styled(family, FaceStyle::regular(), StyleHint::AnyStyle)
    }

    /// Returns the raw SFNT binary data of the face selected by [`load_font_styled`](Self::load_font_styled).
    pub fn get_raw_font_data_styled(
        &mut self,
        family: &str,
        style: FaceStyle,
        hint: StyleHint,
    ) -> Option<SharedFontData> {
        if let Some((name, _)) = self.load_first_listed(family, style, hint) {
            return self.get_raw_font_data_styled(&name, style, hint);
        }
        let key = style.cache_key(&family.to_ascii_lowercase(), hint);
        if let Some(data) = self.raw_cache.get(&key) {
            return Some(data.clone());
        }
        self.load_font_styled(family, style, hint);
        self.raw_cache.get(&key).cloned()
    }

    /// Returns the raw SFNT binary data for `path`, reading and caching it on first access.
    pub fn get_raw_font_data_by_path(&mut self, path: &Path) -> Option<SharedFontData> {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(data) = self.file_cache.get(&canonical) {
            return Some(data.clone());
        }
        if let Ok(shared) = SharedFontData::from_file(&canonical) {
            self.file_cache.insert(canonical, shared.clone());
            return Some(shared);
        }
        None
    }

    /// Returns the total byte count of all file buffers currently held in `file_cache`.
    pub fn total_raw_bytes(&self) -> usize {
        self.file_cache.values().map(|d| d.len()).sum()
    }

    /// Returns the number of distinct font files currently cached in `file_cache`.
    pub fn cached_files_count(&self) -> usize {
        self.file_cache.len()
    }

    /// Releases cached font buffers and faces that have no external strong references, returning the
    /// number of bytes freed from `file_cache`.
    pub fn cleanup_unused_fonts(&mut self) -> usize {
        self.engines.clear();
        self.recent_memory_faces.clear();
        let mut freed_bytes = 0;
        self.file_cache.retain(|_path, data| {
            if data.strong_count() <= 2 {
                freed_bytes += data.len();
                false
            } else {
                true
            }
        });
        self.raw_cache.retain(|_fam, data| data.strong_count() > 1);
        self.cache.retain(|_fam, font| Arc::strong_count(font) > 1);
        freed_bytes
    }

    /// Preloads the first available default UI/monospace font family.
    pub(super) fn preload_default_fonts(&mut self) {
        let default_families = ["segoe ui", "arial", "consolas"];
        for fam in &default_families {
            if let Some((raw_data, face)) = self.find_and_load_font_file(fam, FaceStyle::regular())
            {
                self.cache.insert((*fam).to_string(), face);
                self.raw_cache.insert((*fam).to_string(), raw_data);
                break;
            }
        }
    }

    /// Resolves `family_key` through the DirectWrite catalog and parses the matched face/instance.
    #[cfg(windows)]
    pub(super) fn load_catalog_font(
        &mut self,
        family_key: &str,
        style: FaceStyle,
    ) -> Option<(SharedFontData, SharedGlyphFace)> {
        let catalog = crate::text::directwrite_catalog::catalog()?;
        let source = catalog.resolve(family_key, style.weight, style.italic)?;
        let canonical = source
            .path
            .canonicalize()
            .unwrap_or_else(|_| source.path.clone());
        let shared = match self.file_cache.get(&canonical) {
            Some(shared) => shared.clone(),
            None => {
                let shared = load_system_font_file(&canonical).ok()?;
                self.file_cache.insert(canonical, shared.clone());
                shared
            }
        };
        let face = crate::text::glyph_face::parse_face_for_instance(
            &shared,
            source.face_index,
            style.hint_style,
            style.weight,
            style.italic,
            &source.axes,
        )
        .ok()?;
        Some((shared, face))
    }

    /// Searches `search_paths` for a font file matching `family_key` and `style`, reusing cached
    /// file buffers in `file_cache` when available.
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    pub(super) fn find_and_load_font_file(
        &mut self,
        family_key: &str,
        style: FaceStyle,
    ) -> Option<(SharedFontData, SharedGlyphFace)> {
        let _t = crate::startup_trace::span(|| format!("find_and_load_font_file({family_key:?})"));
        let regular_filenames: Vec<String> = match family_key {
            "segoe ui" => vec!["segoeui.ttf".into(), "SegoeUI.ttf".into()],
            "segoe ui symbol" => vec!["seguisym.ttf".into()],
            "segoe ui emoji" => vec!["seguiemj.ttf".into()],
            "arial" => vec!["arial.ttf".into(), "Arial.ttf".into()],
            "consolas" => vec![
                "consola.ttf".into(),
                "Consola.ttf".into(),
                "consolas.ttf".into(),
            ],
            "tahoma" => vec!["tahoma.ttf".into(), "Tahoma.ttf".into()],
            "courier new" => vec!["cour.ttf".into(), "Cour.ttf".into()],
            "times new roman" => vec!["times.ttf".into(), "Times.ttf".into()],
            "microsoft jhenghei" | "msjh" => vec![
                "msjh.ttc".into(),
                "msjh.ttf".into(),
                "msjhl.ttc".into(),
                "msjhbd.ttc".into(),
            ],
            "microsoft yahei" | "msyh" => vec![
                "msyh.ttc".into(),
                "msyh.ttf".into(),
                "msyhl.ttc".into(),
                "msyhbd.ttc".into(),
            ],
            "ms gothic" => vec!["msgothic.ttc".into(), "msgothic.ttf".into()],
            other => {
                let no_space = other.replace(' ', "");
                vec![
                    format!("{other}.ttf"),
                    format!("{other}.otf"),
                    format!("{no_space}.ttf"),
                    format!("{no_space}.otf"),
                ]
            }
        };

        let candidate_filenames: Vec<String> = if style.weight == 400 && !style.italic {
            regular_filenames
        } else {
            match known_styled_filenames(family_key, style) {
                Some(styled) => styled
                    .iter()
                    .map(|name| (*name).to_string())
                    .chain(regular_filenames)
                    .collect(),
                None => Vec::new(),
            }
        };

        for dir in &self.search_paths {
            for filename in &candidate_filenames {
                let file_path = dir.join(filename);
                if !file_path.is_file() {
                    continue;
                }
                let canonical = file_path
                    .canonicalize()
                    .unwrap_or_else(|_| file_path.clone());
                if let Some(shared) = self.file_cache.get(&canonical)
                    && let Ok(face) = parse_face_for_request(
                        shared,
                        0,
                        style.hint_style,
                        style.weight,
                        style.italic,
                    )
                {
                    return Some((shared.clone(), face));
                }
                let read = crate::startup_trace::span(|| format!("map {}", canonical.display()));
                if let Ok(shared) = load_system_font_file(&canonical) {
                    drop(read);
                    let _p = crate::startup_trace::span(|| {
                        format!(
                            "parse_face {} ({} KB)",
                            canonical.display(),
                            shared.len() / 1024
                        )
                    });
                    if let Ok(face) = parse_face_for_request(
                        &shared,
                        0,
                        style.hint_style,
                        style.weight,
                        style.italic,
                    ) {
                        self.file_cache.insert(canonical, shared.clone());
                        return Some((shared, face));
                    }
                }
            }
        }

        if self.system_faces.is_none() {
            let _t = crate::startup_trace::span(|| {
                format!("scan_font_directories (needed by {family_key:?})")
            });
            self.system_faces = Some(scan_font_directories(&self.search_paths));
        }
        let (face_path, face_index) = {
            let face = self
                .system_faces
                .as_ref()?
                .iter()
                .filter(|face| face.path.is_some() && face.family.eq_ignore_ascii_case(family_key))
                .min_by_key(|face| style.distance(face.weight, face.italic, face.stretch))?;
            (face.path.as_ref()?.clone(), face.face_index)
        };

        let canonical = face_path
            .canonicalize()
            .unwrap_or_else(|_| face_path.clone());

        if let Some(shared) = self.file_cache.get(&canonical) {
            let face = parse_face_for_request(
                shared,
                face_index,
                style.hint_style,
                style.weight,
                style.italic,
            )
            .ok()?;
            return Some((shared.clone(), face));
        }

        let _t = crate::startup_trace::span(|| {
            format!("map+parse (family index) {}", canonical.display())
        });
        let shared = load_system_font_file(&canonical).ok()?;
        let face = parse_face_for_request(
            &shared,
            face_index,
            style.hint_style,
            style.weight,
            style.italic,
        )
        .ok()?;
        self.file_cache.insert(canonical, shared.clone());
        Some((shared, face))
    }
}

#[cfg(windows)]
fn load_system_font_file(path: &Path) -> std::io::Result<SharedFontData> {
    // SAFETY: System/catalog font files are immutable; `from_file_mmap` opens with
    // `FILE_SHARE_READ` so concurrent writes are disallowed while the mapping is live.
    unsafe { SharedFontData::from_file_mmap(path) }
}

#[cfg(target_os = "macos")]
fn load_system_font_file(path: &Path) -> std::io::Result<SharedFontData> {
    SharedFontData::from_file(path)
}

impl Default for FontDatabase {
    fn default() -> Self {
        Self::new()
    }
}

mod resolve;
mod scan;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows_fallback;

#[allow(unused_imports)]
use scan::{preferred_family_name, read_faces, scan_font_directories};
#[cfg(windows)]
#[allow(unused_imports)]
use windows_fallback::{
    FallbackContext, FallbackMemo, FallbackPick, FallbackPickKey,
    compute_windows_fallback_families, extra_try_fonts, fallback_list_key,
    windows_fallback_families,
};
