// SPDX-License-Identifier: MIT OR Apache-2.0
//! ICC Color Profile representation and parser.
//!
//! Parses binary ICC profiles according to the ICC.1:2022 specification:
//! 128-byte header validation (`acsp` signature, size, color space, PCS),
//! tag table lookup, `XYZ ` colorant decoding, `curv`/`para` tone reproduction
//! curve classification, Bradford D50-to-D65 chromatic adaptation, and
//! conversion to [`ColorSpace`].

use super::color_space::{ColorSpace, NamedColorSpace, Primaries, PrimaryPoints, TransferFunction};
use super::pixel_format::ColorModel;
use crate::geometry::PointF;

/// Parsed ICC Profile header metadata (ICC.1:2022 §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IccHeader {
    pub profile_size: u32,
    pub cmm_type: [u8; 4],
    pub version_major: u8,
    pub version_minor: u8,
    pub device_class: [u8; 4],
    pub color_space: [u8; 4],
    pub pcs: [u8; 4],
    pub platform: [u8; 4],
}

/// Binary ICC color profile container and parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IccProfile {
    data: Vec<u8>,
    header: Option<IccHeader>,
}

impl Default for IccProfile {
    fn default() -> Self {
        Self::new()
    }
}

impl IccProfile {
    /// Profile file signature `'acsp'` at header bytes 36..40.
    pub const MAGIC: [u8; 4] = *b"acsp";

    /// Creates an empty invalid ICC profile.
    pub const fn new() -> Self {
        Self {
            data: Vec::new(),
            header: None,
        }
    }

    /// Parses an ICC profile from raw binary bytes.
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < 128 {
            return None;
        }
        if data[36..40] != Self::MAGIC {
            return None;
        }

        let profile_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        if profile_size < 128 || (profile_size as usize) > data.len() {
            return None;
        }

        let header = IccHeader {
            profile_size,
            cmm_type: [data[4], data[5], data[6], data[7]],
            version_major: data[8],
            version_minor: data[9],
            device_class: [data[12], data[13], data[14], data[15]],
            color_space: [data[16], data[17], data[18], data[19]],
            pcs: [data[20], data[21], data[22], data[23]],
            platform: [data[40], data[41], data[42], data[43]],
        };

