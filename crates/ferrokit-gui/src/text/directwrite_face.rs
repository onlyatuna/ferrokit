// SPDX-License-Identifier: MIT OR Apache-2.0
//! Windows DirectWrite glyph rasterization and metrics backend.

use crate::text::font::SharedFontData;
use crate::text::glyph_face::{
    DEMI_BOLD, GlyphFace, GlyphMetrics, LineMetrics, subpixel_bucket_offset,
};
use crate::text::outline_face::OutlineFace;
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::{LazyLock, Mutex};
use windows::Win32::Graphics::DirectWrite::*;
use windows::core::{BOOL, Interface};

/// Global lock serializing all DirectWrite COM factory, face, and rasterization calls.
static DWRITE_LOCK: Mutex<()> = Mutex::new(());

/// Executes `f` while holding the global DirectWrite serialization lock.
pub(crate) fn serialized<R>(f: impl FnOnce() -> R) -> R {
    let _guard = DWRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

struct Factory {
    base: IDWriteFactory,
    factory2: IDWriteFactory2,
    loader: IDWriteInMemoryFontFileLoader,
    bgr: bool,
}

// SAFETY: DirectWrite factory and in-memory loader COM interfaces are thread-safe,
// and all accesses and reference-count operations in this module are serialized
// through `DWRITE_LOCK`.
unsafe impl Send for Factory {}
// SAFETY: Same as `Send` — all DirectWrite COM operations are serialized under `DWRITE_LOCK`.
unsafe impl Sync for Factory {}

fn init_factory() -> Option<Factory> {
    // SAFETY: `DWriteCreateFactory` initializes a shared DirectWrite factory COM object
    // with no borrowed pointers; subsequent COM calls operate on valid owned interfaces
    // returned by DirectWrite.
    unsafe {
        let factory5: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let loader = factory5.CreateInMemoryFontFileLoader().ok()?;
        let loader_base: IDWriteFontFileLoader = loader.cast().ok()?;
        factory5.RegisterFontFileLoader(&loader_base).ok()?;
        let base: IDWriteFactory = factory5.cast().ok()?;
        let factory2: IDWriteFactory2 = factory5.cast().ok()?;
        let bgr = base
            .CreateRenderingParams()
            .is_ok_and(|params| params.GetPixelGeometry() == DWRITE_PIXEL_GEOMETRY_BGR);
        Some(Factory {
            base,
            factory2,
            loader,
            bgr,
        })
    }
}

static FACTORY: LazyLock<Option<Factory>> = LazyLock::new(init_factory);

/// Returns whether the DirectWrite factory initialized successfully on this system.
pub fn is_available() -> bool {
    FACTORY.is_some()
}

/// Queries the shared factory for `IDWriteFactory6` if supported by the OS.
pub(crate) fn factory6() -> Option<IDWriteFactory6> {
    let factory = FACTORY.as_ref()?;
    serialized(|| factory.base.cast::<IDWriteFactory6>().ok())
}

const SUBPIXEL_COUNT_CACHE_LIMIT: usize = 256;

/// Returns `true` when the OpenType `maxp` table indicates TrueType hinting instructions.
fn maxp_has_hinting(maxp: Option<&[u8]>) -> bool {
    let Some(data) = maxp else {
        return false;
    };
    if data.len() < 28 {
        return false;
    }
    let version = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    if version == 0x0001_0000 {
        u16::from_be_bytes([data[26], data[27]]) > 0
    } else {
        true
    }
}

/// Parses `(rangeMaxPPEM, rangeGaspBehavior)` pairs from an OpenType `gasp` table.
fn gasp_ranges(gasp: Option<&[u8]>) -> Vec<(u16, u16)> {
    let Some(data) = gasp else {
        return Vec::new();
    };
    if data.len() <= 4 {
        return Vec::new();
    }
    let count = usize::from(u16::from_be_bytes([data[2], data[3]]));
    let Some(needed) = count.checked_mul(4).and_then(|n| n.checked_add(4)) else {
        return Vec::new();
    };
    if data.len() < needed {
        return Vec::new();
    }
    (0..count)
        .map(|i| {
            let off = 4 + i * 4;
            let max_ppem = u16::from_be_bytes([data[off], data[off + 1]]);
            let behavior = u16::from_be_bytes([data[off + 2], data[off + 3]]);
            (max_ppem, behavior)
        })
        .collect()
}

/// Determines whether symmetric ClearType antialiasing should be used for `size`.
fn symmetric_antialiasing(size: f32, has_hinting: bool, gasp: &[(u16, u16)]) -> bool {
    for &(max_ppem, behavior) in gasp {
        if f32::from(max_ppem) >= size {
            return (behavior & 0x8) != 0;
        }
    }
    size > 16.0 || !has_hinting
}

/// Computes the DirectWrite simulation flags required for the requested weight and italic style.
fn requested_simulations(
    weight: u16,
    italic: bool,
    face_weight: DWRITE_FONT_WEIGHT,
    face_style: DWRITE_FONT_STYLE,
) -> DWRITE_FONT_SIMULATIONS {
    let mut simulations = DWRITE_FONT_SIMULATIONS_NONE;
    if weight >= DEMI_BOLD && face_weight.0 < i32::from(DEMI_BOLD) {
        simulations |= DWRITE_FONT_SIMULATIONS_BOLD;
    }
    if italic && face_style == DWRITE_FONT_STYLE_NORMAL {
        simulations |= DWRITE_FONT_SIMULATIONS_OBLIQUE;
    }
    simulations
}

/// DirectWrite-backed font face providing ClearType rasterization and layout metrics.
pub struct DirectWriteFace {
    // Declared before `base` so `Drop` releases the COM face under `DWRITE_LOCK`
    // before `base` drops the backing `SharedFontData`.
    face: ManuallyDrop<IDWriteFontFace>,
    base: OutlineFace,
    upem: f32,
    face_index: u32,
    simulations: DWRITE_FONT_SIMULATIONS,
    axes: Vec<(u32, f32)>,
    symbol_cmap: bool,
    has_hinting: bool,
    gasp: Vec<(u16, u16)>,
    subpixel_counts: Mutex<HashMap<(u32, u32), i64>>,
}

// SAFETY: DirectWrite COM face calls and final release are serialized via `DWRITE_LOCK`;
// `base` (`OutlineFace`) and `subpixel_counts` (`Mutex<HashMap<_, _>>`) are `Send`.
unsafe impl Send for DirectWriteFace {}
// SAFETY: All DirectWrite COM interactions are serialized via `DWRITE_LOCK` and
// mutable state (`subpixel_counts`) is guarded by a `Mutex`.
unsafe impl Sync for DirectWriteFace {}

impl Drop for DirectWriteFace {
    fn drop(&mut self) {
        // SAFETY: `self.face` is initialized and never taken elsewhere; releasing it
        // under `DWRITE_LOCK` ensures thread-safe COM teardown while `self.base` still
        // keeps the backing `SharedFontData` alive.
        serialized(|| unsafe { ManuallyDrop::drop(&mut self.face) });
    }
}

impl DirectWriteFace {
    /// Creates a `DirectWriteFace` for `face_index` with default weight (400) and upright style.
    pub fn new(data: SharedFontData, face_index: u32) -> Result<Self, String> {
        Self::for_request(data, face_index, 400, false)
    }

    /// Creates a `DirectWriteFace` for `face_index` with the requested weight and italic style.
    pub fn for_request(
        data: SharedFontData,
        face_index: u32,
        weight: u16,
        italic: bool,
    ) -> Result<Self, String> {
        Self::for_instance(data, face_index, weight, italic, &[])
    }

    /// Creates a `DirectWriteFace` for `face_index`, applying variable-font `axes` and style simulations.
    pub fn for_instance(
        data: SharedFontData,
        face_index: u32,
        weight: u16,
        italic: bool,
        axes: &[(u32, f32)],
    ) -> Result<Self, String> {
        let base = OutlineFace::new(data.clone(), face_index)?;
        let factory = FACTORY
            .as_ref()
            .ok_or_else(|| "DirectWrite is unavailable".to_string())?;

        type FaceInit = (
            IDWriteFontFace,
            f32,
            DWRITE_FONT_SIMULATIONS,
            Vec<(u32, f32)>,
        );
        let (face, upem, simulations, effective_axes) = serialized(
            || -> Result<FaceInit, String> {
                // SAFETY: `data` is kept alive by `base` for the lifetime of the created
                // `IDWriteFontFace` (which is dropped before `base` in `DirectWriteFace::drop`),
                // and `factory` outlives all faces for the process lifetime.
                let file = unsafe {
                    factory.loader.CreateInMemoryFontFileReference(
                        &factory.base,
                        data.as_slice().as_ptr() as *const c_void,
                        data.len() as u32,
                        None::<&windows::core::IUnknown>,
                    )
                }
                .map_err(|e| format!("CreateInMemoryFontFileReference failed: {e}"))?;

                let mut supported = BOOL::default();
                let mut file_type = DWRITE_FONT_FILE_TYPE_UNKNOWN;
                let mut face_type = DWRITE_FONT_FACE_TYPE_UNKNOWN;
                let mut faces = 0u32;
                // SAFETY: `file` is a valid `IDWriteFontFile` and all output pointers are valid.
                unsafe {
                    file.Analyze(
                        &mut supported,
                        &mut file_type,
                        Some(&mut face_type),
                        &mut faces,
                    )
                }
                .map_err(|e| format!("IDWriteFontFile::Analyze failed: {e}"))?;

                if !supported.as_bool() || face_index >= faces {
                    return Err(format!(
                        "DirectWrite unsupported font or invalid face index {face_index} (faces: {faces})"
                    ));
                }

                // SAFETY: `file` is valid and `face_index < faces` was verified above.
                let mut face = unsafe {
                    factory.base.CreateFontFace(
                        face_type,
                        &[Some(file.clone())],
                        face_index,
                        DWRITE_FONT_SIMULATIONS_NONE,
                    )
                }
                .map_err(|e| format!("CreateFontFace failed: {e}"))?;

                let mut effective_axes = Vec::new();
                if !axes.is_empty() {
                    let values: Vec<DWRITE_FONT_AXIS_VALUE> = axes
                        .iter()
                        .map(|&(axis_tag, value)| DWRITE_FONT_AXIS_VALUE {
                            axisTag: DWRITE_FONT_AXIS_TAG(axis_tag),
                            value,
                        })
                        .collect();
                    if let Ok(face5) = face.cast::<IDWriteFontFace5>()
                        && let Ok(resource) = {
                            // SAFETY: `face5` is a valid `IDWriteFontFace5` queried from `face`.
                            unsafe { face5.GetFontResource() }
                        }
                        && let Ok(instanced) = {
                            // SAFETY: `values` slice is valid for the duration of `CreateFontFace`.
                            unsafe {
                                resource.CreateFontFace(DWRITE_FONT_SIMULATIONS_NONE, &values)
                            }
                        }
                        && let Ok(instanced_face) = instanced.cast::<IDWriteFontFace>()
                    {
                        face = instanced_face;
                        effective_axes = axes.to_vec();
                    }
                }

                let mut simulations = DWRITE_FONT_SIMULATIONS_NONE;
                if (weight >= DEMI_BOLD || italic)
                    && let Ok(face3) = face.cast::<IDWriteFontFace3>()
                {
                    // SAFETY: `face3` is a valid `IDWriteFontFace3` queried from `face`.
                    let (face_weight, face_style) =
                        unsafe { (face3.GetWeight(), face3.GetStyle()) };
                    simulations = requested_simulations(weight, italic, face_weight, face_style);
                    if simulations != DWRITE_FONT_SIMULATIONS_NONE {
                        effective_axes.clear();
                        // SAFETY: Recreating the face with the requested simulation flags using
                        // the validated `file`, `face_type`, and `face_index`.
                        face = unsafe {
                            factory.base.CreateFontFace(
                                face_type,
                                &[Some(file)],
                                face_index,
                                simulations,
                            )
                        }
                        .map_err(|e| format!("CreateFontFace with simulations failed: {e}"))?;
                    }
                }

                let mut fm = DWRITE_FONT_METRICS::default();
                // SAFETY: `face` is a valid `IDWriteFontFace` and `fm` is writable.
                unsafe { face.GetMetrics(&mut fm) };
                let upem = fm.designUnitsPerEm as f32;

                Ok((face, upem, simulations, effective_axes))
            },
        )?;

        let symbol_cmap = base.has_symbol_cmap();
        let has_hinting = maxp_has_hinting(base.sfnt_table(b"maxp"));
        let gasp = gasp_ranges(base.sfnt_table(b"gasp"));

        Ok(Self {
            face: ManuallyDrop::new(face),
            base,
            upem,
            face_index,
            simulations,
            axes: effective_axes,
            symbol_cmap,
            has_hinting,
            gasp,
            subpixel_counts: Mutex::new(HashMap::new()),
        })
    }

    fn subpixel_dx(subpixel: i32) -> f32 {
        subpixel as f32 / 64.0
    }

    fn rendering_mode(
        &self,
        size: f32,
        scale: f32,
    ) -> (DWRITE_RENDERING_MODE, DWRITE_MEASURING_MODE) {
        let scaled = (scale - 1.0).abs() > f32::EPSILON;
        if scaled && size <= 16.0 {
            (DWRITE_RENDERING_MODE_NATURAL, DWRITE_MEASURING_MODE_NATURAL)
        } else if scaled || symmetric_antialiasing(size, self.has_hinting, &self.gasp) {
            (
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
            )
        } else {
            (
                DWRITE_RENDERING_MODE_GDI_CLASSIC,
                DWRITE_MEASURING_MODE_GDI_CLASSIC,
            )
        }
    }

    fn rasterize_texture(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        dx: f32,
    ) -> Option<(GlyphMetrics, Vec<u8>)> {
        let factory = FACTORY.as_ref()?;
        let (mode, measuring) = self.rendering_mode(size, scale);
        let advance = self.base.metrics_indexed(glyph_id, size * scale);
        let blank = GlyphMetrics {
            advance_width: advance.advance_width,
            advance_height: advance.advance_height,
            ..GlyphMetrics::default()
        };

        let rendered = serialized(|| {
            let glyph_index = glyph_id;
            let glyph_advance = 0.0f32;
            let glyph_offset = DWRITE_GLYPH_OFFSET::default();
            let mut run = DWRITE_GLYPH_RUN {
                fontFace: ManuallyDrop::new(Some((*self.face).clone())),
                fontEmSize: size,
                glyphCount: 1,
                glyphIndices: &glyph_index,
                glyphAdvances: &glyph_advance,
                glyphOffsets: &glyph_offset,
                isSideways: BOOL(0),
                bidiLevel: 0,
            };
            let transform = DWRITE_MATRIX {
                m11: scale,
                m12: 0.0,
                m21: 0.0,
                m22: scale,
                dx,
                dy: 0.0,
            };

            // SAFETY: `run` points to stack-local single-glyph arrays valid for the call,
            // and `run.fontFace` is a valid cloned `IDWriteFontFace` released immediately below.
            let analysis = unsafe {
                factory.factory2.CreateGlyphRunAnalysis(
                    &run,
                    Some(&transform),
                    mode,
                    measuring,
                    DWRITE_GRID_FIT_MODE_DEFAULT,
                    DWRITE_TEXT_ANTIALIAS_MODE_CLEARTYPE,
                    0.0,
                    0.0,
                )
            };
            // SAFETY: `run.fontFace` was cloned above and must be released under `DWRITE_LOCK`.
            drop(unsafe { ManuallyDrop::take(&mut run.fontFace) });

            let analysis = analysis.ok()?;
            // SAFETY: `analysis` is a valid `IDWriteGlyphRunAnalysis`.
            let bounds =
                unsafe { analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) }.ok()?;
            let width = (bounds.right - bounds.left).max(0) as usize;
            let height = (bounds.bottom - bounds.top).max(0) as usize;
            if width == 0
                || height == 0
                || crate::text::glyph_face::exceeds_glyph_budget(width, height)
            {
                return Some(None);
            }

            let mut texture = vec![0u8; width * height * 3];
            // SAFETY: `texture` has exact length `width * height * 3` matching `bounds`
            // for `DWRITE_TEXTURE_CLEARTYPE_3x1`.
            unsafe {
                analysis.CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut texture)
            }
            .ok()?;

            Some(Some((bounds.left, bounds.bottom, width, height, texture)))
        })?;

        let Some((left, bottom, width, height, mut texture)) = rendered else {
            return Some((blank, Vec::new()));
        };

        if factory.bgr {
            for pixel in texture.as_chunks_mut::<3>().0 {
                pixel.swap(0, 2);
            }
        }

        Some((
            GlyphMetrics {
                xmin: left,
                ymin: -bottom,
                width,
                height,
                ..blank
            },
            texture,
        ))
    }

    fn subpixel_count(&self, glyph_id: u16, size: f32, scale: f32) -> i64 {
        let key = (size.to_bits(), scale.to_bits());
        {
            let cache = self
                .subpixel_counts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&count) = cache.get(&key) {
                return count;
            }
        }

        if self.base.glyph_outline(glyph_id, size).is_none() {
            return 0;
        }

        let mut distinct: Vec<(usize, usize, Vec<u8>)> = Vec::with_capacity(12);
        for i in 0..12 {
            let offset = (f64::from(i) / 12.0 * 64.0).trunc() as i32;
            if let Some((metrics, texture)) =
                self.rasterize_texture(glyph_id, size, scale, Self::subpixel_dx(offset))
            {
                let entry = (metrics.width, metrics.height, texture);
                if !distinct.contains(&entry) {
                    distinct.push(entry);
                }
            }
        }

        let count = distinct.len() as i64;
        let mut cache = self
            .subpixel_counts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= SUBPIXEL_COUNT_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(key, count);
        count
    }

    fn design_to_logical(&self, design: i32, size: f32) -> f32 {
        ((f64::from(design) / f64::from(self.upem) * f64::from(size) * 64.0).trunc() / 64.0) as f32
    }

    fn design_metrics(&self, glyph_id: u16) -> Option<DWRITE_GLYPH_METRICS> {
        let mut metric = DWRITE_GLYPH_METRICS::default();
        // SAFETY: `self.face` is valid and `glyph_id`/`metric` point to stack locals of length 1.
        serialized(|| unsafe {
            self.face
                .GetDesignGlyphMetrics(&glyph_id, 1, &mut metric, false)
        })
        .ok()?;
        Some(metric)
    }

    /// Returns the DirectWrite or GDI-compatible layout advance width in logical pixels.
    pub fn layout_advance_width(
        &self,
        glyph_id: u16,
        size: f32,
        direct_write: bool,
    ) -> Option<f32> {
        if self.upem <= 0.0 {
            return None;
        }
        let metric = if direct_write {
            self.design_metrics(glyph_id)?
        } else {
            let (mode, _) = self.rendering_mode(size, 1.0);
            let natural = mode == DWRITE_RENDERING_MODE_NATURAL
                || mode == DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC;
            let mut metric = DWRITE_GLYPH_METRICS::default();
            // SAFETY: `self.face` is valid and `glyph_id`/`metric` point to stack locals of length 1.
            serialized(|| unsafe {
                self.face.GetGdiCompatibleGlyphMetrics(
                    size,
                    1.0,
                    None,
                    natural,
                    &glyph_id,
                    1,
                    &mut metric,
                    false,
                )
            })
            .ok()?;
            metric
        };
        Some(self.design_to_logical(metric.advanceWidth as i32, size))
    }
}

