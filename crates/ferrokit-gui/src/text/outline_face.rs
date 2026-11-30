// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pure-Rust OpenType/TrueType outline glyph backend using `ttf-parser` and `ab_glyph_rasterizer`.

use crate::text::color_glyph::SkiaPathBuilder;
use crate::text::font::SharedFontData;
use crate::text::glyph_face::{GlyphFace, GlyphMetrics, LineMetrics, exceeds_glyph_budget};
use ab_glyph_rasterizer::{Point, Rasterizer, point};
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use rustybuzz::ttf_parser::PlatformId;
#[cfg(all(unix, not(target_os = "macos")))]
use rustybuzz::ttf_parser::cmap::Format;
use rustybuzz::ttf_parser::{Face, GlyphId, OutlineBuilder, Tag};
use std::collections::HashMap;
use std::sync::Mutex;
use tiny_skia::{PathBuilder, Transform};

const FLATTEN_TOLERANCE: f32 = 0.03;
const MAX_SEGMENTS: usize = 64;

#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Debug, Clone, Copy)]
struct SymbolCmaps {
    unicode: Option<usize>,
    symbol: usize,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl SymbolCmaps {
    fn detect(face: &Face<'_>) -> Option<Self> {
        let cmap = face.tables().cmap?;
        let mut unicode_or_win = None;
        let mut mac_roman = None;
        let mut symbol = None;

        for (idx, subtable) in cmap.subtables.into_iter().enumerate() {
            if matches!(subtable.format, Format::UnicodeVariationSequences(_)) {
                continue;
            }
            match (subtable.platform_id, subtable.encoding_id) {
                (PlatformId::Unicode | PlatformId::Iso, _) | (PlatformId::Windows, 1 | 10) => {
                    unicode_or_win = Some(idx);
                }
                (PlatformId::Macintosh, 0) => {
                    mac_roman = Some(idx);
                }
                (PlatformId::Windows, 0) if symbol.is_none() => {
                    symbol = Some(idx);
                }
                _ => {}
            }
        }

        let symbol = symbol?;
        Some(Self {
            unicode: unicode_or_win.or(mac_roman),
            symbol,
        })
    }
}

/// Pure-Rust outline glyph face backed by `ttf-parser`.
pub struct OutlineFace {
    // Field order is load-bearing for drop safety: `face` borrows the bytes
    // owned by `_data`, so `face` MUST be declared first to drop before `_data`.
    face: Face<'static>,
    _data: SharedFontData,
    face_index: u32,
    units_per_em: f32,
    right_side_bearings: Mutex<HashMap<u16, f64>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    symbol_cmaps: Option<SymbolCmaps>,
}

impl OutlineFace {
    /// Parses an `OutlineFace` from shared font bytes at `face_index`.
    pub fn new(data: SharedFontData, face_index: u32) -> Result<Self, String> {
        let bytes: &[u8] = data.as_slice();
        // SAFETY:
        // 1. `SharedFontData` is an `Arc`-backed buffer whose heap allocation remains at a stable
        //    address for the lifetime of `OutlineFace`.
        // 2. `face` is declared before `_data`, so Rust's deterministic field drop order guarantees
        //    `face` is dropped before `_data` releases the backing bytes.
        // 3. No `'static` reference derived from `face` is ever exposed outside `self`.
        let static_bytes: &'static [u8] =
            unsafe { std::mem::transmute::<&[u8], &'static [u8]>(bytes) };
        let face = Face::parse(static_bytes, face_index)
            .map_err(|e| format!("Failed to parse font face: {e:?}"))?;
        let units_per_em = f32::from(face.units_per_em());
        if units_per_em <= 0.0 {
            return Err("Font has zero units_per_em".to_string());
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        let symbol_cmaps = SymbolCmaps::detect(&face);

        Ok(Self {
            face,
            _data: data,
            face_index,
            units_per_em,
            right_side_bearings: Mutex::new(HashMap::new()),
            #[cfg(all(unix, not(target_os = "macos")))]
            symbol_cmaps,
        })
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub(crate) fn is_symbol_font(data: &[u8], index: u32) -> bool {
        Face::parse(data, index)
            .ok()
            .is_some_and(|face| SymbolCmaps::detect(&face).is_some())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn symbol_glyph_index(&self, cmaps: SymbolCmaps, ch: char) -> u16 {
        let Some(cmap) = self.face.tables().cmap else {
            return 0;
        };
        let lookup = |idx: usize, code: u32| -> u16 {
            cmap.subtables
                .into_iter()
                .nth(idx)
                .and_then(|s| s.glyph_index(code))
                .map_or(0, |g| g.0)
        };

        let code = ch as u32;
        let current = cmaps.unicode.unwrap_or(cmaps.symbol);
        let mut gid = lookup(current, code);
        if gid == 0 {
            if code == 0xA0 || code == 0x09 {
                gid = lookup(current, 0x20);
            } else {
                gid = lookup(cmaps.symbol, code);
            }
        }
        if gid == 0 && code < 0x100 {
            gid = lookup(current, code + 0xF000);
        }
        gid
    }

    pub(crate) fn glyph_hor_advance(&self, glyph_id: u16) -> Option<u16> {
        self.face.glyph_hor_advance(GlyphId(glyph_id))
    }

    #[cfg(windows)]
    pub(crate) fn sfnt_table(&self, tag: &[u8; 4]) -> Option<&[u8]> {
        self.face.raw_face().table(Tag::from_bytes(tag))
    }

    #[cfg(windows)]
    pub(crate) fn has_symbol_cmap(&self) -> bool {
        self.face.tables().cmap.is_some_and(|cmap| {
            cmap.subtables
                .into_iter()
                .any(|s| s.platform_id == PlatformId::Windows && s.encoding_id == 0)
        })
    }

    pub(crate) fn line_metrics(&self, px: f32) -> Option<LineMetrics> {
        let px = f64::from(px);
        if px <= 0.0 || !px.is_finite() {
            return None;
        }
        let upem = f64::from(self.units_per_em);
        let fixed = |design: f64| ((design * px / upem) * 64.0).trunc() / 64.0;
        let limit = f64::from(i32::MAX >> 6) / px;

        let mut ascent = 0.0f64;
        let mut descent = 0.0f64;
        let mut leading = 0.0f64;

        if let Some(hhea) = self
            .face
            .raw_face()
            .table(Tag::from_bytes(b"hhea"))
            .filter(|t| t.len() >= 10)
        {
            let a = be_i16(hhea, 4);
            let d = be_i16(hhea, 6);
            let l = be_i16(hhea, 8);
            if !(a == 0 && d == 0)
                && f64::from(a).abs() <= limit
                && f64::from(d).abs() <= limit
                && f64::from(l).abs() <= limit
            {
                ascent = fixed(f64::from(a));
                descent = -fixed(f64::from(d));
                leading = fixed(f64::from(l));
            }
        }

        if !cfg!(target_os = "macos") {
            let raw = self.face.raw_face();
            let has_bitmap = raw.table(Tag::from_bytes(b"EBLC")).is_some()
                || raw.table(Tag::from_bytes(b"CBLC")).is_some()
                || raw.table(Tag::from_bytes(b"bdat")).is_some();
            if !has_bitmap
                && let Some(os2) = raw
                    .table(Tag::from_bytes(b"OS/2"))
                    .filter(|t| t.len() >= 78)
            {
                if be_u16(os2, 62) & 0x80 != 0 {
                    let a = be_i16(os2, 68);
                    let d = be_i16(os2, 70);
                    let l = be_i16(os2, 72);
                    if !(a == 0 && d == 0)
                        && f64::from(a).abs() <= limit
                        && f64::from(d).abs() <= limit
                        && f64::from(l).abs() <= limit
                    {
                        ascent = fixed(f64::from(a));
                        descent = -fixed(f64::from(d));
                        leading = fixed(f64::from(l));
                    }
                } else {
                    let a = be_u16(os2, 74);
                    let d = be_u16(os2, 76);
                    if !(a == 0 && d == 0) && f64::from(a) <= limit && f64::from(d) <= limit {
                        ascent = fixed(f64::from(a));
                        descent = fixed(f64::from(d));
                        leading = 0.0;
                    }
                }
            }
        }

        if ascent != 0.0 || descent != 0.0 {
            Some(LineMetrics {
                ascent: ascent as f32,
                descent: descent as f32,
                leading: leading as f32,
                unrounded: false,
            })
        } else {
            None
        }
    }

    pub(crate) fn x_advance(&self, px: f32) -> Option<f32> {
        let gid = self.face.glyph_index('x')?;
        let design = f64::from(self.face.glyph_hor_advance(gid)?);
        let pixels = design * f64::from(px) / f64::from(self.units_per_em);
        Some(((pixels * 64.0).trunc() / 64.0) as f32)
    }

    fn os2_average_char_width(&self, px: f32) -> Option<f32> {
        let os2 = self
            .face
            .raw_face()
            .table(Tag::from_bytes(b"OS/2"))
            .filter(|t| t.len() >= 10);

        if cfg!(target_os = "macos") {
            let Some(os2) = os2 else {
                return self.x_advance(px);
            };
            let avg = f64::from(be_i16(os2, 2).unsigned_abs());
            let pixels = avg * f64::from(px) / f64::from(self.units_per_em);
            return Some(((pixels * 64.0).trunc() / 64.0) as f32);
        }

        let avg = os2.map_or(0, |t| be_i16(t, 2));
        if avg == 0 {
            return self.x_advance(px);
        }
        let ppem = f64::from(px).round().clamp(0.0, f64::from(u16::MAX)) as i64;
        let upem = i64::from(self.face.units_per_em());
        let (a, b) = (i64::from(avg) * ppem * 64, upem * 64);
        Some((((a << 6) + (b >> 1)) / b) as f32 / 64.0)
    }
}

impl GlyphFace for OutlineFace {
    fn glyph_index(&self, ch: char) -> u16 {
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(cmaps) = self.symbol_cmaps {
            return self.symbol_glyph_index(cmaps, ch);
        }
        self.face.glyph_index(ch).map_or(0, |id| id.0)
    }

    fn face_index(&self) -> u32 {
        self.face_index
    }

    fn line_metrics(&self, px: f32) -> Option<LineMetrics> {
        self.line_metrics(px)
    }

    fn average_char_width(&self, px: f32) -> Option<f32> {
        self.os2_average_char_width(px)
    }

    fn cap_height(&self, px: f32) -> Option<f32> {
        self.face
            .capital_height()
            .filter(|&h| h > 0)
            .map(|h| f32::from(h) * px / self.units_per_em)
    }

    fn glyph_outline(&self, glyph_id: u16, px: f32) -> Option<tiny_skia::Path> {
        let mut skia_builder = SkiaPathBuilder {
            builder: PathBuilder::new(),
        };
        self.face
            .outline_glyph(GlyphId(glyph_id), &mut skia_builder)?;
        let path = skia_builder.builder.finish()?;
        let scale = px / self.units_per_em;
        path.transform(Transform::from_scale(scale, -scale))
    }

    fn right_side_bearing(&self, glyph_id: u16, size: f32) -> Option<f32> {
        let rsb_design = {
            let mut cache = self
                .right_side_bearings
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&cached) = cache.get(&glyph_id) {
                cached
            } else {
                let gid = GlyphId(glyph_id);
                let val = if let Some(bbox) = self.face.glyph_bounding_box(gid) {
                    let advance = f64::from(self.face.glyph_hor_advance(gid)?);
                    let lsb = f64::from(self.face.glyph_hor_side_bearing(gid).unwrap_or(0));
                    advance - lsb - (f64::from(bbox.x_max) - f64::from(bbox.x_min))
                } else {
                    0.0
                };
                cache.insert(glyph_id, val);
                val
            }
        };
        let scaled = rsb_design * f64::from(size) / f64::from(self.units_per_em);
        Some(((scaled * 64.0).trunc() / 64.0) as f32)
    }

    fn metrics_indexed(&self, glyph_id: u16, px: f32) -> GlyphMetrics {
        let gid = GlyphId(glyph_id);
        let scale = px / self.units_per_em;
        let advance_width = self.face.glyph_hor_advance(gid).unwrap_or(0) as f32 * scale;
        let advance_height = self.face.glyph_ver_advance(gid).unwrap_or(0) as f32 * scale;

        if let Some(bbox) = self.face.glyph_bounding_box(gid) {
            let xmin = (f32::from(bbox.x_min) * scale).floor() as i32;
            let xmax = (f32::from(bbox.x_max) * scale).ceil() as i32;
            let ymin = (f32::from(bbox.y_min) * scale).floor() as i32;
            let ymax = (f32::from(bbox.y_max) * scale).ceil() as i32;
            let width = (xmax - xmin).max(0) as usize;
            let height = (ymax - ymin).max(0) as usize;
            GlyphMetrics {
                xmin,
                ymin,
                width,
                height,
                advance_width,
                advance_height,
            }
        } else {
            GlyphMetrics {
                xmin: 0,
                ymin: 0,
                width: 0,
                height: 0,
                advance_width,
                advance_height,
            }
        }
    }

    fn rasterize_indexed(&self, glyph_id: u16, px: f32) -> (GlyphMetrics, Vec<u8>) {
        let metrics = self.metrics_indexed(glyph_id, px);
        if metrics.width == 0
            || metrics.height == 0
            || exceeds_glyph_budget(metrics.width, metrics.height)
        {
            return (
                GlyphMetrics {
                    width: 0,
                    height: 0,
                    ..metrics
                },
                Vec::new(),
            );
        }

        let scale = px / self.units_per_em;
        let mut sink = RasterizerOutlineSink {
            rasterizer: Rasterizer::new(metrics.width, metrics.height),
            scale,
            x_offset: metrics.xmin as f32,
            y_top: (metrics.height as i32 + metrics.ymin) as f32,
            current: point(0.0, 0.0),
            contour_start: point(0.0, 0.0),
        };
        self.face.outline_glyph(GlyphId(glyph_id), &mut sink);

        let mut bitmap = vec![0u8; metrics.width * metrics.height];
        sink.rasterizer.for_each_pixel_2d(|x, y, alpha| {
            let idx = y as usize * metrics.width + x as usize;
            if let Some(cell) = bitmap.get_mut(idx) {
                *cell = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        });
        (metrics, bitmap)
    }
}

struct RasterizerOutlineSink {
    rasterizer: Rasterizer,
    scale: f32,
    x_offset: f32,
    y_top: f32,
    current: Point,
    contour_start: Point,
}

impl RasterizerOutlineSink {
    #[inline]
    fn to_pixel(&self, x: f32, y: f32) -> Point {
        point(x * self.scale - self.x_offset, self.y_top - y * self.scale)
    }
}

impl OutlineBuilder for RasterizerOutlineSink {
    fn move_to(&mut self, x: f32, y: f32) {
        let p = self.to_pixel(x, y);
        self.current = p;
        self.contour_start = p;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.to_pixel(x, y);
        self.rasterizer.draw_line(self.current, p);
        self.current = p;
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let p0 = self.current;
        let p1 = self.to_pixel(x1, y1);
        let p2 = self.to_pixel(x, y);
        let dev_x = p0.x - 2.0 * p1.x + p2.x;
        let dev_y = p0.y - 2.0 * p1.y + p2.y;
        let err = (dev_x * dev_x + dev_y * dev_y).sqrt() * 0.25;
        let steps = ((err / FLATTEN_TOLERANCE).sqrt().ceil() as usize).clamp(1, MAX_SEGMENTS);
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let u = 1.0 - t;
            let next = point(
                u * u * p0.x + 2.0 * u * t * p1.x + t * t * p2.x,
                u * u * p0.y + 2.0 * u * t * p1.y + t * t * p2.y,
            );
            self.rasterizer.draw_line(prev, next);
            prev = next;
        }
        self.current = p2;
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let p0 = self.current;
        let p1 = self.to_pixel(x1, y1);
        let p2 = self.to_pixel(x2, y2);
        let p3 = self.to_pixel(x, y);
        let d1x = p0.x - 2.0 * p1.x + p2.x;
        let d1y = p0.y - 2.0 * p1.y + p2.y;
        let d2x = p1.x - 2.0 * p2.x + p3.x;
        let d2y = p1.y - 2.0 * p2.y + p3.y;
        let err = (d1x * d1x + d1y * d1y).max(d2x * d2x + d2y * d2y).sqrt() * 0.75;
        let steps = ((err / FLATTEN_TOLERANCE).sqrt().ceil() as usize).clamp(1, MAX_SEGMENTS);
        let mut prev = p0;
        for i in 1..=steps {
            let t = i as f32 / steps as f32;
            let u = 1.0 - t;
            let u2 = u * u;
            let t2 = t * t;
            let next = point(
                u2 * u * p0.x + 3.0 * u2 * t * p1.x + 3.0 * u * t2 * p2.x + t2 * t * p3.x,
                u2 * u * p0.y + 3.0 * u2 * t * p1.y + 3.0 * u * t2 * p2.y + t2 * t * p3.y,
            );
            self.rasterizer.draw_line(prev, next);
            prev = next;
        }
        self.current = p3;
    }

    fn close(&mut self) {
        if self.current != self.contour_start {
            self.rasterizer.draw_line(self.current, self.contour_start);
            self.current = self.contour_start;
        }
    }
}

#[inline]
fn be_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

#[inline]
fn be_i16(bytes: &[u8], offset: usize) -> i16 {
    i16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}