        Some(Self {
            data: data.to_vec(),
            header: Some(header),
        })
    }

    /// Whether this profile is parsed and valid.
    pub fn is_valid(&self) -> bool {
        self.header.is_some()
    }

    /// Parsed header metadata, if valid.
    pub fn header(&self) -> Option<&IccHeader> {
        self.header.as_ref()
    }

    /// Raw profile binary data.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Extracted color model signature from the profile header.
    pub fn color_model(&self) -> Option<ColorModel> {
        let hdr = self.header.as_ref()?;
        match &hdr.color_space {
            b"RGB " => Some(ColorModel::Rgb),
            b"GRAY" => Some(ColorModel::Grayscale),
            b"CMYK" => Some(ColorModel::Cmyk),
            _ => None,
        }
    }

    /// Looks up a tag in the ICC tag table (ICC.1:2022 §7.3) and returns its payload slice.
    fn tag(&self, sig: &[u8; 4]) -> Option<&[u8]> {
        let raw = &self.data;
        let count = u32::from_be_bytes(raw.get(128..132)?.try_into().ok()?) as usize;
        for idx in 0..count.min(1024) {
            let entry_start = 132 + idx * 12;
            let entry = raw.get(entry_start..entry_start + 12)?;
            if &entry[0..4] == sig {
                let offset = u32::from_be_bytes(entry[4..8].try_into().ok()?) as usize;
                let size = u32::from_be_bytes(entry[8..12].try_into().ok()?) as usize;
                let end = offset.checked_add(size)?;
                return raw.get(offset..end);
            }
        }
        None
    }

    /// Parses an `XYZ ` tag (ICC.1:2022 §10.27) into CIE XYZ coordinates.
    fn xyz_tag(&self, sig: &[u8; 4]) -> Option<[f32; 3]> {
        let bytes = self.tag(sig)?;
        if bytes.len() < 20 || &bytes[0..4] != b"XYZ " {
            return None;
        }
        let read_s15 = |offset: usize| {
            i32::from_be_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as f32
                / 65536.0
        };
        Some([read_s15(8), read_s15(12), read_s15(16)])
    }

    /// Parses a `curv` (ICC.1:2022 §10.6) or `para` (ICC.1:2022 §10.18) tone reproduction curve.
    fn trc_tag(&self, sig: &[u8; 4]) -> Option<Trc> {
        let bytes = self.tag(sig)?;
        let kind = bytes.get(0..4)?;
        let read_s15 = |offset: usize| -> Option<f32> {
            let raw = i32::from_be_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?);
            Some(raw as f32 / 65536.0)
        };
        let named = |tf| Some(Trc { tf, named: true });

        if kind == b"curv" {
            let count = u32::from_be_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
            match count {
                0 => named(TransferFunction::Linear),
                1 => {
                    let gamma =
                        u16::from_be_bytes(bytes.get(12..14)?.try_into().ok()?) as f32 / 256.0;
                    named(Self::classify_gamma(gamma)?)
                }
                _ => {
                    let byte_len = count.checked_mul(2)?;
                    let end = 12usize.checked_add(byte_len)?;
                    let body = bytes.get(12..end)?;
                    let (pairs, _) = body.as_chunks::<2>();
                    let raw: Vec<u16> =
                        pairs.iter().map(|&pair| u16::from_be_bytes(pair)).collect();
                    if let Some(tf) = Self::match_known_trc_table(&raw) {
                        return named(tf);
                    }
                    let table: Vec<f32> = raw.iter().map(|&v| v as f32 / 65535.0).collect();
                    let eval = move |x: f32| {
                        let last = table.len() - 1;
                        let pos = x.clamp(0.0, 1.0) * last as f32;
                        let lo = (pos.floor() as usize).min(last);
                        let hi = (lo + 1).min(last);
                        let frac = pos - lo as f32;
                        table[lo] + (table[hi] - table[lo]) * frac
                    };
                    Some(Trc {
                        tf: Self::classify_curve(&eval)?,
                        named: false,
                    })
                }
            }
        } else if kind == b"para" {
            let fn_type = u16::from_be_bytes(bytes.get(8..10)?.try_into().ok()?);
            let g = read_s15(12)?;
            if fn_type == 0 {
                return named(Self::classify_gamma(g)?);
            }
            if !g.is_finite() || g <= 0.0 {
                return None;
            }
            let a = read_s15(16)?;
            if !a.is_finite() || a == 0.0 {
                return None;
            }
            let b = read_s15(20)?;
            let knee = -b / a;
            let (c, d, e, f) = match fn_type {
                1 => (0.0, knee, 0.0, 0.0),
                2 => {
                    let e_val = read_s15(24)?;
                    (0.0, knee, e_val, e_val)
                }
                3 => (read_s15(24)?, read_s15(28)?, 0.0, 0.0),
                4 => (read_s15(24)?, read_s15(28)?, read_s15(32)?, read_s15(36)?),
                _ => return None,
            };
            if let Some(tf) = Self::match_known_parametric_trc([a, b, c, d, e, f, g]) {
                return named(tf);
            }
            let eval = move |x: f32| {
                if x >= d {
                    (a * x + b).max(0.0).powf(g) + e
                } else {
                    c * x + f
                }
            };
            Some(Trc {
                tf: Self::classify_curve(&eval)?,
                named: false,
            })
        } else {
            None
        }
    }

    /// Classifies a positive finite gamma exponent, treating values within 1/512 of 1.0 as linear.
    fn classify_gamma(g: f32) -> Option<TransferFunction> {
        if !g.is_finite() || g <= 0.0 {
            return None;
        }
        Some(if (g - 1.0).abs() <= 1.0 / 512.0 {
            TransferFunction::Linear
        } else {
            TransferFunction::Gamma(g)
        })
    }

    /// Recognizes standard identity and fingerprinted vendor sRGB `curv` lookup tables.
    fn match_known_trc_table(table: &[u16]) -> Option<TransferFunction> {
        if table.len() < 2 || table[0] != 0 || table[table.len() - 1] != 65535 {
            return None;
        }
        let checkpoints: &[(usize, u16)] = match table.len() {
            2 => return Some(TransferFunction::Linear),
            26 => &[(6, 3062), (12, 12824), (18, 31237)],
            1024 => &[(257, 3366), (513, 14116), (768, 34318)],
            4096 => &[(515, 960), (1025, 3342), (2051, 14079)],
            _ => return None,
        };
        checkpoints
            .iter()
            .all(|&(idx, val)| table[idx] == val)
            .then_some(TransferFunction::Srgb)
    }

    /// Recognizes standard pure-gamma and sRGB parametric curves within 1/512 parameter tolerance.
    fn match_known_parametric_trc(params: [f32; 7]) -> Option<TransferFunction> {
        let within_tol = |lhs: f32, rhs: f32| (lhs - rhs).abs() <= 1.0 / 512.0;
        let [a, b, _, d, e, _, g] = params;
        if within_tol(a, 1.0) && within_tol(b, 0.0) && within_tol(d, 0.0) && within_tol(e, 0.0) {
            return Some(if (g - 1.0).abs() * 100_000.0 <= 1.0 {
                TransferFunction::Linear
            } else {
                TransferFunction::Gamma(g)
            });
        }
        let srgb_params = [
            1.0 / 1.055,
            0.055 / 1.055,
            1.0 / 12.92,
            0.04045,
            0.0,
            0.0,
            2.4,
        ];
        params
            .iter()
            .zip(srgb_params)
            .all(|(&got, expected)| within_tol(got, expected))
            .then_some(TransferFunction::Srgb)
    }

    /// Maps a sampled curve over `[0, 1]` to linear, sRGB, ProPhoto RGB, or a fitted pure gamma.
    fn classify_curve(eval: &dyn Fn(f32) -> f32) -> Option<TransferFunction> {
        let steps = 17;
        if !(0..=steps).all(|i| eval(i as f32 / steps as f32).is_finite()) {
            return None;
        }
        let matches_tf = |tf: TransferFunction, tol: f32| {
            (0..=steps).all(|i| {
                let x = i as f32 / steps as f32;
                (eval(x) - ColorSpace::decode(tf, x)).abs() <= tol
            })
        };
        if matches_tf(TransferFunction::Linear, 0.003) {
            return Some(TransferFunction::Linear);
        }
        if matches_tf(TransferFunction::Srgb, 0.005) {
            return Some(TransferFunction::Srgb);
        }
        // Check ProPhoto RGB's linear toe below 1/32 separately so a pure gamma 1.8 stays Gamma.
        let prophoto = TransferFunction::ProPhotoRgb;
        let matches_toe = [1.0 / 128.0, 1.0 / 64.0, 3.0 / 128.0]
            .iter()
            .all(|&x| (eval(x) - ColorSpace::decode(prophoto, x)).abs() <= 1e-4);
        if matches_toe && matches_tf(prophoto, 0.005) {
            return Some(prophoto);
        }
        let mid = eval(0.5).clamp(1e-4, 0.9999);
        Self::classify_gamma(mid.ln() / 0.5f32.ln())
    }

    /// Applies Bradford chromatic adaptation from D50 PCS XYZ to D65 CIE xy chromaticity.
    fn d50_xyz_to_d65_xy(xyz: [f32; 3]) -> Option<PointF> {
        const BRADFORD: [[f32; 3]; 3] = [
            [0.8951, 0.2664, -0.1614],
            [-0.7502, 1.7135, 0.0367],
            [0.0389, -0.0685, 1.0296],
        ];
        const INV_BRADFORD: [[f32; 3]; 3] = [
            [0.9869929, -0.1470543, 0.1599627],
            [0.4323053, 0.5183603, 0.0492912],
            [-0.0085287, 0.0400428, 0.9684867],
        ];
        let mat_mul = |m: &[[f32; 3]; 3], v: [f32; 3]| {
            [
                m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
                m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
                m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
            ]
        };
        let wp_xyz = |p: PointF| [p.x / p.y, 1.0, (1.0 - p.x - p.y) / p.y];

        let src_cone = mat_mul(&BRADFORD, wp_xyz(PrimaryPoints::D50));
        let dst_cone = mat_mul(&BRADFORD, wp_xyz(PrimaryPoints::D65));
        if src_cone.iter().any(|&v| !v.is_finite() || v == 0.0) {
            return None;
        }

        let cone = mat_mul(&BRADFORD, xyz);
        let adapted_cone = [
            cone[0] * dst_cone[0] / src_cone[0],
            cone[1] * dst_cone[1] / src_cone[1],
            cone[2] * dst_cone[2] / src_cone[2],
        ];
        let out = mat_mul(&INV_BRADFORD, adapted_cone);
        let sum = out[0] + out[1] + out[2];
        if !sum.is_finite() || sum <= 0.0 {
            return None;
        }
        let x = out[0] / sum;
        let y = out[1] / sum;
        (x.is_finite() && y.is_finite()).then_some(PointF { x, y })
    }

    /// Converts this ICC profile into a [`ColorSpace`].
    ///
    /// RGB profiles decode `rXYZ`/`gXYZ`/`bXYZ` D50-adapted colorants and per-channel
    /// `rTRC`/`gTRC`/`bTRC` curves (missing or invalid channel curves borrow the first valid
    /// curve, or default to sRGB). Grayscale profiles apply `kTRC` uniformly across channels
    /// with sRGB primaries, falling back to linear sRGB if `kTRC` is absent or invalid.
    ///
    /// Named standard spaces (sRGB, linear sRGB, Display P3, Adobe RGB, ProPhoto RGB) are
    /// matched when both primaries and a recognized named transfer function match within
    /// tolerance; custom curves and tables retain [`TransferFunction::Custom`] with their
    /// fitted or per-channel conversion curves.
    pub fn to_color_space(&self) -> Option<ColorSpace> {
        let make_gray = |trc: Trc| {
            let primaries = Primaries::Srgb;
            let points = PrimaryPoints::from_primaries(primaries);
            if trc.named {
                ColorSpace::from_primary_points(primaries, points, trc.tf, "ICC Gray")
            } else {
                ColorSpace::from_primary_points_custom(primaries, points, [trc.tf; 3], "ICC Gray")
            }
        };
        match self.color_model()? {
            ColorModel::Rgb => Some(self.rgb_color_space().unwrap_or_else(ColorSpace::srgb)),
            ColorModel::Grayscale => Some(
                self.trc_tag(b"kTRC")
                    .map_or_else(ColorSpace::linear_srgb, make_gray),
            ),
            _ => None,
        }
    }

    /// Converts a CIE XYZ colorant to CIE xy chromaticity, returning `None` if degenerate.
    fn xyz_to_xy(v: [f32; 3]) -> Option<PointF> {
        let sum = v[0] + v[1] + v[2];
        if !sum.is_finite() || sum <= 0.0 {
            return None;
        }
        let x = v[0] / sum;
        let y = v[1] / sum;
        (x.is_finite() && y.is_finite()).then_some(PointF { x, y })
    }

    fn rgb_color_space(&self) -> Option<ColorSpace> {
        let r_xyz = self.xyz_tag(b"rXYZ")?;
        let g_xyz = self.xyz_tag(b"gXYZ")?;
        let b_xyz = self.xyz_tag(b"bXYZ")?;

        let raw_trcs = [b"rTRC", b"gTRC", b"bTRC"].map(|sig| self.trc_tag(sig));
        let fallback = raw_trcs.iter().flatten().next().copied().unwrap_or(Trc {
            tf: TransferFunction::Srgb,
            named: true,
        });
        let trcs = raw_trcs.map(|trc| trc.unwrap_or(fallback));

        let trcs_equivalent = |a: Trc, b: Trc| {
            a.named == b.named
                && match (a.tf, b.tf) {
                    (TransferFunction::Gamma(x), TransferFunction::Gamma(y)) => {
                        (x - y).abs() <= (1.0 / 512.0)
                    }
                    (x, y) => x == y,
                }
        };
        let uniform = trcs_equivalent(trcs[0], trcs[1]) && trcs_equivalent(trcs[0], trcs[2]);
        let curves = if uniform {
            [trcs[0].tf; 3]
        } else {
            trcs.map(|c| c.tf)
        };
        let tf = curves[0];
        let named_curve = uniform && trcs[0].named;

        let d50 = [
            Self::xyz_to_xy(r_xyz)?,
            Self::xyz_to_xy(g_xyz)?,
            Self::xyz_to_xy(b_xyz)?,
        ];
        let d65 = [
            Self::d50_xyz_to_d65_xy(r_xyz)?,
            Self::d50_xyz_to_d65_xy(g_xyz)?,
            Self::d50_xyz_to_d65_xy(b_xyz)?,
        ];

        let primaries_match = |primaries: Primaries| {
            let expected = PrimaryPoints::from_primaries(primaries);
            let is_d50_space = (expected.white_point.x - PrimaryPoints::D50.x).abs() < 1e-3
                && (expected.white_point.y - PrimaryPoints::D50.y).abs() < 1e-3;
            let actual = if is_d50_space { &d50 } else { &d65 };
            let target = [
                expected.red_point,
                expected.green_point,
                expected.blue_point,
            ];
            actual
                .iter()
                .zip(target)
                .all(|(a, t)| (a.x - t.x).abs() < 0.004 && (a.y - t.y).abs() < 0.004)
        };

        let gamma_near = |target: f32| matches!(tf, TransferFunction::Gamma(g) if (g - target).abs() < 1.0 / 1024.0);

        if named_curve {
            if primaries_match(Primaries::Srgb) {
                match tf {
                    TransferFunction::Srgb => return Some(ColorSpace::srgb()),
                    TransferFunction::Linear => return Some(ColorSpace::linear_srgb()),
                    _ => {}
                }
            } else if primaries_match(Primaries::DisplayP3) && tf == TransferFunction::Srgb {
                return Some(ColorSpace::display_p3());
            } else if primaries_match(Primaries::AdobeRgb) && gamma_near(563.0 / 256.0) {
                return Some(ColorSpace::adobe_rgb());
            } else if primaries_match(Primaries::ProPhotoRgb) && gamma_near(1.8) {
                return Some(
                    ColorSpace::from_named(NamedColorSpace::ProPhotoRgb).with_transfer_function(tf),
                );
            }
        }

        let matched_primaries = [
            Primaries::Srgb,
            ColorSpace::display_p3().primaries(),
            Primaries::AdobeRgb,
            Primaries::ProPhotoRgb,
            Primaries::Bt2020,
        ]
        .into_iter()
        .find(|&p| primaries_match(p))
        .unwrap_or(Primaries::Custom);

        let points = PrimaryPoints {
            white_point: PrimaryPoints::D50,
            red_point: d50[0],
            green_point: d50[1],
            blue_point: d50[2],
        };

        Some(if named_curve {
            ColorSpace::from_primary_points(matched_primaries, points, tf, "ICC RGB")
        } else {
            ColorSpace::from_primary_points_custom(matched_primaries, points, curves, "ICC RGB")
        })
    }
}

