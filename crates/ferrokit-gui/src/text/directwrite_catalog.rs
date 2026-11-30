// SPDX-License-Identifier: MIT OR Apache-2.0
//! The font families the DirectWrite font database knows, built the way it builds them
//! (`DirectWrite system font collection enumeration` and `family population`,
//! DirectWrite font database, with `style registration` of font database).
//!
//! DirectWrite's system font collection in the typographic family model holds one family per
//! typographic family name ("Segoe UI") with every face of it (Light, Semibold, ...). the catalog registers
//! each family under the names of its fonts: the typographic family name, the family name of the
//! font in the default locale and in English, and the GDI-compatible (`WIN32`) family name, which
//! is how "Segoe UI Semibold", "Arial Narrow" or "Calibri Light" become families of their own.
//! Each name's faces are registered with the style name, weight, slant and stretch DirectWrite
//! reports, and the writing systems the face's `OS/2` table claims. A request for a family name is
//! answered from that registry by `font style key` distance (`nearest style matching`).
//!
//! Not modelled: the raster ("bitmap") fonts the catalog adds through GDI (`GDI bitmap font enumeration`), and
//! fonts that DirectWrite does not read from a local file.

use crate::text::directwrite_face::{factory6, serialized};
use crate::text::font::StyleHint;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use unicode_script::{Script, UnicodeScript};
use windows::Win32::Globalization::GetUserDefaultLocaleName;
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::{BOOL, Interface, PCWSTR};

/// `font slant style`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StyleKind {
    Normal,
    Italic,
    Oblique,
}

/// Where a registered face can be found again: the family of the system collection and the
/// position in the font list `GetMatchingFonts` returns for it.
#[derive(Clone, Copy, Debug)]
struct FaceHandle {
    family: u32,
    font: u32,
}

/// A style of a family (`font style key`): the key the catalog matches a request against and the face.
#[derive(Clone, Debug)]
pub(crate) struct CatalogStyle {
    pub style_name: String,
    /// `CSS font weight`, the DirectWrite weight (1..=999).
    pub weight: u16,
    pub kind: StyleKind,
    /// `CSS font stretch` (100 unstretched, 0 for a stretch the catalog has no name for).
    pub stretch: u16,
    handle: FaceHandle,
}

/// A family of the registry (`font family record`).
#[derive(Clone, Debug, Default)]
pub(crate) struct CatalogFamily {
    pub name: String,
    pub styles: Vec<CatalogStyle>,
    /// `writing-system bitmask` bits the family supports.
    pub writing_systems: u64,
    pub color: bool,
    pub fixed_pitch: bool,
    /// `family populated flag`: a font was registered under the name.
    pub populated: bool,
}

/// What it takes to open a registered face.
#[derive(Clone, Debug)]
pub(crate) struct FaceSource {
    pub path: PathBuf,
    pub face_index: u32,
    /// The variation axes of a named instance of a variable font (`DWRITE_FONT_AXIS_TAG`, a
    /// little-endian tag, and its value); empty for a static font.
    pub axes: Vec<(u32, f32)>,
}

/// Everything the fallback family list of a script item depends on besides the registry itself
/// (`fallback family list(family, style, hint, script)` as `font_database::windows_fallback_families`
/// builds it): the style hint, whether the slant asked for is italic, whether the primary family
/// is a symbol font, whether the item is an emoji item, and the item script's writing system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FallbackListKey {
    pub hint: StyleHint,
    pub italic: bool,
    pub symbol_family: bool,
    pub emoji: bool,
    pub writing_system: usize,
}

/// The fallback family list of a [`FallbackListKey`]: the `head` (the emoji, style hint, user
/// language, emoji and symbol families that exist), then the families that support the writing
/// system of the key (`tail`, `platform fallback family list`'s own list).
///
/// The tail needs every family of the registry populated, which costs the face of every font
/// of the system to be opened. A caller walks the list in order and mostly stops inside the head,
/// so [`iter`](Self::iter) builds the tail when the walk reaches it, if the catalog is
/// independent (`Catalog::is_independent`); otherwise the tail is built with the head. The list
/// is the same either way.
pub(crate) struct FallbackList {
    head: Vec<String>,
    italic: bool,
    writing_system: usize,
    tail: OnceLock<Arc<[String]>>,
}

impl FallbackList {
    pub(crate) fn new(head: Vec<String>, key: FallbackListKey) -> Self {
        Self {
            head,
            italic: key.italic,
            writing_system: key.writing_system,
            tail: OnceLock::new(),
        }
    }

    /// The families of the database that support the writing system, populating every family
    /// the first time.
    pub(crate) fn tail(&self, catalog: &Catalog) -> &[String] {
        self.tail
            .get_or_init(|| catalog.families_for_writing_system(self.italic, self.writing_system))
    }

    /// The head, which `retain` filters (the entries that are not families of the database go).
    pub(crate) fn retain_head(&mut self, keep: impl FnMut(&String) -> bool) {
        self.head.retain(keep);
    }

    #[cfg(test)]
    pub(crate) fn head_len(&self) -> usize {
        self.head.len()
    }

    #[cfg(test)]
    pub(crate) fn tail_built(&self) -> bool {
        self.tail.get().is_some()
    }

    /// The families of the list in order; the tail is built once the head is used up.
    pub(crate) fn iter<'a>(&'a self, catalog: &'a Catalog) -> impl Iterator<Item = &'a str> + 'a {
        self.head.iter().map(String::as_str).chain(
            std::iter::once_with(move || self.tail(catalog))
                .flat_map(|tail| tail.iter().map(String::as_str)),
        )
    }
}

