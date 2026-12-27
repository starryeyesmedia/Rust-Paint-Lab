//! Extensible brush tip, dynamics response-curve, and natural-media preset model.
//!
//! All evaluation is deterministic and OS/GPU-independent (`#![forbid(unsafe_code)]`).
//! Version-2 presets remain interoperable with v1 `.rplbrush` presets via explicit
//! `from_v1` and `to_v1_fallback` conversions without breaking legacy files.

use crate::PaintError;
use crate::brush::{Brush, BrushKind};
use serde::{Deserialize, Serialize};

pub const MAX_CURVE_POINTS: usize = 32;
pub const MAX_DYNAMIC_MAPPINGS: usize = 24;
pub const MAX_PRESET_JSON_BYTES: usize = 32_768;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResponseCurve {
    #[default]
    Linear,
    Soft,
    Firm,
    SCurve,
    Custom {
        points: Vec<[f64; 2]>,
    },
}

impl ResponseCurve {
    pub fn validate(&self) -> bool {
        match self {
            Self::Linear | Self::Soft | Self::Firm | Self::SCurve => true,
            Self::Custom { points } => {
                if points.len() < 2 || points.len() > MAX_CURVE_POINTS {
                    return false;
                }
                let mut previous_x = -1.0_f64;
                for point in points {
                    if !point[0].is_finite()
                        || !point[1].is_finite()
                        || !(0.0..=1.0).contains(&point[0])
                        || !(0.0..=1.0).contains(&point[1])
                        || point[0] < previous_x
                    {
                        return false;
                    }
                    previous_x = point[0];
                }
                points[0][0] == 0.0 && points[points.len() - 1][0] == 1.0
            }
        }
    }