impl GlyphFace for DirectWriteFace {
    fn glyph_index(&self, ch: char) -> u16 {
        if self.symbol_cmap {
            let code_point = ch as u32;
            let mut glyph = 0u16;
            // SAFETY: `self.face` is valid and `code_point`/`glyph` point to stack locals of length 1.
            let ok =
                serialized(|| unsafe { self.face.GetGlyphIndices(&code_point, 1, &mut glyph) })
                    .is_ok();
            if ok { glyph } else { 0 }
        } else {
            self.base.glyph_index(ch)
        }
    }

    fn line_metrics(&self, px: f32) -> Option<LineMetrics> {
        if self.base.sfnt_table(b"EBLC").is_some()
            || self.base.sfnt_table(b"CBLC").is_some()
            || self.base.sfnt_table(b"bdat").is_some()
        {
            if self.upem <= 0.0 {
                return None;
            }
            let mut fm = DWRITE_FONT_METRICS::default();
            // SAFETY: `self.face` is valid and `fm` is writable.
            serialized(|| unsafe { self.face.GetMetrics(&mut fm) });
            return Some(LineMetrics {
                ascent: self.design_to_logical(i32::from(fm.ascent), px),
                descent: self.design_to_logical(i32::from(fm.descent), px),
                leading: self.design_to_logical(i32::from(fm.lineGap), px),
                unrounded: true,
            });
        }
        self.base.line_metrics(px)
    }