pub(crate) struct Catalog {
    collection: IDWriteFontCollection2,
    locales: Locales,
    /// The family of the collection that owns a name (`owning collection family map`).
    owners: HashMap<String, u32>,
    /// Whether populating a family registers only names that no other family of the collection
    /// mentions, so that the registry a family ends with does not depend on the order the
    /// families are populated in, and a family needs no other family populated before it.
    ///
    /// `populate` registers a font under the names `build` collects from the same fonts: the
    /// family names of the collection family it belongs to, and the font's `WIN32` family
    /// names. Where no name is mentioned by two collection families (case insensitively, the
    /// way the registry keys them), every family of the registry is registered by one
    /// `populate` run only, whichever order the runs come in, and a repeated run registers the
    /// same faces again. `build` also requires that every collection family has a name (so
    /// that `populate` never falls back to the name it was called for) and that the font list
    /// `populate` reads is as long as the one `build` read. When it is `false`, every list is
    /// built the way the catalog builds it, populating every family before it is used. That `populate`
    /// registers only names `build` collected is what
    /// `population_order_does_not_change_a_registered_family` checks on the system's fonts.
    independent: bool,
    /// The families registered so far, sorted by name, case insensitively
    /// (`sorted case-insensitive family table`); a family's styles appear when it is populated.
    registry: Mutex<Registry>,
    /// The fallback lists built so far (`cached fallback lists`). A list's head
    /// is fixed when it is built and its tail (the registry once every family is populated)
    /// when it is first needed; nothing outside this catalog enters the registry (application
    /// fonts are registered with the font database only), so a list never goes stale. Never held
    /// while a list is computed.
    fallback_lists: Mutex<HashMap<FallbackListKey, Arc<FallbackList>>>,
}

// SAFETY: `Send` requires that the value may move to another thread. `collection` is a
// DirectWrite object, which is not bound to its creating thread (see `Factory` in
// `directwrite_face.rs`), and every call on it is made under `DWRITE_LOCK` (`serialized`).
// The other fields are plain owned data.
unsafe impl Send for Catalog {}
// SAFETY: `Sync` requires that `&Catalog` may be used from several threads: `collection` is only
// used inside `serialized`, so DirectWrite never sees two threads at once; `registry` is behind a
// `Mutex`, and the rest is never mutated after `build` returns.
unsafe impl Sync for Catalog {}

static CATALOG: LazyLock<Option<Catalog>> = LazyLock::new(build);

/// The registry of the system's fonts, built on first use; `None` without DirectWrite.
pub(crate) fn catalog() -> Option<&'static Catalog> {
    CATALOG.as_ref()
}

impl Catalog {
    /// Populates the family `name` (once) the way `ensurePopulated` does, with the registry locked.
    fn ensure_populated(&self, registry: &mut Registry, name: &str) {
        let Some(index) = registry.find(name) else {
            return;
        };
        if registry.families[index].populated {
            return;
        }
        let spelling = registry.families[index].name.clone();
        if let Some(&owner) = self.owners.get(&spelling)
            && registry.populated_names.insert(spelling.clone())
        {
            serialized(|| populate(registry, &self.collection, owner, &spelling, &self.locales));
        }
    }

    /// The style of the family `name` a request of `weight` that is `italic` or not gets: the
    /// family is populated the first time it is asked for, then the style with the least distance
    /// wins (`nearest style matching`, the first one at a tie, in registration order).
    fn pick_style(&self, name: &str, weight: u16, italic: bool) -> Option<CatalogStyle> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_populated(&mut registry, name);
        let family = &registry.families[registry.find(name)?];
        if !family.populated {
            return None;
        }
        best_style(family, weight, italic).cloned()
    }

    /// The face for a request for the family `name` of `weight` that is `italic` or not.
    pub(crate) fn resolve(&self, name: &str, weight: u16, italic: bool) -> Option<FaceSource> {
        let style = self.pick_style(name, weight, italic)?;
        self.face_source(&style)
    }

    /// Whether a family called `name` has a font registered, and its `(fixed pitch, writing
    /// systems)`.
    pub(crate) fn family_traits(&self, name: &str) -> Option<(bool, u64)> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_populated(&mut registry, name);
        let family = &registry.families[registry.find(name)?];
        family
            .populated
            .then_some((family.fixed_pitch, family.writing_systems))
    }

    /// Whether the face a request of `weight`/`italic` gets from the family `name` has a glyph for
    /// `ch` (`IDWriteFont::HasCharacter`, what the engine's `glyphIndex` finds).
    pub(crate) fn covers(&self, name: &str, weight: u16, italic: bool, ch: char) -> bool {
        let Some(style) = self.pick_style(name, weight, italic) else {
            return false;
        };
        serialized(|| {
            let font = self.font_of(&style)?;
            // SAFETY: `font` is a live `IDWriteFont`; the call takes a code point.
            let has = unsafe { font.HasCharacter(ch as u32) };
            Some(has.is_ok_and(|b| b.as_bool()))
        })
        .unwrap_or(false)
    }

    /// `platform fallback family list`'s own list: every family that supports
    /// `writing_system` (any for 0), those with a style of the requested slant first
    /// (`Preferred`), the others after them (`Other`), each in the order of the database. Every
    /// family is populated first, as the loop of that function does.
    ///
    /// Built once per `(italic, writing_system)`: the first call populates every family, after
    /// which `populate` has nothing left to do (a family either has styles or has had its turn),
    /// so the registry, and with it the list, is the same on every later call.
    pub(crate) fn families_for_writing_system(
        &self,
        italic: bool,
        writing_system: usize,
    ) -> Arc<[String]> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = registry.writing_system_lists.get(&(italic, writing_system)) {
            return list.clone();
        }
        let list: Arc<[String]> = self
            .scan_writing_system(&mut registry, italic, writing_system)
            .into();
        registry
            .writing_system_lists
            .insert((italic, writing_system), list.clone());
        list
    }

    /// [`families_for_writing_system`](Self::families_for_writing_system) without the memo.
    fn scan_writing_system(
        &self,
        registry: &mut Registry,
        italic: bool,
        writing_system: usize,
    ) -> Vec<String> {
        let names: Vec<String> = registry.families.iter().map(|f| f.name.clone()).collect();
        for name in &names {
            self.ensure_populated(registry, name);
        }
        let (mut preferred, mut other) = (Vec::new(), Vec::new());
        for family in registry.families.iter().filter(|f| f.populated) {
            if writing_system != ws::ANY
                && !supports_writing_system(family.writing_systems, writing_system)
            {
                continue;
            }
            if family
                .styles
                .iter()
                .any(|s| (s.kind != StyleKind::Normal) == italic)
            {
                preferred.push(family.name.clone());
            } else {
                other.push(family.name.clone());
            }
        }
        preferred.extend(other);
        preferred
    }

    /// Whether the registry a family ends with is the same whatever order the families are
    /// populated in (see the field), which lets a fallback list leave its tail unbuilt until a
    /// caller walks that far.
    pub(crate) fn is_independent(&self) -> bool {
        self.independent
    }

    /// The fallback list of `key`, from `compute` the first time it is asked for. `compute` runs
    /// without any lock of the catalog held; two threads asking at once both compute the same
    /// list and the first one stored wins.
    pub(crate) fn fallback_list(
        &self,
        key: FallbackListKey,
        compute: impl FnOnce() -> FallbackList,
    ) -> Arc<FallbackList> {
        let cached = {
            let lists = self
                .fallback_lists
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            lists.get(&key).cloned()
        };
        if let Some(list) = cached {
            return list;
        }
        let list = Arc::new(compute());
        let mut lists = self
            .fallback_lists
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lists.entry(key).or_insert(list).clone()
    }

    /// The font of `style` (the caller holds the DirectWrite lock).
    fn font_of(&self, style: &CatalogStyle) -> Option<IDWriteFont> {
        // SAFETY: `self.collection` is a live collection; the index comes from this collection's
        // own enumeration (`build`).
        let family = unsafe { self.collection.GetFontFamily(style.handle.family) }.ok()?;
        matching_fonts(&family).and_then(|list|
            // SAFETY: `list` is live and the index is the position this list had at `build`.
            unsafe { list.GetFont(style.handle.font) }.ok())
    }

    /// The file, face index and variation axes of `style`.
    fn face_source(&self, style: &CatalogStyle) -> Option<FaceSource> {
        serialized(|| {
            let font = self.font_of(style)?;
            // SAFETY: `font` is a live `IDWriteFont`; the call takes no arguments.
            let face = unsafe { font.CreateFontFace() }.ok()?;
            let path = font_file_path(&face)?;
            // SAFETY: `face` is a live font face; the call takes no arguments.
            let face_index = unsafe { face.GetIndex() };
            Some(FaceSource {
                path,
                face_index,
                axes: axis_values(&face),
            })
        })
    }
}