/// Parsed tone reproduction curve with its classification and naming flag.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Trc {
    /// Transfer function used for color conversions (or fitted curve when `named` is false).
    tf: TransferFunction,
    /// Whether the curve is recognized as a named transfer function rather than `Custom`.
    named: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s15(v: f32) -> [u8; 4] {
        ((v * 65536.0).round() as i32).to_be_bytes()
    }

    fn xyz_tag(v: [f32; 3]) -> Vec<u8> {
        let mut t = b"XYZ \0\0\0\0".to_vec();
        for c in v {
            t.extend_from_slice(&s15(c));
        }
        t
    }

    fn gamma_tag(g: f32) -> Vec<u8> {
        let mut t = b"curv\0\0\0\0".to_vec();
        t.extend_from_slice(&1u32.to_be_bytes());
        t.extend_from_slice(&((g * 256.0).round() as u16).to_be_bytes());
        t.extend_from_slice(&[0, 0]);
        t
    }

    fn srgb_para_tag() -> Vec<u8> {
        let mut t = b"para\0\0\0\0".to_vec();
        t.extend_from_slice(&[0, 3, 0, 0]);
        for v in [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045] {
            t.extend_from_slice(&s15(v));
        }
        t
    }

    fn build(space: &[u8; 4], tags: &[([u8; 4], Vec<u8>)]) -> IccProfile {
        let mut data = vec![0u8; 128];
        data[16..20].copy_from_slice(space);
        data[36..40].copy_from_slice(b"acsp");
        let mut body = Vec::new();
        let base = 128 + 4 + tags.len() * 12;
        data.extend_from_slice(&(tags.len() as u32).to_be_bytes());
        for (sig, t) in tags {
            data.extend_from_slice(sig);
            data.extend_from_slice(&((base + body.len()) as u32).to_be_bytes());
            data.extend_from_slice(&(t.len() as u32).to_be_bytes());
            body.extend_from_slice(t);
            while body.len() % 4 != 0 {
                body.push(0);
            }
        }
        data.extend_from_slice(&body);
        let len = data.len() as u32;
        data[0..4].copy_from_slice(&len.to_be_bytes());
        IccProfile::from_bytes(&data).unwrap()
    }

    /// D50 PCS colorants (`rXYZ`, `gXYZ`, `bXYZ`) measured from PySide6 6.11.2 reference profiles.
    type Colorants = [[f32; 3]; 3];
    const SRGB_D50: Colorants = [
        [0.43602, 0.222473, 0.013931],
        [0.385101, 0.716904, 0.097107],
        [0.143082, 0.060623, 0.714157],
    ];
    const DISPLAY_P3_D50: Colorants = [
        [0.515091, 0.24118, -0.001053],
        [0.291977, 0.692245, 0.041885],
        [0.15715, 0.066574, 0.784348],
    ];
    const ADOBE_RGB_D50: Colorants = [
        [0.609726, 0.311096, 0.01947],
        [0.205261, 0.625671, 0.060883],
        [0.149231, 0.063217, 0.744827],
    ];
    const PROPHOTO_D50: Colorants = [
        [0.797668, 0.28804, 0.0],
        [0.135193, 0.711884, 0.0],
        [0.031357, 0.000092, 0.825195],
    ];
    /// Custom primaries (0.70, 0.28), (0.20, 0.74), (0.14, 0.05) with D65 white, D50-adapted.
    const CUSTOM_D50: Colorants = [
        [0.617371, 0.248734, 0.010681],
        [0.212448, 0.701324, 0.051712],
        [0.134384, 0.049942, 0.762787],
    ];

    fn rgb_profile_curves(colorants: Colorants, trc: [Vec<u8>; 3]) -> IccProfile {
        let d50 = PrimaryPoints::D50;
        build(
            b"RGB ",
            &[
                (*b"rXYZ", xyz_tag(colorants[0])),
                (*b"gXYZ", xyz_tag(colorants[1])),
                (*b"bXYZ", xyz_tag(colorants[2])),
                (
                    *b"wtpt",
                    xyz_tag([d50.x / d50.y, 1.0, (1.0 - d50.x - d50.y) / d50.y]),
                ),
                (*b"rTRC", trc[0].clone()),
                (*b"gTRC", trc[1].clone()),
                (*b"bTRC", trc[2].clone()),
            ],
        )
    }

    fn rgb_profile(colorants: Colorants, trc: Vec<u8>) -> IccProfile {
        rgb_profile_curves(colorants, [trc.clone(), trc.clone(), trc])
    }

    #[test]
    fn icc_rgb_profiles_map_to_distinct_color_spaces() {
        let srgb = rgb_profile(SRGB_D50, srgb_para_tag())
            .to_color_space()
            .unwrap();
        let p3 = rgb_profile(DISPLAY_P3_D50, srgb_para_tag())
            .to_color_space()
            .unwrap();
        let adobe = rgb_profile(ADOBE_RGB_D50, gamma_tag(2.1992188))
            .to_color_space()
            .unwrap();
        assert_eq!(srgb, ColorSpace::srgb());
        assert_eq!(p3, ColorSpace::display_p3());
        assert_eq!(adobe, ColorSpace::adobe_rgb());

        // P3 / Adobe green lie outside sRGB (negative red/blue, clamped to 0 on output),
        // while sRGB -> sRGB is the identity: the transforms must differ.
        let (r, _, b) = p3
            .transformation_to_color_space(&srgb)
            .map_rgb(0.0, 1.0, 0.0);
        assert!(r == 0.0 && b == 0.0);
        let (r, _, _) = adobe
            .transformation_to_color_space(&srgb)
            .map_rgb(0.0, 1.0, 0.0);
        assert!(r == 0.0);
        assert!(
            srgb.transformation_to_color_space(&ColorSpace::srgb())
                .is_identity()
        );
        assert_ne!(p3, adobe);
    }

    #[test]
    fn icc_custom_gamma_and_gray_ktrc() {
        let cs = rgb_profile(CUSTOM_D50, gamma_tag(1.8))
            .to_color_space()
            .unwrap();
        assert_eq!(cs.primaries(), Primaries::Custom);
        match cs.transfer_function() {
            TransferFunction::Gamma(g) => assert!((g - 1.8).abs() < 0.01),
            other => panic!("{other:?}"),
        }
        let to_srgb = cs.transformation_to_color_space(&ColorSpace::srgb());
        let (r, g, b) = to_srgb.map_rgb(1.0, 0.0, 0.0);
        assert!(r > 1.0 && g < 0.01 && b < 0.2, "got {r} {g} {b}");

        let gray = build(b"GRAY", &[(*b"kTRC", gamma_tag(2.2))])
            .to_color_space()
            .unwrap();
        assert!(
            matches!(gray.transfer_function(), TransferFunction::Gamma(g) if (g - 2.2).abs() < 0.01)
        );
        let lin = build(b"GRAY", &[(*b"kTRC", gamma_tag(1.0))])
            .to_color_space()
            .unwrap();
        assert!(lin.is_linear());
    }

    #[test]
    fn icc_unparsable_or_degenerate_curves_keep_the_gamut() {
        // Degenerate parametric curve (a == 0) is rejected.
        let mut bad = b"para\0\0\0\0".to_vec();
        bad.extend_from_slice(&[0, 3, 0, 0]);
        for v in [2.4, 0.0, 0.055, 1.0 / 12.92, 0.04045] {
            bad.extend_from_slice(&s15(v));
        }
        assert!(
            build(b"GRAY", &[(*b"kTRC", bad.clone())])
                .trc_tag(b"kTRC")
                .is_none()
        );

        // rTRC unusable, gTRC valid: the valid curve is used.
        let ok = rgb_profile(DISPLAY_P3_D50, srgb_para_tag());
        let mut tags = Vec::new();
        for sig in [b"rXYZ", b"gXYZ", b"bXYZ", b"wtpt"] {
            tags.push((*sig, ok.tag(sig).unwrap().to_vec()));
        }
        tags.push((*b"rTRC", bad.clone()));
        tags.push((*b"gTRC", srgb_para_tag()));
        assert_eq!(
            build(b"RGB ", &tags).to_color_space().unwrap(),
            ColorSpace::display_p3()
        );

        // No usable curve at all: still P3 primaries (sRGB-style curve), not plain sRGB.
        tags.pop();
        tags.pop();
        tags.push((*b"rTRC", bad));
        let cs = build(b"RGB ", &tags).to_color_space().unwrap();
        assert_eq!(cs, ColorSpace::display_p3());
        assert_ne!(cs, ColorSpace::srgb());
    }

    fn curv_table(v: &[u16]) -> Vec<u8> {
        let mut t = b"curv\0\0\0\0".to_vec();
        t.extend_from_slice(&(v.len() as u32).to_be_bytes());
        for x in v {
            t.extend_from_slice(&x.to_be_bytes());
        }
        t
    }

    /// 256-entry `curv` table sampling `f` over [0, 1].
    fn sampled_curve(f: impl Fn(f32) -> f32) -> Vec<u8> {
        sampled_curve_n(256, f)
    }

    /// `n`-entry `curv` table sampling `f` over [0, 1].
    fn sampled_curve_n(n: usize, f: impl Fn(f32) -> f32) -> Vec<u8> {
        let v: Vec<u16> = (0..n)
            .map(|i| (f(i as f32 / (n - 1) as f32) * 65535.0).round() as u16)
            .collect();
        curv_table(&v)
    }

    fn para_tag(ty: u16, params: &[f32]) -> Vec<u8> {
        let mut t = b"para\0\0\0\0".to_vec();
        t.extend_from_slice(&ty.to_be_bytes());
        t.extend_from_slice(&[0, 0]);
        for p in params {
            t.extend_from_slice(&s15(*p));
        }
        t
    }

    /// ROMM RGB / ProPhoto curve: gamma 1.8 with a linear toe below 1/32.
    fn romm_para_tag() -> Vec<u8> {
        para_tag(3, &[1.8, 1.0, 0.0, 1.0 / 16.0, 1.0 / 32.0])
    }

    fn prophoto() -> ColorSpace {
        ColorSpace::from_named(NamedColorSpace::ProPhotoRgb)
    }

    /// The colorant/white tags of `base` with the given TRC tags (`None` omits the tag).
    fn with_trcs(base: &IccProfile, curves: [Option<Vec<u8>>; 3]) -> IccProfile {
        let mut tags: Vec<([u8; 4], Vec<u8>)> = [b"rXYZ", b"gXYZ", b"bXYZ", b"wtpt"]
            .iter()
            .map(|s| (**s, base.tag(s).unwrap().to_vec()))
            .collect();
        for (sig, c) in [b"rTRC", b"gTRC", b"bTRC"].iter().zip(curves) {
            if let Some(c) = c {
                tags.push((**sig, c));
            }
        }
        build(b"RGB ", &tags)
    }

    struct Case {
        name: &'static str,
        colorants: Colorants,
        curve: Vec<u8>,
        /// Exact named space the profile must map to, if identified as one.
        named: Option<ColorSpace>,
        primaries: Primaries,
        /// The reported `transfer_function()`.
        tf: fn(&TransferFunction) -> bool,
        /// The curve a `Custom`-labelled space converts with.
        converts_with: Option<fn(&TransferFunction) -> bool>,
    }

    /// Reference classification expectations measured against PySide6 6.11.2.
    fn cases() -> Vec<Case> {
        let srgb = |x| ColorSpace::srgb().to_linear(x);
        let is_gamma = |t: &TransferFunction| matches!(t, TransferFunction::Gamma(_));
        let pro_gamma = |g: f32| prophoto().with_transfer_function(TransferFunction::Gamma(g));
        vec![
            Case {
                name: "srgb_para",
                colorants: SRGB_D50,
                curve: srgb_para_tag(),
                named: Some(ColorSpace::srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "srgb_sampled_table",
                colorants: SRGB_D50,
                curve: sampled_curve(srgb),
                named: None,
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Custom,
                converts_with: Some(|t| *t == TransferFunction::Srgb),
            },
            Case {
                name: "srgb_1024_entry_table",
                colorants: SRGB_D50,
                curve: sampled_curve_n(1024, srgb),
                named: Some(ColorSpace::srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "srgb_26_entry_table",
                colorants: SRGB_D50,
                curve: {
                    let mut t = vec![0u16; 26];
                    t[25] = 65535;
                    t[6] = 3062;
                    t[12] = 12824;
                    t[18] = 31237;
                    curv_table(&t)
                },
                named: Some(ColorSpace::srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "srgb_4096_entry_table",
                colorants: SRGB_D50,
                curve: {
                    let mut t = vec![0u16; 4096];
                    t[4095] = 65535;
                    t[515] = 960;
                    t[1025] = 3342;
                    t[2051] = 14079;
                    curv_table(&t)
                },
                named: Some(ColorSpace::srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "srgb_26_entry_mismatch",
                colorants: SRGB_D50,
                curve: {
                    let mut t = vec![0u16; 26];
                    t[25] = 65535;
                    t[6] = 3063;
                    t[12] = 12824;
                    t[18] = 31237;
                    curv_table(&t)
                },
                named: None,
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Custom,
                converts_with: Some(|_| true),
            },
            Case {
                name: "srgb_two_entry_identity_table",
                colorants: SRGB_D50,
                curve: curv_table(&[0, 65535]),
                named: Some(ColorSpace::linear_srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Linear,
                converts_with: None,
            },
            Case {
                name: "srgb_linear",
                colorants: SRGB_D50,
                curve: gamma_tag(1.0),
                named: Some(ColorSpace::linear_srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Linear,
                converts_with: None,
            },
            Case {
                name: "srgb_para_type0_gamma_1_001",
                colorants: SRGB_D50,
                curve: para_tag(0, &[1.001]),
                named: Some(ColorSpace::linear_srgb()),
                primaries: Primaries::Srgb,
                tf: |t| *t == TransferFunction::Linear,
                converts_with: None,
            },
            Case {
                name: "srgb_para_type1_pure_gamma",
                colorants: SRGB_D50,
                curve: para_tag(1, &[2.2, 1.0, 0.0]),
                named: None,
                primaries: Primaries::Srgb,
                tf: |t| matches!(t, TransferFunction::Gamma(v) if (v - 2.2).abs() < 1e-4),
                converts_with: None,
            },
            Case {
                name: "display_p3_srgb_curve",
                colorants: DISPLAY_P3_D50,
                curve: srgb_para_tag(),
                named: Some(ColorSpace::display_p3()),
                primaries: ColorSpace::display_p3().primaries(),
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "display_p3_gamma_2_2",
                colorants: DISPLAY_P3_D50,
                curve: gamma_tag(2.2),
                named: None,
                primaries: ColorSpace::display_p3().primaries(),
                tf: |t| matches!(t, TransferFunction::Gamma(v) if (v - 2.2).abs() < 0.01),
                converts_with: None,
            },
            Case {
                name: "display_p3_linear",
                colorants: DISPLAY_P3_D50,
                curve: gamma_tag(1.0),
                named: None,
                primaries: ColorSpace::display_p3().primaries(),
                tf: |t| *t == TransferFunction::Linear,
                converts_with: None,
            },
            Case {
                name: "adobe_rgb_gamma",
                colorants: ADOBE_RGB_D50,
                curve: gamma_tag(2.1992188),
                named: Some(ColorSpace::adobe_rgb()),
                primaries: Primaries::AdobeRgb,
                tf: is_gamma,
                converts_with: None,
            },
            Case {
                name: "adobe_rgb_para_type0",
                colorants: ADOBE_RGB_D50,
                curve: para_tag(0, &[2.1992188]),
                named: Some(ColorSpace::adobe_rgb()),
                primaries: Primaries::AdobeRgb,
                tf: is_gamma,
                converts_with: None,
            },
            Case {
                // 564/256: 1/256 off Adobe RGB's 563/256, outside 1/1024 tolerance.
                name: "adobe_rgb_gamma_2_203",
                colorants: ADOBE_RGB_D50,
                curve: curv_table(&[564]),
                named: None,
                primaries: Primaries::AdobeRgb,
                tf: |t| *t == TransferFunction::Gamma(564.0 / 256.0),
                converts_with: None,
            },
            Case {
                name: "adobe_rgb_gamma_2_25",
                colorants: ADOBE_RGB_D50,
                curve: gamma_tag(2.25),
                named: None,
                primaries: Primaries::AdobeRgb,
                tf: |t| *t == TransferFunction::Gamma(2.25),
                converts_with: None,
            },
            Case {
                name: "adobe_rgb_srgb_curve",
                colorants: ADOBE_RGB_D50,
                curve: srgb_para_tag(),
                named: None,
                primaries: Primaries::AdobeRgb,
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "prophoto_gamma_1_8",
                colorants: PROPHOTO_D50,
                curve: gamma_tag(1.8),
                named: Some(pro_gamma(461.0 / 256.0)),
                primaries: Primaries::ProPhotoRgb,
                tf: is_gamma,
                converts_with: None,
            },
            Case {
                name: "prophoto_para_type0_gamma_1_8005",
                colorants: PROPHOTO_D50,
                curve: para_tag(0, &[1.8005]),
                named: Some(pro_gamma(117998.0 / 65536.0)),
                primaries: Primaries::ProPhotoRgb,
                tf: is_gamma,
                converts_with: None,
            },
            Case {
                name: "prophoto_para_type0_gamma_1_802",
                colorants: PROPHOTO_D50,
                curve: para_tag(0, &[1.802]),
                named: None,
                primaries: Primaries::ProPhotoRgb,
                tf: is_gamma,
                converts_with: None,
            },
            Case {
                name: "prophoto_gamma_1_85",
                colorants: PROPHOTO_D50,
                curve: gamma_tag(1.85),
                named: None,
                primaries: Primaries::ProPhotoRgb,
                tf: |t| *t == TransferFunction::Gamma(474.0 / 256.0),
                converts_with: None,
            },
            Case {
                name: "prophoto_romm_para",
                colorants: PROPHOTO_D50,
                curve: romm_para_tag(),
                named: None,
                primaries: Primaries::ProPhotoRgb,
                tf: |t| *t == TransferFunction::Custom,
                converts_with: Some(|t| *t == TransferFunction::ProPhotoRgb),
            },
            Case {
                name: "prophoto_romm_sampled_table",
                colorants: PROPHOTO_D50,
                curve: sampled_curve(|x| prophoto().to_linear(x)),
                named: None,
                primaries: Primaries::ProPhotoRgb,
                tf: |t| *t == TransferFunction::Custom,
                converts_with: Some(|t| *t == TransferFunction::ProPhotoRgb),
            },
            Case {
                name: "prophoto_srgb_curve",
                colorants: PROPHOTO_D50,
                curve: srgb_para_tag(),
                named: None,
                primaries: Primaries::ProPhotoRgb,
                tf: |t| *t == TransferFunction::Srgb,
                converts_with: None,
            },
            Case {
                name: "prophoto_linear",
                colorants: PROPHOTO_D50,
                curve: gamma_tag(1.0),
                named: None,
                primaries: Primaries::ProPhotoRgb,
                tf: |t| *t == TransferFunction::Linear,
                converts_with: None,
            },
        ]
    }

    #[test]
    fn icc_standard_profiles_map_to_the_matching_named_space() {
        for c in cases() {
            let cs = rgb_profile(c.colorants, c.curve.clone())
                .to_color_space()
                .unwrap();
            assert_eq!(cs.primaries(), c.primaries, "{}: primaries", c.name);
            let tf = cs.transfer_function();
            assert!((c.tf)(&tf), "{}: {tf:?}", c.name);
            let ch = cs.channel_transfer_functions();
            assert!(ch[1] == ch[0] && ch[2] == ch[0], "{}: {ch:?}", c.name);
            match c.converts_with {
                Some(f) => assert!(f(&ch[0]), "{}: converts with {:?}", c.name, ch[0]),
                None => assert_eq!(ch[0], tf, "{}", c.name),
            }
            match &c.named {
                Some(n) => assert_eq!(&cs, n, "{}", c.name),
                None => assert_eq!(cs.description(), "ICC RGB", "{}", c.name),
            }
        }
    }

    #[test]
    fn icc_named_profiles_are_pairwise_distinct() {
        let all: Vec<ColorSpace> = [
            (SRGB_D50, srgb_para_tag()),
            (DISPLAY_P3_D50, srgb_para_tag()),
            (ADOBE_RGB_D50, gamma_tag(2.1992188)),
            (PROPHOTO_D50, gamma_tag(1.8)),
        ]
        .into_iter()
        .map(|(g, t)| rgb_profile(g, t).to_color_space().unwrap())
        .collect();
        for i in 0..all.len() {
            for j in 0..all.len() {
                assert_eq!(i == j, all[i] == all[j], "{i} vs {j}");
            }
        }
    }

    #[test]
    fn icc_prophoto_keeps_its_d50_white_and_qt_matrix() {
        // ProPhoto RGB is defined relative to D50: the white point stays D50 and
        // the RGB -> XYZ matrix matches the published ROMM RGB matrix.
        let cs = rgb_profile(PROPHOTO_D50, gamma_tag(1.8))
            .to_color_space()
            .unwrap();
        assert_eq!(cs.primary_points().white_point, PrimaryPoints::D50);
        let m = cs.rgb_to_xyz_matrix();
        let romm = [
            [0.7977, 0.1352, 0.0313],
            [0.2880, 0.7119, 0.0001],
            [0.0000, 0.0000, 0.8249],
        ];
        for r in 0..3 {
            for c in 0..3 {
                assert!(
                    (m[r][c] - romm[r][c]).abs() < 1e-3,
                    "[{r}][{c}] = {}",
                    m[r][c]
                );
            }
        }
        let custom = rgb_profile(PROPHOTO_D50, gamma_tag(2.2))
            .to_color_space()
            .unwrap();
        assert_eq!(custom.primaries(), Primaries::ProPhotoRgb);
        assert_eq!(custom.primary_points().white_point, PrimaryPoints::D50);
    }

    #[test]
    fn icc_display_p3_matches_color_space_display_p3_exactly() {
        let cs = rgb_profile(DISPLAY_P3_D50, srgb_para_tag())
            .to_color_space()
            .unwrap();
        let p3 = ColorSpace::display_p3();
        assert_eq!(cs.primaries(), p3.primaries());
        assert_eq!(cs.primary_points(), p3.primary_points());
        assert_eq!(cs.transfer_function(), p3.transfer_function());
        assert_eq!(cs.primary_points().white_point, PrimaryPoints::D65);
        let g22 = rgb_profile(DISPLAY_P3_D50, gamma_tag(2.2))
            .to_color_space()
            .unwrap();
        assert_eq!(g22.primaries(), p3.primaries());
    }

    #[test]
    fn named_spaces_use_qt_primaries_and_white_points() {
        // sRGB / DCI-P3-D65 / Adobe RGB share D65 (0.3127, 0.3290); ProPhoto uses D50 (0.3457, 0.3585).
        let p = |x, y| PointF { x, y };
        let table: [(ColorSpace, PointF, [PointF; 3]); 4] = [
            (
                ColorSpace::srgb(),
                p(0.3127, 0.3290),
                [p(0.64, 0.33), p(0.30, 0.60), p(0.15, 0.06)],
            ),
            (
                ColorSpace::display_p3(),
                p(0.3127, 0.3290),
                [p(0.68, 0.32), p(0.265, 0.69), p(0.15, 0.06)],
            ),
            (
                ColorSpace::adobe_rgb(),
                p(0.3127, 0.3290),
                [p(0.64, 0.33), p(0.21, 0.71), p(0.15, 0.06)],
            ),
            (
                prophoto(),
                p(0.3457, 0.3585),
                [p(0.7347, 0.2653), p(0.1596, 0.8404), p(0.0366, 0.0001)],
            ),
        ];
        for (cs, white, rgb) in table {
            let pts = cs.primary_points();
            assert_eq!(pts.white_point, white, "{}", cs.description());
            assert_eq!(
                [pts.red_point, pts.green_point, pts.blue_point],
                rgb,
                "{}",
                cs.description()
            );
            let m = cs.rgb_to_xyz_matrix();
            let sum = |r: usize| m[r][0] + m[r][1] + m[r][2];
            let w = [white.x / white.y, 1.0, (1.0 - white.x - white.y) / white.y];
            for (r, &want) in w.iter().enumerate() {
                assert!(
                    (sum(r) - want).abs() < 1e-4,
                    "{} row {r}: {}",
                    cs.description(),
                    sum(r)
                );
            }
        }
        // sRGB -> XYZ (D65), IEC 61966-2-1.
        let m = ColorSpace::srgb().rgb_to_xyz_matrix();
        let srgb = [
            [0.4124, 0.3576, 0.1805],
            [0.2126, 0.7152, 0.0722],
            [0.0193, 0.1192, 0.9505],
        ];
        for r in 0..3 {
            for c in 0..3 {
                assert!(
                    (m[r][c] - srgb[r][c]).abs() < 1e-3,
                    "[{r}][{c}] = {}",
                    m[r][c]
                );
            }
        }
    }

    #[test]
    fn icc_profiles_convert_like_qt() {
        // Reference values measured with PySide6 6.11.2: (source space, input, output in sRGB).
        let p3 = rgb_profile(DISPLAY_P3_D50, srgb_para_tag());
        let adobe = rgb_profile(ADOBE_RGB_D50, gamma_tag(2.1992188));
        let pro = rgb_profile(PROPHOTO_D50, gamma_tag(1.8));
        type Row<'a> = (&'a IccProfile, (u8, u8, u8), (u8, u8, u8));
        let rows: [Row; 8] = [
            (&p3, (200, 100, 50), (215, 93, 31)),
            (&p3, (30, 160, 220), (0, 163, 226)),
            (&p3, (128, 128, 128), (128, 128, 128)),
            (&adobe, (200, 100, 50), (227, 100, 42)),
            (&adobe, (30, 160, 220), (0, 161, 223)),
            (&adobe, (128, 128, 128), (129, 129, 129)),
            (&pro, (200, 100, 50), (255, 80, 46)),
            (&pro, (128, 128, 128), (146, 146, 146)),
        ];
        for (profile, input, expect) in rows {
            let cs = profile.to_color_space().unwrap();
            let (r, g, b, _) = cs
                .transformation_to_color_space(&ColorSpace::srgb())
                .map_rgba_u8(input.0, input.1, input.2, 255);
            for (got, want) in [(r, expect.0), (g, expect.1), (b, expect.2)] {
                assert!(
                    (got as i32 - want as i32).abs() <= 2,
                    "{} {input:?}: got {:?}, want {expect:?}",
                    cs.description(),
                    (r, g, b)
                );
            }
        }
    }

    #[test]
    fn prophoto_dark_tones_convert_like_qt() {
        // Reference conversions to sRGB measured with PySide6 6.11.2.
        let named = prophoto();
        let romm = rgb_profile(PROPHOTO_D50, romm_para_tag())
            .to_color_space()
            .unwrap();
        let pure = rgb_profile(PROPHOTO_D50, gamma_tag(1.8))
            .to_color_space()
            .unwrap();
        assert_eq!(romm.transfer_function(), TransferFunction::Custom);
        assert_eq!(
            romm.channel_transfer_functions(),
            [TransferFunction::ProPhotoRgb; 3]
        );
        type Rgb = (f32, f32, f32);
        let toe: [(Rgb, Rgb); 9] = [
            ((0.004, 0.004, 0.004), (0.003235, 0.003235, 0.003235)),
            ((0.01, 0.01, 0.01), (0.008072, 0.008072, 0.008072)),
            ((0.02, 0.02, 0.02), (0.016159, 0.016159, 0.016159)),
            ((0.03, 0.03, 0.03), (0.024231, 0.024231, 0.024231)),
            ((0.035, 0.035, 0.035), (0.030945, 0.030945, 0.030945)),
            ((0.05, 0.05, 0.05), (0.056565, 0.056565, 0.056565)),
            ((0.03, 0.02, 0.01), (0.03505, 0.014328, 0.006699)),
            ((0.02, 0.025, 0.015), (0.014466, 0.021134, 0.010834)),
            ((0.5, 0.5, 0.5), (0.57232, 0.57232, 0.57232)),
        ];
        let gamma: [(Rgb, Rgb); 5] = [
            ((0.004, 0.004, 0.004), (0.000626, 0.000626, 0.000626)),
            ((0.01, 0.01, 0.01), (0.003235, 0.003235, 0.003235)),
            ((0.02, 0.02, 0.02), (0.011276, 0.011276, 0.011276)),
            ((0.03, 0.02, 0.01), (0.038376, 0.00853, 0.001831)),
            ((0.5, 0.5, 0.5), (0.572168, 0.572168, 0.572168)),
        ];
        let cases = [(&named, &toe[..]), (&romm, &toe[..]), (&pure, &gamma[..])];
        for (cs, rows) in cases {
            let t = cs.transformation_to_color_space(&ColorSpace::srgb());
            for &((r, g, b), want) in rows {
                let got = t.map_rgb(r, g, b);
                let ok = |a: f32, w: f32| (a - w).abs() <= 3e-4;
                assert!(
                    ok(got.0, want.0) && ok(got.1, want.1) && ok(got.2, want.2),
                    "{:?} {:?}: got {got:?}, want {want:?}",
                    cs.transfer_function(),
                    (r, g, b)
                );
            }
        }
    }

    #[test]
    fn prophoto_scalar_curve_has_qt_linear_toe() {
        // Neutral greys between ProPhoto RGB and linear sRGB measured with PySide6 6.11.2
        // (inputs quantized to 16-bit precision).
        let pro = prophoto();
        let q = |v: f32| (v * 65535.0).round() / 65535.0;
        for (encoded, linear) in [
            (0.004, 0.0002441),
            (0.01, 0.0006256),
            (0.02, 0.0012512),
            (0.03, 0.0018769),
            (0.05, 0.0045472),
            (0.5, 0.28719),
        ] {
            let got = pro.to_linear(q(encoded));
            assert!((got - linear).abs() <= 2e-5, "to_linear({encoded}) = {got}");
        }
        for (linear, encoded) in [
            (0.0005, 0.0080568),
            (0.001, 0.0161135),
            (0.0015, 0.0239261),
            (0.003, 0.039704),
            (0.01, 0.077409),
            (0.2, 0.408957),
        ] {
            let got = pro.to_encoded(q(linear));
            assert!(
                (got - encoded).abs() <= 2e-5,
                "to_encoded({linear}) = {got}"
            );
        }
    }

    #[test]
    fn icc_divergent_curves_are_applied_per_channel() {
        let profile =
            rgb_profile_curves(SRGB_D50, [gamma_tag(2.2), gamma_tag(1.0), srgb_para_tag()]);
        let cs = profile.to_color_space().unwrap();
        assert_eq!(cs.primaries(), Primaries::Srgb);
        assert_eq!(cs.transfer_function(), TransferFunction::Custom);
        let ch = cs.channel_transfer_functions();
        assert!(
            matches!(ch[0], TransferFunction::Gamma(g) if (g - 2.2).abs() < 0.01),
            "{ch:?}"
        );
        assert_eq!(ch[1], TransferFunction::Linear);
        assert_eq!(ch[2], TransferFunction::Srgb);
        assert!(!cs.is_linear());
        assert_ne!(cs, ColorSpace::srgb());

        let to_lin = cs.transformation_to_color_space(&ColorSpace::linear_srgb());
        let near = |a: f32, b: f32| (a - b).abs() < 5e-3;
        let (r, _, _) = to_lin.map_rgb(0.5, 0.0, 0.0);
        assert!(near(r, 0.5f32.powf(2.2)), "{r}");
        let (_, g, _) = to_lin.map_rgb(0.0, 0.5, 0.0);
        assert!(near(g, 0.5), "{g}");
        let (_, _, b) = to_lin.map_rgb(0.0, 0.0, 0.5);
        assert!(near(b, ColorSpace::srgb().to_linear(0.5)), "{b}");

        let from_lin = ColorSpace::linear_srgb().transformation_to_color_space(&cs);
        let (r, _, _) = from_lin.map_rgb(0.25, 0.0, 0.0);
        assert!(near(r, 0.25f32.powf(1.0 / 2.2)), "{r}");
        let (_, g, _) = from_lin.map_rgb(0.0, 0.25, 0.0);
        assert!(near(g, 0.25), "{g}");
        let (_, _, b) = from_lin.map_rgb(0.0, 0.0, 0.25);
        assert!(near(b, ColorSpace::srgb().to_encoded(0.25)), "{b}");

        assert!((cs.to_linear_channel(0, 0.5) - 0.5f32.powf(2.2)).abs() < 1e-3);

        // Reference values measured with PySide6 6.11.2 for the same divergent profile.
        type Rgb = (u8, u8, u8);
        let rows: [(ColorSpace, Rgb, Rgb); 5] = [
            (ColorSpace::srgb(), (200, 100, 50), (201, 168, 50)),
            (ColorSpace::srgb(), (64, 128, 192), (62, 188, 192)),
            (ColorSpace::srgb(), (0, 128, 0), (0, 188, 0)),
            (ColorSpace::linear_srgb(), (200, 100, 50), (149, 100, 8)),
            (ColorSpace::linear_srgb(), (64, 128, 192), (12, 128, 134)),
        ];
        for (dst, input, want) in rows {
            let (r, g, b, _) = cs
                .transformation_to_color_space(&dst)
                .map_rgba_u8(input.0, input.1, input.2, 255);
            let ok = |a: u8, w: u8| (a as i32 - w as i32).abs() <= 2;
            assert!(
                ok(r, want.0) && ok(g, want.1) && ok(b, want.2),
                "{input:?} -> {}: got {:?}, want {want:?}",
                dst.description(),
                (r, g, b)
            );
        }
    }

    #[test]
    fn icc_divergent_curves_scalar_api_matches_qt_grayscale() {
        // Grayscale scalar decode/encode reference values measured with PySide6 6.11.2.
        let cs = rgb_profile_curves(SRGB_D50, [gamma_tag(2.2), gamma_tag(1.0), srgb_para_tag()])
            .to_color_space()
            .unwrap();
        assert_eq!(cs.transfer_function(), TransferFunction::Custom);
        for (encoded, linear) in [
            (0.05, 0.036271),
            (0.1, 0.073762),
            (0.25, 0.192889),
            (0.5, 0.419852),
            (0.75, 0.687495),
        ] {
            let got = cs.to_linear(encoded);
            assert!((got - linear).abs() <= 1e-3, "to_linear({encoded}) = {got}");
        }
        for (linear, encoded) in [(0.05, 0.256092), (0.1, 0.350988), (0.5, 0.729656)] {
            let got = cs.to_encoded(linear);
            assert!(
                (got - encoded).abs() <= 1e-3,
                "to_encoded({linear}) = {got}"
            );
        }
        let bare = cs.with_transfer_function(TransferFunction::Custom);
        assert_eq!(bare.to_linear(0.5), 0.5);
        assert_eq!(bare.to_encoded(0.5), 0.5);
    }

    #[test]
    fn icc_gray_ktrc_converts_like_qt() {
        // Grayscale `kTRC` reference values measured with PySide6 6.11.2.
        let d50 = PrimaryPoints::D50;
        let wtpt = xyz_tag([d50.x / d50.y, 1.0, (1.0 - d50.x - d50.y) / d50.y]);
        let input = [0u8, 5, 10, 30, 64, 128, 200, 255];
        type Row = (Vec<u8>, fn(&TransferFunction) -> bool, [u8; 8]);
        let rows: [Row; 5] = [
            (
                gamma_tag(2.2),
                |t| matches!(t, TransferFunction::Gamma(_)),
                [0, 1, 2, 24, 62, 129, 201, 255],
            ),
            (
                srgb_para_tag(),
                |t| *t == TransferFunction::Srgb,
                [0, 5, 10, 30, 64, 128, 200, 255],
            ),
            (
                gamma_tag(1.0),
                |t| *t == TransferFunction::Linear,
                [0, 38, 56, 96, 137, 188, 229, 255],
            ),
            (
                sampled_curve(|x| x.powf(2.2)),
                |t| *t == TransferFunction::Custom,
                [0, 1, 2, 24, 62, 129, 201, 255],
            ),
            (
                romm_para_tag(),
                |t| *t == TransferFunction::Custom,
                [0, 4, 10, 40, 81, 146, 210, 255],
            ),
        ];
        for (ktrc, label, want) in rows {
            let gray = build(b"GRAY", &[(*b"kTRC", ktrc), (*b"wtpt", wtpt.clone())])
                .to_color_space()
                .unwrap();
            assert!(label(&gray.transfer_function()), "{gray:?}");
            let t = gray.transformation_to_color_space(&ColorSpace::srgb());
            for (v, w) in input.into_iter().zip(want) {
                let (r, g, b, _) = t.map_rgba_u8(v, v, v, 255);
                assert!(
                    r == g && g == b && (r as i32 - w as i32).abs() <= 1,
                    "{:?} {v}: got {:?}, want {w}",
                    gray.transfer_function(),
                    (r, g, b)
                );
            }
        }
    }

    #[test]
    fn icc_nearly_identical_tables_share_one_fitted_curve() {
        // Three tables whose fitted gammas differ by less than 1e-4 relative share one curve
        // and stay `Custom` (PySide6 6.11.2).
        let tables = [2.2f32, 2.20005, 2.2001].map(|g| sampled_curve(|x| x.powf(g)));
        let profile = rgb_profile_curves(ADOBE_RGB_D50, tables);
        let fitted = [b"rTRC", b"gTRC", b"bTRC"].map(|s| profile.trc_tag(s).unwrap());
        assert!(
            fitted[0] != fitted[1] || fitted[1] != fitted[2],
            "{fitted:?}"
        );
        let cs = profile.to_color_space().unwrap();
        assert_eq!(cs.primaries(), Primaries::AdobeRgb);
        assert_eq!(cs.transfer_function(), TransferFunction::Custom);
        let ch = cs.channel_transfer_functions();
        assert!(ch[1] == ch[0] && ch[2] == ch[0], "{ch:?}");
        let fit = |t: TransferFunction| match t {
            TransferFunction::Gamma(g) => g,
            other => panic!("{other:?}"),
        };
        assert!(
            (fit(ch[0]) - fit(fitted[0].tf)).abs() <= 1e-4 * 2.2,
            "{ch:?}"
        );
        assert_ne!(cs, ColorSpace::adobe_rgb());

        let tables = [2.2f32, 2.3, 2.4].map(|g| sampled_curve(|x| x.powf(g)));
        let cs = rgb_profile_curves(ADOBE_RGB_D50, tables)
            .to_color_space()
            .unwrap();
        assert_eq!(cs.transfer_function(), TransferFunction::Custom);
        let ch = cs.channel_transfer_functions();
        assert!(ch[0] != ch[1] && ch[1] != ch[2], "{ch:?}");
    }

    #[test]
    fn icc_equal_tables_are_one_custom_curve() {
        // Identical gamma 2.2 tables on every channel report `Custom` (PySide6 6.11.2) and
        // convert through one fitted gamma.
        let t = sampled_curve(|x| x.powf(2.2));
        let cs = rgb_profile_curves(SRGB_D50, [t.clone(), t.clone(), t])
            .to_color_space()
            .unwrap();
        assert_eq!(cs.transfer_function(), TransferFunction::Custom);
        let ch = cs.channel_transfer_functions();
        assert!(
            matches!(ch[0], TransferFunction::Gamma(g) if (g - 2.2).abs() < 0.01),
            "{ch:?}"
        );
        assert!(ch.iter().all(|c| *c == ch[0]));
        let want = ColorSpace::decode(ch[0], 0.5);
        assert!((cs.to_linear(0.5) - want).abs() <= 1e-6, "{want}");
    }

    fn malformed_curves() -> Vec<(&'static str, Vec<u8>)> {
        let mut huge = b"curv\0\0\0\0".to_vec();
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        let mut short = b"curv\0\0\0\0".to_vec();
        short.extend_from_slice(&4u32.to_be_bytes());
        short.extend_from_slice(&[0xFF, 0xFF]);
        vec![
            ("empty_tag", Vec::new()),
            ("unknown_type", b"mft2\0\0\0\0\0\0\0\0".to_vec()),
            ("curv_count_beyond_tag", huge),
            ("curv_table_truncated", short),
            ("curv_gamma_zero", gamma_tag(0.0)),
            (
                "para_unknown_function",
                para_tag(9, &[2.4, 1.0, 0.0, 0.0, 0.0]),
            ),
            ("para_gamma_zero", para_tag(3, &[0.0, 1.0, 0.0, 0.0, 0.0])),
            ("para_gamma_negative", para_tag(0, &[-2.0])),
            (
                "para_a_zero",
                para_tag(3, &[2.4, 0.0, 0.055, 1.0 / 12.92, 0.04045]),
            ),
            ("para_params_truncated", para_tag(4, &[2.4, 1.0, 0.0])),
            (
                "para_overflows_to_infinity",
                para_tag(3, &[30000.0, 30000.0, 0.0, 0.0, 0.5]),
            ),
        ]
    }

    #[test]
    fn icc_malformed_curves_have_a_defined_fallback() {
        let base = rgb_profile(DISPLAY_P3_D50, srgb_para_tag());
        for (name, bad) in malformed_curves() {
            let one = build(b"GRAY", &[(*b"kTRC", bad.clone())]);
            assert!(one.trc_tag(b"kTRC").is_none(), "{name}");
            assert!(one.to_color_space().unwrap().is_linear(), "{name}");

            let all = with_trcs(
                &base,
                [Some(bad.clone()), Some(bad.clone()), Some(bad.clone())],
            );
            assert_eq!(
                all.to_color_space().unwrap(),
                ColorSpace::display_p3(),
                "{name}"
            );

            let some = with_trcs(&base, [Some(bad.clone()), Some(gamma_tag(2.2)), Some(bad)]);
            let cs = some.to_color_space().unwrap();
            assert_eq!(
                cs.primaries(),
                ColorSpace::display_p3().primaries(),
                "{name}"
            );
            assert!(
                matches!(cs.transfer_function(), TransferFunction::Gamma(g) if (g - 2.2).abs() < 0.01),
                "{name}: {:?}",
                cs.transfer_function()
            );
            assert_eq!(
                cs.channel_transfer_functions()[0],
                cs.transfer_function(),
                "{name}"
            );
        }
        let none = with_trcs(&base, [None, None, None]);
        assert_eq!(none.to_color_space().unwrap(), ColorSpace::display_p3());
    }

    #[test]
    fn icc_divergent_and_malformed_curves_mix() {
        let base = rgb_profile(SRGB_D50, srgb_para_tag());
        let p = with_trcs(
            &base,
            [
                Some(gamma_tag(2.2)),
                Some(gamma_tag(0.0)),
                Some(gamma_tag(1.0)),
            ],
        );
        let cs = p.to_color_space().unwrap();
        assert_eq!(cs.transfer_function(), TransferFunction::Custom);
        let ch = cs.channel_transfer_functions();
        assert!(matches!(ch[0], TransferFunction::Gamma(g) if (g - 2.2).abs() < 0.01));
        assert_eq!(ch[1], ch[0]);
        assert_eq!(ch[2], TransferFunction::Linear);
        for to in [ColorSpace::srgb(), ColorSpace::linear_srgb()] {
            let (r, g, b) = cs.transformation_to_color_space(&to).map_rgb(0.3, 0.6, 0.9);
            assert!(r.is_finite() && g.is_finite() && b.is_finite());
        }
    }

    #[test]
    fn icc_malformed_colorants_fall_back_to_srgb() {
        let good = rgb_profile(DISPLAY_P3_D50, srgb_para_tag());
        let mut tags: Vec<([u8; 4], Vec<u8>)> = vec![
            (*b"gXYZ", good.tag(b"gXYZ").unwrap().to_vec()),
            (*b"bXYZ", good.tag(b"bXYZ").unwrap().to_vec()),
            (*b"rTRC", srgb_para_tag()),
        ];
        let mut with_zero = tags.clone();
        with_zero.push((*b"rXYZ", xyz_tag([0.0, 0.0, 0.0])));
        assert_eq!(
            build(b"RGB ", &with_zero).to_color_space().unwrap(),
            ColorSpace::srgb()
        );
        tags.push((*b"rXYZ", good.tag(b"rXYZ").unwrap()[..12].to_vec()));
        assert_eq!(
            build(b"RGB ", &tags).to_color_space().unwrap(),
            ColorSpace::srgb()
        );
        let bare = build(b"RGB ", &[(*b"rTRC", srgb_para_tag())]);
        assert_eq!(bare.to_color_space().unwrap(), ColorSpace::srgb());
    }

    #[test]
    fn icc_from_bytes_validates_profile_size() {
        let mut raw = vec![0u8; 128];
        raw[16..20].copy_from_slice(b"RGB ");
        raw[36..40].copy_from_slice(b"acsp");

        raw[0..4].copy_from_slice(&0u32.to_be_bytes());
        assert!(IccProfile::from_bytes(&raw).is_none());
        raw[0..4].copy_from_slice(&127u32.to_be_bytes());
        assert!(IccProfile::from_bytes(&raw).is_none());

        raw[0..4].copy_from_slice(&129u32.to_be_bytes());
        assert!(IccProfile::from_bytes(&raw).is_none());

        raw[0..4].copy_from_slice(&128u32.to_be_bytes());
        assert!(IccProfile::from_bytes(&raw).is_some());
    }

    #[test]
    fn icc_bradford_rejects_degenerate_xyz() {
        assert!(IccProfile::d50_xyz_to_d65_xy([0.0, 0.0, 0.0]).is_none());
        assert!(IccProfile::d50_xyz_to_d65_xy([f32::NAN, 0.5, 0.5]).is_none());
        assert!(IccProfile::d50_xyz_to_d65_xy([f32::INFINITY, 0.5, 0.5]).is_none());
        assert!(IccProfile::d50_xyz_to_d65_xy([-1.0, -1.0, -1.0]).is_none());
    }
}