    fn average_char_width(&self, px: f32) -> Option<f32> {
        if self.simulations == DWRITE_FONT_SIMULATIONS_NONE
            && self.axes.is_empty()
            && !self.symbol_cmap
        {
            self.base.x_advance(px)
        } else {
            if self.upem <= 0.0 {
                return None;
            }
            let glyph_id = self.glyph_index('x');
            let metric = self.design_metrics(glyph_id)?;
            Some(self.design_to_logical(metric.advanceWidth as i32, px))
        }
    }

    fn cap_height(&self, px: f32) -> Option<f32> {
        self.base.cap_height(px)
    }

    fn glyph_outline(&self, glyph_id: u16, px: f32) -> Option<tiny_skia::Path> {
        self.base.glyph_outline(glyph_id, px)
    }

    fn metrics_indexed(&self, glyph_id: u16, px: f32) -> GlyphMetrics {
        self.base.metrics_indexed(glyph_id, px)
    }

    fn rasterize_indexed(&self, glyph_id: u16, px: f32) -> (GlyphMetrics, Vec<u8>) {
        self.rasterize_scaled(glyph_id, px, 1.0)
    }

    fn rasterize_scaled(&self, glyph_id: u16, size: f32, scale: f32) -> (GlyphMetrics, Vec<u8>) {
        self.rasterize_subpixel(glyph_id, size, scale, 0)
    }