/// Whether the writing system bits `systems` include `writing_system`, or for Chinese and
/// Japanese any of the three up to Japanese (`writing-system support check`).
fn supports_writing_system(systems: u64, writing_system: usize) -> bool {
    let last = if (ws::SIMPLIFIED_CHINESE..=ws::JAPANESE).contains(&writing_system) {
        ws::JAPANESE
    } else {
        writing_system
    };
    (writing_system..=last).any(|system| systems & (1 << system) != 0)
}

/// `writing-system mapping for Unicode script`: the first writing system of `script`, `Any` (0) for the
/// scripts none is for.
pub(crate) fn writing_system_for_script(script: Script) -> usize {
    WRITING_SYSTEMS
        .iter()
        .position(|spec| spec.script == script)
        .unwrap_or(ws::ANY)
}

/// `symbol writing-system bit` for the bits of a family.
pub(crate) fn supports_symbol(systems: u64) -> bool {
    systems & (1 << ws::SYMBOL) != 0
}

const SLANT_MISMATCH_PENALTY: i32 = 4096;

/// `nearest style matching` for a request of `weight` that is `italic` or not, whatever the stretch.
fn best_style(family: &CatalogFamily, weight: u16, italic: bool) -> Option<&CatalogStyle> {
    let mut best: Option<(&CatalogStyle, i32)> = None;
    for style in &family.styles {
        let mut distance = ((i32::from(weight) - i32::from(style.weight)) / 10).abs();
        if (style.kind != StyleKind::Normal) != italic {
            distance += SLANT_MISMATCH_PENALTY;
        }
        if best.is_none_or(|(_, d)| distance < d) {
            best = Some((style, distance));
        }
    }
    best.map(|(style, _)| style)
}

/// `GetMatchingFonts(REGULAR, NORMAL, NORMAL)` of the family, the list the catalog registers a family from.
fn matching_fonts(family: &IDWriteFontFamily2) -> Option<IDWriteFontList> {
    let family: &IDWriteFontFamily = family;
    // SAFETY: `family` is a live family; the arguments are plain enum values.
    unsafe {
        family.GetMatchingFonts(
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_FONT_STRETCH_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
        )
    }
    .ok()
}

/// The path of the local file `face` was read from.
fn font_file_path(face: &IDWriteFontFace) -> Option<PathBuf> {
    let mut count = 0u32;
    // SAFETY: `count` is a live local that receives the number of files; no array is passed.
    unsafe { face.GetFiles(&mut count, None) }.ok()?;
    let mut files: Vec<Option<IDWriteFontFile>> = vec![None; count as usize];
    // SAFETY: `files` holds `count` slots, which is what `GetFiles` is told to fill; `count` is a
    // live local.
    unsafe { face.GetFiles(&mut count, Some(files.as_mut_ptr())) }.ok()?;
    let file = files.into_iter().next()??;
    let mut key = std::ptr::null_mut();
    let mut key_size = 0u32;
    // SAFETY: `key` and `key_size` are live locals that receive the reference key; the key stays
    // owned by `file`, which outlives its use below.
    unsafe { file.GetReferenceKey(&mut key, &mut key_size) }.ok()?;
    // SAFETY: `file` is a live font file; the call takes no arguments.
    let loader = unsafe { file.GetLoader() }.ok()?;
    let local: IDWriteLocalFontFileLoader = loader.cast().ok()?;
    // SAFETY: `key` and `key_size` are what `GetReferenceKey` returned for this file.
    let length = unsafe { local.GetFilePathLengthFromKey(key, key_size) }.ok()?;
    let mut buffer = vec![0u16; length as usize + 1];
    // SAFETY: as above, and `buffer` has room for the path and its terminator.
    unsafe { local.GetFilePathFromKey(key, key_size, &mut buffer) }.ok()?;
    buffer.truncate(length as usize);
    Some(PathBuf::from(
        <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&buffer),
    ))
}