    pub fn evaluate(&self, input: f64) -> f64 {
        let x = if input.is_finite() {
            input.clamp(0.0, 1.0)
        } else {
            0.0
        };
        match self {
            Self::Linear => x,
            Self::Soft => x.sqrt(),
            Self::Firm => x * x,
            Self::SCurve => x * x * (3.0 - 2.0 * x),
            Self::Custom { points } => {
                if points.len() < 2 {
                    return x;
                }
                for pair in points.windows(2) {
                    let a = pair[0];
                    let b = pair[1];
                    if x <= b[0] {
                        let span = b[0] - a[0];
                        if span <= f64::EPSILON {
                            return b[1].clamp(0.0, 1.0);
                        }
                        let t = ((x - a[0]) / span).clamp(0.0, 1.0);
                        return (a[1] + (b[1] - a[1]) * t).clamp(0.0, 1.0);
                    }
                }
                points[points.len() - 1][1].clamp(0.0, 1.0)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicInput {
    Pressure,
    TiltAltitude,
    TiltAzimuth,
    Velocity,
    Direction,
    StrokeProgress,
    DeterministicRandom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DynamicTarget {
    Size,
    Opacity,
    Flow,
    Hardness,
    Rotation,
    Scatter,
    Spacing,
    TextureIntensity,
    ColorMix,
    Wetness,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicMapping {
    pub input: DynamicInput,
    pub target: DynamicTarget,
    pub curve: ResponseCurve,
    pub strength: f64,
    pub min_floor: f64,
}

impl DynamicMapping {
    pub fn validate(&self) -> bool {
        self.curve.validate()
            && self.strength.is_finite()
            && (0.0..=1.0).contains(&self.strength)
            && self.min_floor.is_finite()
            && (0.0..=1.0).contains(&self.min_floor)
    }

    pub fn modulate(&self, raw_input: f64) -> f64 {
        let curved = self.curve.evaluate(raw_input);
        let blended = 1.0 - self.strength + self.strength * curved;
        (self.min_floor + (1.0 - self.min_floor) * blended).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TipProfile {
    pub roundness: f64,
    pub rotation_rad: f64,
    pub scatter: f64,
    pub size_jitter: f64,
    pub opacity_jitter: f64,
    pub angle_jitter: f64,
    pub texture_grain: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dual_tip_scale: Option<f64>,
}

impl Default for TipProfile {
    fn default() -> Self {
        Self {
            roundness: 1.0,
            rotation_rad: 0.0,
            scatter: 0.0,
            size_jitter: 0.0,
            opacity_jitter: 0.0,
            angle_jitter: 0.0,
            texture_grain: 0.0,
            dual_tip_scale: None,
        }
    }
}

impl TipProfile {
    pub fn validate(&self) -> bool {
        self.roundness.is_finite()
            && (0.05..=1.0).contains(&self.roundness)
            && self.rotation_rad.is_finite()
            && self.rotation_rad.abs() <= 100.0
            && self.scatter.is_finite()
            && (0.0..=2.0).contains(&self.scatter)
            && [
                self.size_jitter,
                self.opacity_jitter,
                self.angle_jitter,
                self.texture_grain,
            ]
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            && self
                .dual_tip_scale
                .is_none_or(|s| s.is_finite() && (0.1..=2.0).contains(&s))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Graphite,
    Charcoal,
    Chalk,
    Pastel,
    Ink,
    Marker,
    Airbrush,
    Watercolor,
    Gouache,
    Acrylic,
    Oil,
    DryMedia,
    TexturedRaster,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NaturalMediaProfile {
    pub media: MediaKind,
    pub wetness: f64,
    pub dilution: f64,
    pub paint_load: f64,
    pub depletion_rate: f64,
    pub edge_accumulation: f64,
    pub paper_grain: f64,
    pub pigment_mix: f64,
}

impl NaturalMediaProfile {
    pub fn validate(&self) -> bool {
        [
            self.wetness,
            self.dilution,
            self.paint_load,
            self.depletion_rate,
            self.edge_accumulation,
            self.paper_grain,
            self.pigment_mix,
        ]
        .iter()
        .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
    }

    /// Distinguishes physically inspired wet/dry media profiles from
    /// conventional textured raster stamps.
    pub fn is_physically_inspired(&self) -> bool {
        !matches!(self.media, MediaKind::TexturedRaster)
            && (self.wetness > 0.0
                || self.depletion_rate > 0.0
                || self.edge_accumulation > 0.0
                || self.pigment_mix > 0.0
                || self.paper_grain > 0.0)
    }

    /// Compute remaining paint load after `distance_px` of travel along a stroke.
    pub fn remaining_load(&self, distance_px: f64) -> f64 {
        if !distance_px.is_finite() || distance_px <= 0.0 || self.depletion_rate <= 0.0 {
            return self.paint_load.clamp(0.0, 1.0);
        }
        let decay = (-self.depletion_rate * distance_px / 256.0).exp();
        (self.paint_load * decay).clamp(0.0, 1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrushCategory {
    Sketching,
    Inking,
    Painting,
    Watercolor,
    DryMedia,
    Airbrush,
    Texture,
    Erasers,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendedBrushPreset {
    pub id: String,
    pub name: String,
    pub category: BrushCategory,
    pub favorite: bool,
    pub base: Brush,
    pub tip: TipProfile,
    pub media: NaturalMediaProfile,
    pub dynamics: Vec<DynamicMapping>,
}

impl ExtendedBrushPreset {
    pub fn from_v1(id: impl Into<String>, name: impl Into<String>, base: Brush) -> Self {
        let (category, media, tip) = match base.kind {
            BrushKind::Pencil => (
                BrushCategory::Sketching,
                NaturalMediaProfile {
                    media: MediaKind::Graphite,
                    wetness: 0.0,
                    dilution: 0.0,
                    paint_load: 1.0,
                    depletion_rate: 0.05,
                    edge_accumulation: 0.0,
                    paper_grain: 0.75,
                    pigment_mix: 0.0,
                },
                TipProfile {
                    roundness: 0.85,
                    texture_grain: 0.7,
                    ..TipProfile::default()
                },
            ),
            BrushKind::Ink | BrushKind::Calligraphy => (
                BrushCategory::Inking,
                NaturalMediaProfile {
                    media: MediaKind::Ink,
                    wetness: 0.15,
                    dilution: 0.0,
                    paint_load: 1.0,
                    depletion_rate: 0.0,
                    edge_accumulation: 0.1,
                    paper_grain: 0.05,
                    pigment_mix: 0.0,
                },
                TipProfile {
                    roundness: if base.kind == BrushKind::Calligraphy {
                        0.28
                    } else {
                        1.0
                    },
                    rotation_rad: base.angle,
                    ..TipProfile::default()
                },
            ),
            BrushKind::Wash => (
                BrushCategory::Watercolor,
                NaturalMediaProfile {
                    media: MediaKind::Watercolor,
                    wetness: 0.85,
                    dilution: 0.75,
                    paint_load: 0.7,
                    depletion_rate: 0.35,
                    edge_accumulation: 0.65,
                    paper_grain: 0.45,
                    pigment_mix: 0.55,
                },
                TipProfile {
                    texture_grain: 0.35,
                    ..TipProfile::default()
                },
            ),
            BrushKind::Airbrush => (
                BrushCategory::Airbrush,
                NaturalMediaProfile {
                    media: MediaKind::Airbrush,
                    wetness: 0.0,
                    dilution: 0.0,
                    paint_load: 1.0,
                    depletion_rate: 0.0,
                    edge_accumulation: 0.0,
                    paper_grain: 0.0,
                    pigment_mix: 0.0,
                },
                TipProfile::default(),
            ),
            BrushKind::Marker => (
                BrushCategory::Inking,
                NaturalMediaProfile {
                    media: MediaKind::Marker,
                    wetness: 0.25,
                    dilution: 0.2,
                    paint_load: 0.9,
                    depletion_rate: 0.05,
                    edge_accumulation: 0.2,
                    paper_grain: 0.1,
                    pigment_mix: 0.15,
                },
                TipProfile {
                    roundness: 0.45,
                    ..TipProfile::default()
                },
            ),
            BrushKind::Eraser => (
                BrushCategory::Erasers,
                NaturalMediaProfile {
                    media: MediaKind::DryMedia,
                    wetness: 0.0,
                    dilution: 0.0,
                    paint_load: 1.0,
                    depletion_rate: 0.0,
                    edge_accumulation: 0.0,
                    paper_grain: 0.0,
                    pigment_mix: 0.0,
                },
                TipProfile::default(),
            ),
            BrushKind::Textured => (
                BrushCategory::Texture,
                NaturalMediaProfile {
                    media: MediaKind::TexturedRaster,
                    wetness: 0.0,
                    dilution: 0.0,
                    paint_load: 1.0,
                    depletion_rate: 0.0,
                    edge_accumulation: 0.0,
                    paper_grain: 0.6,
                    pigment_mix: 0.0,
                },
                TipProfile {
                    texture_grain: 0.8,
                    scatter: 0.12,
                    ..TipProfile::default()
                },
            ),
            BrushKind::Round | BrushKind::Soft => (
                BrushCategory::Painting,
                NaturalMediaProfile {
                    media: MediaKind::Acrylic,
                    wetness: 0.35,
                    dilution: 0.1,
                    paint_load: 0.95,
                    depletion_rate: 0.1,
                    edge_accumulation: 0.05,
                    paper_grain: 0.15,
                    pigment_mix: 0.35,
                },
                TipProfile::default(),
            ),
        };
        let mut dynamics = Vec::new();
        if base.pressure_size {
            dynamics.push(DynamicMapping {
                input: DynamicInput::Pressure,
                target: DynamicTarget::Size,
                curve: ResponseCurve::Linear,
                strength: 1.0,
                min_floor: 0.05,
            });
        }
        if base.pressure_opacity {
            dynamics.push(DynamicMapping {
                input: DynamicInput::Pressure,
                target: DynamicTarget::Opacity,
                curve: ResponseCurve::Soft,
                strength: 1.0,
                min_floor: 0.05,
            });
        }
        Self {
            id: id.into(),
            name: name.into(),
            category,
            favorite: false,
            base,
            tip,
            media,
            dynamics,
        }
    }

    pub fn to_v1_fallback(&self) -> Brush {
        self.base.clone()
    }

    pub fn validate(&self) -> bool {
        !self.id.trim().is_empty()
            && self.id.len() <= 96
            && !self.name.trim().is_empty()
            && self.name.len() <= 128
            && self.base.validate()
            && self.tip.validate()
            && self.media.validate()
            && self.dynamics.len() <= MAX_DYNAMIC_MAPPINGS
            && self.dynamics.iter().all(DynamicMapping::validate)
    }

    pub fn encode_v2(&self) -> Result<String, PaintError> {
        if !self.validate() {
            return Err(PaintError::Invalid);
        }
        Ok(serde_json::to_string_pretty(
            &serde_json::json!({"version": 2, "preset": self}),
        )?)
    }

    pub fn decode_v2(text: &str) -> Result<Self, PaintError> {
        if text.len() > MAX_PRESET_JSON_BYTES {
            return Err(PaintError::Limit);
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope {
            version: u32,
            preset: ExtendedBrushPreset,
        }
        let envelope: Envelope = serde_json::from_str(text)?;
        if envelope.version != 2 || !envelope.preset.validate() {
            return Err(PaintError::Invalid);
        }
        Ok(envelope.preset)
    }
}

/// Deterministic pseudo-random value in `[0.0, 1.0]` keyed by stroke and dab index.
pub fn deterministic_dab_random(stroke_id: u64, dab_index: u64, salt: u64) -> f64 {
    let mut x = stroke_id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ dab_index.wrapping_mul(0xbf58_476d_1ce4_e5b9)
        ^ salt.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 11) as f64 / ((1_u64 << 53) as f64)
}

/// Curated default brush collection with distinct physical/stylistic behavior.
pub fn default_library() -> Vec<ExtendedBrushPreset> {
    let mut presets = vec![
        ExtendedBrushPreset::from_v1(
            "bp-graphite-hb",
            "HB Graphite Pencil",
            Brush::preset(BrushKind::Pencil),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-ink-liner",
            "Technical Ink Liner",
            Brush::preset(BrushKind::Ink),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-calligraphy-nib",
            "Flat Calligraphy Nib",
            Brush::preset(BrushKind::Calligraphy),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-round-paint",
            "Studio Round Paint",
            Brush::preset(BrushKind::Round),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-soft-blend",
            "Soft Blending Round",
            Brush::preset(BrushKind::Soft),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-watercolor-wash",
            "Wet Watercolor Wash",
            Brush::preset(BrushKind::Wash),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-alcohol-marker",
            "Chisel Marker",
            Brush::preset(BrushKind::Marker),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-airbrush-fine",
            "Fine Airbrush",
            Brush::preset(BrushKind::Airbrush),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-textured-grain",
            "Dry Paper Grain",
            Brush::preset(BrushKind::Textured),
        ),
        ExtendedBrushPreset::from_v1(
            "bp-hard-eraser",
            "Clean Eraser",
            Brush::preset(BrushKind::Eraser),
        ),
    ];

    let mut charcoal = ExtendedBrushPreset::from_v1(
        "bp-vine-charcoal",
        "Vine Charcoal",
        Brush::preset(BrushKind::Textured),
    );
    charcoal.category = BrushCategory::DryMedia;
    charcoal.base.size = 24.0;
    charcoal.base.flow = 0.55;
    charcoal.tip.roundness = 0.6;
    charcoal.tip.scatter = 0.18;
    charcoal.tip.texture_grain = 0.9;
    charcoal.media = NaturalMediaProfile {
        media: MediaKind::Charcoal,
        wetness: 0.0,
        dilution: 0.0,
        paint_load: 0.9,
        depletion_rate: 0.25,
        edge_accumulation: 0.15,
        paper_grain: 0.92,
        pigment_mix: 0.2,
    };
    presets.push(charcoal);

    let mut oil = ExtendedBrushPreset::from_v1(
        "bp-impasto-oil",
        "Bristle Oil",
        Brush::preset(BrushKind::Round),
    );
    oil.category = BrushCategory::Painting;
    oil.base.size = 42.0;
    oil.base.flow = 0.75;
    oil.tip.roundness = 0.55;
    oil.tip.texture_grain = 0.45;
    oil.media = NaturalMediaProfile {
        media: MediaKind::Oil,
        wetness: 0.7,
        dilution: 0.15,
        paint_load: 0.85,
        depletion_rate: 0.4,
        edge_accumulation: 0.3,
        paper_grain: 0.35,
        pigment_mix: 0.75,
    };
    presets.push(oil);
    presets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_curves_are_bounded_and_monotonic() {
        let custom = ResponseCurve::Custom {
            points: vec![[0.0, 0.0], [0.25, 0.5], [1.0, 1.0]],
        };
        assert!(custom.validate());
        assert!((custom.evaluate(0.125) - 0.25).abs() < 1e-12);
        assert!((custom.evaluate(0.5) - (2.0 / 3.0)).abs() < 1e-12);
        assert_eq!(ResponseCurve::Soft.evaluate(0.25), 0.5);
        assert_eq!(ResponseCurve::Firm.evaluate(0.5), 0.25);
        assert_eq!(ResponseCurve::SCurve.evaluate(0.5), 0.5);

        let bad_order = ResponseCurve::Custom {
            points: vec![[0.0, 0.0], [0.6, 0.4], [0.4, 0.8], [1.0, 1.0]],
        };
        assert!(!bad_order.validate());
    }

    #[test]
    fn default_library_presets_validate_and_roundtrip_v2_json() {
        let library = default_library();
        assert_eq!(library.len(), 12);
        for preset in &library {
            assert!(preset.validate(), "preset {} failed validation", preset.id);
            let encoded = preset.encode_v2().unwrap();
            let decoded = ExtendedBrushPreset::decode_v2(&encoded).unwrap();
            assert_eq!(&decoded, preset);
            assert!(decoded.to_v1_fallback().validate());
        }
        let watercolor = library
            .iter()
            .find(|p| p.id == "bp-watercolor-wash")
            .unwrap();
        assert!(watercolor.media.is_physically_inspired());
        assert!(watercolor.media.remaining_load(256.0) < watercolor.media.paint_load);

        let textured = library
            .iter()
            .find(|p| p.id == "bp-textured-grain")
            .unwrap();
        assert!(!textured.media.is_physically_inspired());
    }

    #[test]
    fn deterministic_random_is_repeatable_and_in_unit_interval() {
        for dab in 0..64 {
            let a = deterministic_dab_random(7, dab, 1);
            let b = deterministic_dab_random(7, dab, 1);
            assert_eq!(a, b);
            assert!((0.0..=1.0).contains(&a));
        }
    }
}