    fn rasterize_lcd_scaled(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
    ) -> Option<(GlyphMetrics, Vec<u8>)> {
        self.rasterize_lcd_subpixel(glyph_id, size, scale, 0)
    }

    fn supports_horizontal_subpixel_positions(&self) -> bool {
        crate::text::font_database::uses_directwrite_engine()
    }

    fn subpixel_position(&self, glyph_id: u16, size: f32, scale: f32, x: i64) -> i32 {
        subpixel_bucket_offset(x, self.subpixel_count(glyph_id, size, scale))
    }

    fn rasterize_subpixel(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        subpixel: i32,
    ) -> (GlyphMetrics, Vec<u8>) {
        if size <= 0.0 || scale <= 0.0 {
            return (GlyphMetrics::default(), Vec::new());
        }
        match self.rasterize_texture(glyph_id, size, scale, Self::subpixel_dx(subpixel)) {
            Some((metrics, texture)) => {
                let alpha: Vec<u8> = texture
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|p| {
                        ((u32::from(p[0]) * 11 + u32::from(p[1]) * 16 + u32::from(p[2]) * 5) / 32)
                            as u8
                    })
                    .collect();
                (metrics, alpha)
            }
            None => self.base.rasterize_indexed(glyph_id, size * scale),
        }
    }

    fn rasterize_lcd_subpixel(
        &self,
        glyph_id: u16,
        size: f32,
        scale: f32,
        subpixel: i32,
    ) -> Option<(GlyphMetrics, Vec<u8>)> {
        if size <= 0.0 || scale <= 0.0 {
            return None;
        }
        self.rasterize_texture(glyph_id, size, scale, Self::subpixel_dx(subpixel))
    }

    fn layout_advance_width(&self, glyph_id: u16, size: f32, direct_write: bool) -> Option<f32> {
        Self::layout_advance_width(self, glyph_id, size, direct_write)
    }

    fn right_side_bearing(&self, glyph_id: u16, size: f32) -> Option<f32> {
        if self.simulations == DWRITE_FONT_SIMULATIONS_NONE && self.axes.is_empty() {
            self.base.right_side_bearing(glyph_id, size)
        } else {
            if self.upem <= 0.0 {
                return None;
            }
            let metric = self.design_metrics(glyph_id)?;
            Some(self.design_to_logical(metric.rightSideBearing, size))
        }
    }

    fn face_index(&self) -> u32 {
        self.face_index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;

    fn oracle_font() -> SharedFontData {
        let bytes: &'static [u8] = include_bytes!("../../tests/data/oracle_text.ttf");
        SharedFontData::from_arc(Arc::from(bytes.to_vec()))
    }

    #[test]
    fn maxp_has_hinting_parses_versions_and_instruction_size() {
        assert!(!maxp_has_hinting(None));
        assert!(!maxp_has_hinting(Some(&[0u8; 27])));

        let mut v1_no_hint = vec![0u8; 28];
        v1_no_hint[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        v1_no_hint[26..28].copy_from_slice(&0u16.to_be_bytes());
        assert!(!maxp_has_hinting(Some(&v1_no_hint)));

        let mut v1_hint = v1_no_hint;
        v1_hint[26..28].copy_from_slice(&12u16.to_be_bytes());
        assert!(maxp_has_hinting(Some(&v1_hint)));

        let mut cff = vec![0u8; 28];
        cff[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes());
        assert!(maxp_has_hinting(Some(&cff)));
    }

    #[test]
    fn gasp_ranges_parses_valid_and_rejects_truncated() {
        assert!(gasp_ranges(None).is_empty());
        assert!(gasp_ranges(Some(&[0, 1, 0, 1])).is_empty());
        // Claims 2 ranges (8 bytes needed after header) but only provides 4.
        assert!(gasp_ranges(Some(&[0, 1, 0, 2, 0, 8, 0, 2])).is_empty());

        let valid = [
            0, 1, 0, 2, // version=1, numRanges=2
            0, 8, 0, 0x0A, // max_ppem=8, behavior=0x0A
            0xFF, 0xFF, 0, 0x07, // max_ppem=65535, behavior=0x07
        ];
        assert_eq!(gasp_ranges(Some(&valid)), vec![(8, 0x0A), (65535, 0x07)]);
    }

    #[test]
    fn symmetric_antialiasing_respects_gasp_and_defaults() {
        assert!(!symmetric_antialiasing(12.0, true, &[]));
        assert!(symmetric_antialiasing(12.0, false, &[]));
        assert!(symmetric_antialiasing(17.0, true, &[]));

        let gasp = [(8, 0x02), (16, 0x08)];
        assert!(!symmetric_antialiasing(8.0, false, &gasp));
        assert!(symmetric_antialiasing(12.0, true, &gasp));
        assert!(symmetric_antialiasing(16.0, true, &gasp));
        assert!(symmetric_antialiasing(17.0, true, &[(8, 0x02), (16, 0x02)]));
    }

    #[test]
    fn requested_simulations_computes_bold_and_oblique_flags() {
        assert_eq!(
            requested_simulations(
                400,
                false,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL
            ),
            DWRITE_FONT_SIMULATIONS_NONE
        );
        assert_eq!(
            requested_simulations(
                DEMI_BOLD,
                false,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL
            ),
            DWRITE_FONT_SIMULATIONS_BOLD
        );
        assert_eq!(
            requested_simulations(
                DEMI_BOLD,
                false,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_FONT_STYLE_NORMAL
            ),
            DWRITE_FONT_SIMULATIONS_NONE
        );
        assert_eq!(
            requested_simulations(
                400,
                true,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL
            ),
            DWRITE_FONT_SIMULATIONS_OBLIQUE
        );
        assert_eq!(
            requested_simulations(
                400,
                true,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_ITALIC
            ),
            DWRITE_FONT_SIMULATIONS_NONE
        );
        assert_eq!(
            requested_simulations(
                700,
                true,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL
            ),
            DWRITE_FONT_SIMULATIONS_BOLD | DWRITE_FONT_SIMULATIONS_OBLIQUE
        );
    }

    #[test]
    fn right_side_bearings_match_directwrite() {
        if !is_available() {
            return;
        }
        let face = DirectWriteFace::new(oracle_font(), 0).expect("load oracle font");
        let size = 16.0;
        for ch in ['A', 'V', 'x', 'g'] {
            let gid = face.glyph_index(ch);
            assert_ne!(gid, 0, "missing glyph for {ch}");
            let expected = face
                .design_metrics(gid)
                .map(|m| face.design_to_logical(m.rightSideBearing, size));
            let actual = face.right_side_bearing(gid, size);
            assert_eq!(actual, expected, "rsb mismatch for {ch}");
        }
    }

    #[test]
    fn simulated_faces_on_oracle_font() {
        if !is_available() {
            return;
        }
        let face = DirectWriteFace::for_request(oracle_font(), 0, 700, true)
            .expect("load simulated oracle face");
        assert!(face.simulations.contains(DWRITE_FONT_SIMULATIONS_BOLD));
        assert!(face.simulations.contains(DWRITE_FONT_SIMULATIONS_OBLIQUE));
        assert!(face.average_char_width(16.0).is_some());

        let gid = face.glyph_index('A');
        assert_ne!(gid, 0);
        assert!(face.right_side_bearing(gid, 16.0).is_some());
        let (metrics, bitmap) = face.rasterize_indexed(gid, 16.0);
        assert!(metrics.width > 0 && metrics.height > 0);
        assert_eq!(bitmap.len(), metrics.width * metrics.height);
    }

    #[test]
    fn msgothic_ttc_collection_indices() {
        if !is_available() {
            return;
        }
        let path = Path::new(r"C:\Windows\Fonts\msgothic.ttc");
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let data = SharedFontData::from_arc(Arc::from(bytes));
        for index in 0..3 {
            let face = DirectWriteFace::new(data.clone(), index)
                .unwrap_or_else(|e| panic!("failed to load msgothic.ttc index {index}: {e}"));
            assert_eq!(face.face_index(), index);
            assert_ne!(face.glyph_index('A'), 0);
        }
        assert!(DirectWriteFace::new(data, 99).is_err());
    }
}