/// The axis values of a face of a variable font (a named instance), empty for any other.
fn axis_values(face: &IDWriteFontFace) -> Vec<(u32, f32)> {
    let Ok(face5) = face.cast::<IDWriteFontFace5>() else {
        return Vec::new();
    };
    // SAFETY: `face5` is a live interface of a live face; the call takes no arguments.
    let count = unsafe { face5.GetFontAxisValueCount() } as usize;
    let mut values = vec![DWRITE_FONT_AXIS_VALUE::default(); count];
    // SAFETY: `values` has `count` slots, the count the face just reported.
    if count == 0 || unsafe { face5.GetFontAxisValues(&mut values) }.is_err() {
        return Vec::new();
    }
    values.iter().map(|v| (v.axisTag.0, v.value)).collect()
}

/// The string of `names` for `locale` (a NUL-terminated UTF-16 locale name), or empty
/// (DirectWrite font catalog).
fn locale_string(names: &IDWriteLocalizedStrings, locale: &[u16]) -> String {
    let mut index = 0u32;
    let mut exists = BOOL(0);
    // SAFETY: `locale` is NUL terminated; `index` and `exists` are live locals used as
    // out-pointers.
    let found =
        unsafe { names.FindLocaleName(PCWSTR(locale.as_ptr()), &mut index, &mut exists) }.is_ok();
    if !found || !exists.as_bool() {
        return String::new();
    }
    // SAFETY: `index` was just returned by `FindLocaleName` for these strings.
    let Ok(length) = (unsafe { names.GetStringLength(index) }) else {
        return String::new();
    };
    if length == 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; length as usize + 1];
    // SAFETY: `buffer` has room for the string and its terminator, as `GetString` requires.
    if unsafe { names.GetString(index, &mut buffer) }.is_err() {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..length as usize])
}

/// A font's informational string `id` as strings in the default locale and in English.
fn informational(
    font: &IDWriteFont,
    id: DWRITE_INFORMATIONAL_STRING_ID,
    locales: &Locales,
) -> Option<(String, String)> {
    let mut names = None;
    let mut exists = BOOL(0);
    // SAFETY: `names` and `exists` are live locals used as out-pointers.
    unsafe { font.GetInformationalStrings(id, &mut names, &mut exists) }.ok()?;
    let names = names.filter(|_| exists.as_bool())?;
    Some(locales.both(&names))
}

/// The two locales the catalog registers names for.
struct Locales {
    default: Option<Vec<u16>>,
    english: Vec<u16>,
}

/// The language of the system as a HarfBuzz language (the catalog passes `QLocale().bcp47Name()`; the
/// Windows locale name of the user gives the same OpenType language tags, e.g. `zh-TW`).
pub(crate) fn system_language() -> Option<rustybuzz::Language> {
    static LANGUAGE: LazyLock<Option<rustybuzz::Language>> = LazyLock::new(|| {
        let locale = Locales::new().default?;
        let name = String::from_utf16_lossy(&locale);
        name.trim_end_matches('\0').parse().ok()
    });
    LANGUAGE.clone()
}

impl Locales {
    fn new() -> Self {
        let mut buffer = [0u16; 85];
        // SAFETY: `buffer` has the `LOCALE_NAME_MAX_LENGTH` (85) elements the call may write.
        let length = unsafe { GetUserDefaultLocaleName(&mut buffer) };
        Self {
            default: (length > 0).then(|| buffer[..length as usize].to_vec()),
            english: "en-us\0".encode_utf16().collect(),
        }
    }

    /// `(default locale string, English string)` of `names`.
    fn both(&self, names: &IDWriteLocalizedStrings) -> (String, String) {
        (
            self.default
                .as_deref()
                .map_or_else(String::new, |locale| locale_string(names, locale)),
            locale_string(names, &self.english),
        )
    }
}

/// `CSS font stretch` for a DirectWrite stretch.
fn stretch_of(stretch: DWRITE_FONT_STRETCH) -> u16 {
    match stretch {
        DWRITE_FONT_STRETCH_ULTRA_CONDENSED => 50,
        DWRITE_FONT_STRETCH_EXTRA_CONDENSED => 62,
        DWRITE_FONT_STRETCH_CONDENSED => 75,
        DWRITE_FONT_STRETCH_SEMI_CONDENSED => 87,
        DWRITE_FONT_STRETCH_NORMAL => 100,
        DWRITE_FONT_STRETCH_SEMI_EXPANDED => 112,
        DWRITE_FONT_STRETCH_EXPANDED => 125,
        DWRITE_FONT_STRETCH_EXTRA_EXPANDED => 150,
        DWRITE_FONT_STRETCH_ULTRA_EXPANDED => 200,
        _ => 0,
    }
}

fn kind_of(style: DWRITE_FONT_STYLE) -> StyleKind {
    match style {
        DWRITE_FONT_STYLE_OBLIQUE => StyleKind::Oblique,
        DWRITE_FONT_STYLE_ITALIC => StyleKind::Italic,
        _ => StyleKind::Normal,
    }
}

/// What `registerFont` is given.
struct Registration {
    family: String,
    style_name: String,
    weight: u16,
    kind: StyleKind,
    stretch: u16,
    fixed_pitch: bool,
    color: bool,
    writing_systems: u64,
    handle: FaceHandle,
}

/// The registry while it is built: families sorted by lower-cased name.
#[derive(Default)]
struct Registry {
    families: Vec<CatalogFamily>,
    /// The names `populate` has run for.
    populated_names: HashSet<String>,
    /// `families_for_writing_system` per `(italic, writing system)`.
    writing_system_lists: HashMap<(bool, usize), Arc<[String]>>,
}

impl Registry {
    /// The family called `name`, case insensitively, if one was registered.
    fn find(&self, name: &str) -> Option<usize> {
        let key = name.to_lowercase();
        self.families
            .binary_search_by(|f| f.name.to_lowercase().cmp(&key))
            .ok()
    }

    /// `family lookup or insertion`.
    fn family_index(&mut self, name: &str) -> usize {
        let key = name.to_lowercase();
        match self
            .families
            .binary_search_by(|f| f.name.to_lowercase().cmp(&key))
        {
            Ok(index) => index,
            Err(index) => {
                self.families.insert(
                    index,
                    CatalogFamily {
                        name: name.to_string(),
                        ..CatalogFamily::default()
                    },
                );
                index
            }
        }
    }

    /// `style registration`: a style with the same key and style name keeps its place and gets the
    /// new face.
    fn register(&mut self, registration: Registration) {
        let index = self.family_index(&registration.family);
        let family = &mut self.families[index];
        family.fixed_pitch = registration.fixed_pitch;
        family.color = registration.color;
        family.writing_systems |= registration.writing_systems;
        family.populated = true;
        let style = CatalogStyle {
            style_name: registration.style_name,
            weight: registration.weight,
            kind: registration.kind,
            stretch: registration.stretch,
            handle: registration.handle,
        };
        match family.styles.iter_mut().find(|s| {
            s.style_name == style.style_name
                && s.weight == style.weight
                && s.kind == style.kind
                && s.stretch == style.stretch
        }) {
            Some(existing) => *existing = style,
            None => family.styles.push(style),
        }
    }
}

/// `system font collection enumeration` followed by `family population` of every family, in the order Qt's
/// fallback search does it (`platform fallback family list`).
fn build() -> Option<Catalog> {
    let factory = factory6()?;
    serialized(|| {
        // SAFETY: `factory` is a live `IDWriteFactory6`; the arguments are plain values.
        let collection =
            unsafe { factory.GetSystemFontCollection(false, DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC) }
                .ok()?;
        let locales = Locales::new();
        let mut registry = Registry::default();
        // The family of the collection that owns a name (`owning collection family map`).
        let mut owners: HashMap<String, u32> = HashMap::new();
        let mut registered: HashSet<String> = HashSet::new();
        // Whether populating one family can change nothing another family's registration
        // depends on (see `Catalog::independent`): every name is mentioned by one collection
        // family only, every family has a name of its own, and the font list `populate` reads
        // is as long as the one this loop reads.
        let independent = Cell::new(true);
        let mut owner_of: HashMap<String, u32> = HashMap::new();

        // SAFETY: `collection` is live; the call takes no arguments.
        let count = unsafe { collection.GetFontFamilyCount() };
        for index in 0..count {
            // SAFETY: `index` is below the family count just read.
            let Ok(family) = (unsafe { collection.GetFontFamily(index) }) else {
                continue;
            };
            let mut register_family = |name: &str| {
                if name.is_empty() {
                    return;
                }
                if *owner_of.entry(name.to_lowercase()).or_insert(index) != index {
                    independent.set(false);
                }
                if !registered.insert(name.to_string()) {
                    return;
                }
                registry.family_index(name);
                owners.insert(name.to_string(), index);
            };
            let mut named = false;
            // SAFETY: `family` is a live family; the call takes no arguments.
            if let Ok(names) = unsafe { family.GetFamilyNames() } {
                let (default, english) = locales.both(&names);
                named = !default.is_empty() || !english.is_empty();
                register_family(&default);
                register_family(&english);
            }
            // SAFETY: as above.
            let fonts = unsafe { family.GetFontCount() };
            let listed = matching_fonts(&family).map(|list|
                // SAFETY: `list` is live; the call takes no arguments.
                unsafe { list.GetFontCount() });
            if !named || listed != Some(fonts) {
                independent.set(false);
            }
            for font_index in 0..fonts {
                // SAFETY: `font_index` is below the font count just read.
                let Ok(font) = (unsafe { family.GetFont(font_index) }) else {
                    continue;
                };
                // `collectAdditionalNames`: GDI family, typographic family.
                let font: &IDWriteFont = &font;
                for id in [
                    DWRITE_INFORMATIONAL_STRING_WIN32_FAMILY_NAMES,
                    DWRITE_INFORMATIONAL_STRING_TYPOGRAPHIC_FAMILY_NAMES,
                ] {
                    if let Some((default, english)) = informational(font, id, &locales) {
                        register_family(&english);
                        register_family(&default);
                    }
                }
            }
        }

        Some(Catalog {
            collection,
            locales,
            owners,
            independent: independent.get(),
            registry: Mutex::new(registry),
            fallback_lists: Mutex::new(HashMap::new()),
        })
    })
}

/// `family population`: registers the fonts of the owning typographic family under all
/// their names.
fn populate(
    registry: &mut Registry,
    collection: &IDWriteFontCollection2,
    owner: u32,
    family_name: &str,
    locales: &Locales,
) {
    // SAFETY: `owner` is an index this collection gave out while it was enumerated.
    let Ok(family) = (unsafe { collection.GetFontFamily(owner) }) else {
        return;
    };
    let Some(list) = matching_fonts(&family) else {
        return;
    };
    // SAFETY: `list` is live; the call takes no arguments.
    let fonts = unsafe { list.GetFontCount() };
    for position in 0..fonts {
        // SAFETY: `position` is below the font count just read.
        let Ok(font) = (unsafe { list.GetFont(position) }) else {
            continue;
        };
        let Ok(font2) = font.cast::<IDWriteFont2>() else {
            continue;
        };
        let (mut default_family, mut english_family) = (String::new(), String::new());
        let (mut default_gdi, mut english_gdi) = (String::new(), String::new());
        // SAFETY: `font2` is a live font; the call takes no arguments.
        if let Ok(font_family) = unsafe { font2.GetFontFamily() }
            // SAFETY: `font_family` is live; the call takes no arguments.
            && let Ok(names) = unsafe { font_family.GetFamilyNames() }
        {
            (default_family, english_family) = locales.both(&names);
        }
        if let Some(names) = informational(
            &font,
            DWRITE_INFORMATIONAL_STRING_WIN32_FAMILY_NAMES,
            locales,
        ) {
            (default_gdi, english_gdi) = names;
        }
        if default_family.is_empty()
            && english_family.is_empty()
            && english_gdi.is_empty()
            && default_gdi.is_empty()
        {
            english_family = family_name.to_string();
        }
        // SAFETY: `font2` is a live font; the calls take no arguments.
        let (weight, kind, stretch, fixed_pitch, color) = unsafe {
            (
                font2.GetWeight().0,
                kind_of(font2.GetStyle()),
                stretch_of(font2.GetStretch()),
                font2.IsMonospacedFont().as_bool(),
                font2.IsColorFont().as_bool(),
            )
        };
        // SAFETY: `font` is a live font; the call takes no arguments.
        let Ok(face) = (unsafe { font.CreateFontFace() }) else {
            continue;
        };
        let writing_systems = face_writing_systems(&face);
        let handle = FaceHandle {
            family: owner,
            font: position,
        };
        let mut register = |family: &str, style_name: &str| {
            registry.register(Registration {
                family: family.to_string(),
                style_name: style_name.to_string(),
                weight: weight.clamp(0, i32::from(u16::MAX)) as u16,
                kind,
                stretch,
                fixed_pitch,
                color,
                writing_systems,
                handle,
            });
        };
        // The standard face names.
        // SAFETY: `font2` is a live font; the call takes no arguments.
        if let Ok(names) = unsafe { font2.GetFaceNames() } {
            let (default_style, english_style) = locales.both(&names);
            register(&english_family, &english_style);
            if !default_family.is_empty() && default_family != english_family {
                register(&default_family, &default_style);
            }
        }
        // The GDI compatible names, when they differ from the main ones.
        if !default_gdi.is_empty() || !english_gdi.is_empty() {
            let Some((default_gdi_style, english_gdi_style)) = informational(
                &font,
                DWRITE_INFORMATIONAL_STRING_WIN32_SUBFAMILY_NAMES,
                locales,
            ) else {
                continue;
            };
            if !english_gdi.is_empty() && english_gdi != english_family {
                register(&english_gdi, &english_gdi_style);
            }
            if !default_gdi.is_empty()
                && default_gdi != english_gdi
                && default_gdi != default_family
            {
                register(&default_gdi, &default_gdi_style);
            }
        }
    }
}

/// `writing-system bitmask` indices.
mod ws {
    pub const ANY: usize = 0;
    pub const LATIN: usize = 1;
    pub const GREEK: usize = 2;
    pub const CYRILLIC: usize = 3;
    pub const HEBREW: usize = 5;
    pub const ARABIC: usize = 6;
    pub const THAI: usize = 19;
    pub const SIMPLIFIED_CHINESE: usize = 25;
    pub const TRADITIONAL_CHINESE: usize = 26;
    pub const JAPANESE: usize = 27;
    pub const KOREAN: usize = 28;
    pub const VIETNAMESE: usize = 29;
    pub const SYMBOL: usize = 30;
    pub const COUNT: usize = 34;
}

struct WritingSystemSpec {
    unicode_bit: Option<u8>,
    script: Script,
}

const fn ws_spec(unicode_bit: Option<u8>, script: Script) -> WritingSystemSpec {
    WritingSystemSpec {
        unicode_bit,
        script,
    }
}

/// OpenType `OS/2` Unicode range bit (when determined by Unicode range rather than code page) and
/// primary Unicode script for each writing system index.
const WRITING_SYSTEMS: [WritingSystemSpec; ws::COUNT] = [
    ws_spec(None, Script::Common),         // Any
    ws_spec(Some(0), Script::Latin),       // Latin
    ws_spec(Some(7), Script::Greek),       // Greek
    ws_spec(Some(9), Script::Cyrillic),    // Cyrillic
    ws_spec(Some(10), Script::Armenian),   // Armenian
    ws_spec(Some(11), Script::Hebrew),     // Hebrew
    ws_spec(Some(13), Script::Arabic),     // Arabic
    ws_spec(Some(71), Script::Syriac),     // Syriac
    ws_spec(Some(72), Script::Thaana),     // Thaana
    ws_spec(Some(15), Script::Devanagari), // Devanagari
    ws_spec(Some(16), Script::Bengali),    // Bengali
    ws_spec(Some(17), Script::Gurmukhi),   // Gurmukhi
    ws_spec(Some(18), Script::Gujarati),   // Gujarati
    ws_spec(Some(19), Script::Oriya),      // Oriya
    ws_spec(Some(20), Script::Tamil),      // Tamil
    ws_spec(Some(21), Script::Telugu),     // Telugu
    ws_spec(Some(22), Script::Kannada),    // Kannada
    ws_spec(Some(23), Script::Malayalam),  // Malayalam
    ws_spec(Some(73), Script::Sinhala),    // Sinhala
    ws_spec(Some(24), Script::Thai),       // Thai
    ws_spec(Some(25), Script::Lao),        // Lao
    ws_spec(Some(70), Script::Tibetan),    // Tibetan
    ws_spec(Some(74), Script::Myanmar),    // Myanmar
    ws_spec(Some(26), Script::Georgian),   // Georgian
    ws_spec(Some(80), Script::Khmer),      // Khmer
    ws_spec(None, Script::Han),            // SimplifiedChinese
    ws_spec(None, Script::Han),            // TraditionalChinese
    ws_spec(None, Script::Han),            // Japanese
    ws_spec(Some(56), Script::Hangul),     // Korean
    ws_spec(Some(0), Script::Latin),       // Vietnamese
    ws_spec(None, Script::Common),         // Symbol
    ws_spec(Some(78), Script::Ogham),      // Ogham
    ws_spec(Some(79), Script::Runic),      // Runic
    ws_spec(Some(14), Script::Nko),        // Nko
];

/// `OpenType OS/2 Unicode/codepage writing-system bitmask` for the `OS/2` unicode and code page
/// ranges.
fn writing_systems_from_bits(unicode_range: [u32; 4], code_page_range: [u32; 2]) -> u64 {
    let mut systems = 0u64;
    let mut has_script = false;
    for (index, spec) in WRITING_SYSTEMS.iter().enumerate() {
        if let Some(bit_idx) = spec.unicode_bit
            && unicode_range[usize::from(bit_idx / 32)] & (1 << (bit_idx & 31)) != 0
        {
            systems |= 1 << index;
            has_script = true;
        }
    }
    let code_page = |bits: u32| code_page_range[0] & bits != 0;
    // The `CsbBits`: Latin1 0, CentralEurope 1, Turkish 4, Baltic 7, Cyrillic 2, Greek 3, Hebrew 5,
    // Arabic 6, Vietnamese 8, SimplifiedChinese 18, TraditionalChinese 20, Thai 16, Japanese 17,
    // Korean 19, KoreanJohab 21, Symbol 31.
    for (bits, system) in [
        ((1 << 0) | (1 << 1) | (1 << 4) | (1 << 7), ws::LATIN),
        (1 << 2, ws::CYRILLIC),
        (1 << 3, ws::GREEK),
        (1 << 5, ws::HEBREW),
        (1 << 6, ws::ARABIC),
        (1 << 16, ws::THAI),
        (1 << 8, ws::VIETNAMESE),
        (1 << 18, ws::SIMPLIFIED_CHINESE),
        (1 << 20, ws::TRADITIONAL_CHINESE),
        (1 << 17, ws::JAPANESE),
        ((1 << 19) | (1 << 21), ws::KOREAN),
    ] {
        if code_page(bits) {
            systems |= 1 << system;
            has_script = true;
        }
    }
    if code_page_range[0] & (1 << 31) != 0 {
        systems = 0;
        has_script = false;
    }
    if !has_script {
        systems |= 1 << ws::SYMBOL;
    }
    systems
}

/// DirectWrite font catalog: from the `OS/2` table, else from the
/// first character of each Unicode range the face covers.
fn face_writing_systems(face: &IDWriteFontFace) -> u64 {
    let mut systems = 1u64 << ws::ANY;
    let Ok(face1) = face.cast::<IDWriteFontFace1>() else {
        return systems;
    };
    let mut data = std::ptr::null_mut();
    let mut size = 0u32;
    let mut context = std::ptr::null_mut();
    let mut exists = BOOL(0);
    let tag = u32::from_le_bytes(*b"OS/2");
    // SAFETY: the out-pointers are live locals; a table found is released below, before `data`
    // goes out of use.
    let found =
        unsafe { face.TryGetFontTable(tag, &mut data, &mut size, &mut context, &mut exists) }
            .is_ok()
            && exists.as_bool();
    if found {
        let table = if !data.is_null() && size > 0 {
            // SAFETY: `TryGetFontTable` reported `size` (> 0) readable bytes at non-null `data`,
            // valid until `ReleaseFontTable`.
            unsafe { std::slice::from_raw_parts(data.cast::<u8>(), size as usize) }
        } else {
            &[]
        };
        systems = if table.len() >= 86 {
            let be = |at: usize| {
                u32::from_be_bytes([table[at], table[at + 1], table[at + 2], table[at + 3]])
            };
            writing_systems_from_bits([be(42), be(46), be(50), be(54)], [be(78), be(82)])
        } else {
            0
        };
        // SAFETY: `context` is the one `TryGetFontTable` returned for this table.
        unsafe { face.ReleaseFontTable(context) };
        return systems;
    }
    let mut count = 0u32;
    // SAFETY: a null range array with a zero count asks for the number of ranges.
    unsafe { face1.GetUnicodeRanges(None, &mut count) }.ok();
    if count > 0 {
        let mut ranges = vec![DWRITE_UNICODE_RANGE::default(); count as usize];
        // SAFETY: `ranges` has `count` slots.
        if unsafe { face1.GetUnicodeRanges(Some(&mut ranges), &mut count) }.is_ok() {
            for range in &ranges[..count as usize] {
                let script = char::from_u32(range.first).map(|c| c.script());
                let system = script.and_then(|script| {
                    WRITING_SYSTEMS
                        .iter()
                        .position(|spec| spec.script == script)
                });
                if let Some(system) = system.filter(|&s| s > ws::ANY && s < ws::COUNT) {
                    systems |= 1 << system;
                }
            }
        }
    }
    systems
}

/// A catalog that populated every family in the order of the registry, the way the loop does
/// before it lists anything, and lists every fallback list that way (`independent` off): the
/// reference the deferred population is compared with.
#[cfg(test)]
pub(crate) fn eager_catalog() -> Option<Catalog> {
    let mut catalog = build()?;
    catalog.independent = false;
    let mut registry = catalog.registry.lock().unwrap_or_else(|e| e.into_inner());
    catalog.scan_writing_system(&mut registry, false, ws::ANY);
    drop(registry);
    Some(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list of writing-system families is scanned once per `(italic, writing system)`, and what
    /// is remembered is what a scan of the registry, which the first one populated, gives.
    #[test]
    fn writing_system_lists_are_built_once_and_equal_a_fresh_scan() {
        let Some(catalog) = catalog() else {
            return;
        };
        for (italic, system) in [
            (false, ws::ANY),
            (true, ws::ANY),
            (false, ws::LATIN),
            (false, ws::TRADITIONAL_CHINESE),
            (true, ws::JAPANESE),
        ] {
            let first = catalog.families_for_writing_system(italic, system);
            let again = catalog.families_for_writing_system(italic, system);
            assert!(Arc::ptr_eq(&first, &again), "{italic} {system}");
            let mut registry = catalog.registry.lock().unwrap_or_else(|e| e.into_inner());
            let fresh = catalog.scan_writing_system(&mut registry, italic, system);
            assert_eq!(&*first, fresh.as_slice(), "{italic} {system}");
        }
        assert!(
            !catalog
                .families_for_writing_system(false, ws::ANY)
                .is_empty()
        );
    }

    /// A fallback list is computed for the first request of a key only, and the same list answers
    /// every later one.
    #[test]
    fn fallback_lists_are_computed_once_per_key() {
        let Some(catalog) = catalog() else {
            return;
        };
        let key = FallbackListKey {
            hint: StyleHint::Fantasy,
            italic: true,
            symbol_family: true,
            emoji: false,
            // The last writing system: no other test asks for this key.
            writing_system: ws::COUNT - 1,
        };
        let head = |list: &FallbackList| list.head.clone();
        let first = catalog.fallback_list(key, || {
            FallbackList::new(vec!["A".to_string(), "B".to_string()], key)
        });
        let again = catalog.fallback_list(key, || panic!("computed twice"));
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(head(&first), ["A", "B"]);
        let other = FallbackListKey { emoji: true, ..key };
        let other = catalog.fallback_list(other, || FallbackList::new(vec!["C".to_string()], key));
        assert_eq!(head(&other), ["C"]);
    }

    fn fingerprint(catalog: &Catalog) -> Vec<String> {
        let registry = catalog.registry.lock().unwrap_or_else(|e| e.into_inner());
        registry
            .families
            .iter()
            .map(|f| {
                let styles: Vec<String> = f
                    .styles
                    .iter()
                    .map(|s| {
                        format!(
                            "{:?}/{}/{:?}/{}/{}.{}",
                            s.style_name,
                            s.weight,
                            s.kind,
                            s.stretch,
                            s.handle.family,
                            s.handle.font
                        )
                    })
                    .collect();
                format!(
                    "{:?} ws={:#x} color={} fixed={} populated={} {}",
                    f.name,
                    f.writing_systems,
                    f.color,
                    f.fixed_pitch,
                    f.populated,
                    styles.join(";")
                )
            })
            .collect()
    }

    /// Populating the families in another order, or only some of them, registers the families
    /// the same: what the family `name` ends with is what populating every family in the order of
    /// the registry leaves it, for every family of this system's fonts.
    #[test]
    fn population_order_does_not_change_a_registered_family() {
        let (Some(eager), Some(lazy)) = (eager_catalog(), build()) else {
            return;
        };
        if !lazy.independent {
            // Nothing is deferred on this system's fonts: every list populates everything first.
            return;
        }
        // Every family of the registry holds the faces of the collection family that owns its
        // name and of no other one, which is why the order cannot matter.
        {
            let registry = eager.registry.lock().unwrap_or_else(|e| e.into_inner());
            for family in registry.families.iter().filter(|f| f.populated) {
                let owner = eager.owners[&family.name];
                for style in &family.styles {
                    assert_eq!(style.handle.family, owner, "{}", family.name);
                }
            }
        }
        // The other order: last family first, each asked for by its own name.
        let names: Vec<String> = {
            let registry = lazy.registry.lock().unwrap_or_else(|e| e.into_inner());
            registry
                .families
                .iter()
                .rev()
                .map(|f| f.name.clone())
                .collect()
        };
        for name in &names {
            lazy.family_traits(name);
        }
        assert_eq!(fingerprint(&eager), fingerprint(&lazy));
        for name in &names {
            for weight in (100..=900).step_by(100) {
                for italic in [false, true] {
                    assert_eq!(
                        eager
                            .pick_style(name, weight, italic)
                            .map(|s| s.handle.font),
                        lazy.pick_style(name, weight, italic).map(|s| s.handle.font),
                        "{name} {weight} {italic}"
                    );
                }
            }
        }
        for italic in [false, true] {
            for system in 0..ws::COUNT {
                assert_eq!(
                    eager.families_for_writing_system(italic, system),
                    lazy.families_for_writing_system(italic, system),
                    "{italic} {system}"
                );
            }
        }
    }

    /// A catalog that populates only the families asked for gives a family the face and the
    /// traits the catalog that populated all of them gives it, whatever was asked before.
    #[test]
    fn a_family_populated_alone_equals_the_eager_one() {
        let (Some(eager), Some(lazy)) = (eager_catalog(), build()) else {
            return;
        };
        if !lazy.independent {
            return;
        }
        for name in [
            "Segoe UI",
            "Segoe UI Semibold",
            "Consolas",
            "Arial",
            "Arial Narrow",
            "Microsoft YaHei",
            "Segoe UI Emoji",
            "Segoe UI Symbol",
            "Segoe Fluent Icons",
            "A Family That Is Not Installed",
        ] {
            assert_eq!(
                eager.family_traits(name),
                lazy.family_traits(name),
                "{name}"
            );
            for (weight, italic) in [(400, false), (700, false), (400, true), (300, false)] {
                let source = |catalog: &Catalog| {
                    catalog
                        .resolve(name, weight, italic)
                        .map(|s| (s.path, s.face_index, s.axes))
                };
                assert_eq!(source(&eager), source(&lazy), "{name} {weight} {italic}");
            }
        }
        // Only what was asked for has been populated.
        let populated = lazy
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .families
            .iter()
            .filter(|f| f.populated)
            .count();
        let total = lazy
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .families
            .len();
        assert!(populated < total, "{populated} of {total}");
    }
}
