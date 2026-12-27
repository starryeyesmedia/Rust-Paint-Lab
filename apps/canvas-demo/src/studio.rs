//! Functional alpha controls. No widget is presented without an implemented action.
use crate::{
    gpu::{Failure, Renderer},
    image_placement::PendingImagePlacement,
    interaction::{CanvasSession, MouseEvent},
    scene::CanvasMapping,
};
use paint_document::{
    Blend, Engine,
    brush::{Brush, BrushKind},
    editing::{
        GradientKind, GradientRamp, Selection, SelectionKind, ShapeKind, gradient_parameter,
        selection_row_spans,
    },
    recovery::Recovery,
    storage::{self, Store},
    vector::VectorHandle,
};
use std::{path::PathBuf, time::Instant};
use winit::window::Window;

struct ReferenceImage {
    layout: crate::workspace::ReferenceLayout,
    texture: egui::TextureHandle,
    source_size: [u32; 2],
    viewport: Option<egui::Rect>,
    touches: crate::navigation::TouchNavigation,
    /// New references get one post-layout bounds correction so the persisted
    /// position reflects egui's realized title-bar and content size.
    initial_layout_pending: bool,
}

#[derive(Clone)]
struct RecentProjectCard {
    path: PathBuf,
    bytes: Option<u64>,
    dimensions: Option<(u32, u32, u32)>,
    opened_unix_seconds: u64,
    thumbnail: Option<egui::TextureHandle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionTransformKind {
    Move,
    Scale,
    Rotate,
}

#[derive(Debug, Clone)]
struct SelectionTransformDrag {
    pointer_id: u64,
    selection: Selection,
    kind: SelectionTransformKind,
    origin: [f64; 2],
    transform: [f64; 6],
}

fn selection_move_offset(
    origin: [f64; 2],
    current: [f64; 2],
    bounds: [f64; 4],
    document: [u32; 2],
) -> Option<[f64; 2]> {
    if document.contains(&0)
        || !origin
            .iter()
            .chain(current.iter())
            .chain(bounds.iter())
            .all(|value| value.is_finite())
        || bounds[2] <= bounds[0]
        || bounds[3] <= bounds[1]
        || bounds[0] < 0.0
        || bounds[1] < 0.0
        || bounds[2] > f64::from(document[0])
        || bounds[3] > f64::from(document[1])
    {
        return None;
    }
    let clamp_axis = |delta: f64, start: f64, end: f64, extent: u32| {
        delta.clamp(-start, f64::from(extent) - end)
    };
    Some([
        clamp_axis(current[0] - origin[0], bounds[0], bounds[2], document[0]),
        clamp_axis(current[1] - origin[1], bounds[1], bounds[3], document[1]),
    ])
}

fn selection_outline_points(selection: &Selection) -> Vec<[f64; 2]> {
    let [left, top, right, bottom] = selection.bounds();
    match selection.kind() {
        SelectionKind::Rectangle => {
            vec![[left, top], [right, top], [right, bottom], [left, bottom]]
        }
        SelectionKind::Ellipse => (0..64)
            .map(|index| {
                let angle = index as f64 * std::f64::consts::TAU / 64.0;
                [
                    (left + right) / 2.0 + angle.cos() * (right - left) / 2.0,
                    (top + bottom) / 2.0 + angle.sin() * (bottom - top) / 2.0,
                ]
            })
            .collect(),
        SelectionKind::Lasso => selection.points().to_vec(),
    }
}

fn transform_selection_point(transform: [f64; 6], point: [f64; 2]) -> [f64; 2] {
    [
        transform[0] * point[0] + transform[2] * point[1] + transform[4],
        transform[1] * point[0] + transform[3] * point[1] + transform[5],
    ]
}

fn transform_selection_outline(selection: &Selection, transform: [f64; 6]) -> Vec<[f64; 2]> {
    selection_outline_points(selection)
        .into_iter()
        .map(|point| transform_selection_point(transform, point))
        .collect()
}

fn clamp_selection_transform(
    selection: &Selection,
    mut transform: [f64; 6],
    document: [u32; 2],
) -> Option<[f64; 6]> {
    if document.contains(&0) || !transform.iter().all(|value| value.is_finite()) {
        return None;
    }
    let points = transform_selection_outline(selection, transform);
    if points.is_empty() || points.iter().flatten().any(|value| !value.is_finite()) {
        return None;
    }
    let bounds = points.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |bounds, point| {
            [
                bounds[0].min(point[0]),
                bounds[1].min(point[1]),
                bounds[2].max(point[0]),
                bounds[3].max(point[1]),
            ]
        },
    );
    let width = f64::from(document[0]);
    let height = f64::from(document[1]);
    if bounds[2] - bounds[0] > width || bounds[3] - bounds[1] > height {
        return None;
    }
    transform[4] += if bounds[0] < 0.0 {
        -bounds[0]
    } else if bounds[2] > width {
        width - bounds[2]
    } else {
        0.0
    };
    transform[5] += if bounds[1] < 0.0 {
        -bounds[1]
    } else if bounds[3] > height {
        height - bounds[3]
    } else {
        0.0
    };
    Some(transform)
}

fn selection_transform_matrix(
    kind: SelectionTransformKind,
    selection: &Selection,
    origin: [f64; 2],
    current: [f64; 2],
    document: [u32; 2],
    snap_rotation: bool,
) -> Option<[f64; 6]> {
    if !origin
        .iter()
        .chain(current.iter())
        .all(|value| value.is_finite())
    {
        return None;
    }
    let [left, top, right, bottom] = selection.bounds();
    let transform = match kind {
        SelectionTransformKind::Move => {
            let offset = selection_move_offset(origin, current, selection.bounds(), document)?;
            [1.0, 0.0, 0.0, 1.0, offset[0], offset[1]]
        }
        SelectionTransformKind::Scale => {
            let width = right - left;
            let height = bottom - top;
            let start = [width, height];
            let current = [current[0] - left, current[1] - top];
            let denominator = width.mul_add(width, height * height);
            if denominator <= f64::EPSILON {
                return None;
            }
            let scale = (current[0].mul_add(start[0], current[1] * start[1]) / denominator)
                .clamp(0.01, 16.0);
            let max_fit = ((f64::from(document[0]) - left) / width)
                .min((f64::from(document[1]) - top) / height);
            let scale = scale.min(max_fit);
            [
                scale,
                0.0,
                0.0,
                scale,
                left - scale * left,
                top - scale * top,
            ]
        }
        SelectionTransformKind::Rotate => {
            let center = [(left + right) / 2.0, (top + bottom) / 2.0];
            let start_angle = (origin[1] - center[1]).atan2(origin[0] - center[0]);
            let mut angle = (current[1] - center[1]).atan2(current[0] - center[0]) - start_angle;
            if snap_rotation {
                let step = std::f64::consts::PI / 12.0;
                angle = (angle / step).round() * step;
            }
            let (sin, cos) = angle.sin_cos();
            [
                cos,
                sin,
                -sin,
                cos,
                center[0] - cos * center[0] + sin * center[1],
                center[1] - sin * center[0] - cos * center[1],
            ]
        }
    };
    clamp_selection_transform(selection, transform, document)
}

fn selection_transform_handles(
    mapping: CanvasMapping,
    selection: &Selection,
    pixels_per_point: f32,
) -> Option<[[f64; 2]; 2]> {
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return None;
    }
    let [left, top, right, _bottom] = selection.bounds();
    let scale = mapping
        .document_to_client([right, selection.bounds()[3]])
        .ok()?;
    let rotation = mapping
        .document_to_client([(left + right) / 2.0, top])
        .ok()?;
    Some([
        scale,
        [
            rotation[0],
            rotation[1] - f64::from(pixels_per_point) * 24.0,
        ],
    ])
}

fn selection_transform_handle_at(
    mapping: CanvasMapping,
    selection: &Selection,
    client: [f64; 2],
    pixels_per_point: f32,
) -> Option<SelectionTransformKind> {
    if !client.iter().all(|value| value.is_finite()) || !pixels_per_point.is_finite() {
        return None;
    }
    let [[scale_x, scale_y], [rotate_x, rotate_y]] =
        selection_transform_handles(mapping, selection, pixels_per_point)?;
    let radius = f64::from(pixels_per_point) * 12.0;
    let near = |center: [f64; 2]| (client[0] - center[0]).hypot(client[1] - center[1]) <= radius;
    if near([scale_x, scale_y]) {
        Some(SelectionTransformKind::Scale)
    } else if near([rotate_x, rotate_y]) {
        Some(SelectionTransformKind::Rotate)
    } else {
        None
    }
}

struct BrushPreviewCache {
    brush: Brush,
    texture: egui::TextureHandle,
}

struct BrushPresetPreviewCache {
    kind: BrushKind,
    texture: egui::TextureHandle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct GradientPreviewKey {
    document: [u32; 2],
    kind: GradientKind,
    start: [u64; 2],
    end: [u64; 2],
    colors: [[u8; 3]; 2],
    opacity: u8,
    selection: u64,
}

fn gradient_preview_key(
    document: [u32; 2],
    kind: GradientKind,
    start: [f64; 2],
    end: [f64; 2],
    colors: [[u8; 3]; 2],
    opacity: u8,
    selection: Option<&Selection>,
) -> GradientPreviewKey {
    use std::hash::{Hash, Hasher};
    let selection = selection.map_or(0, |selection| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        selection.kind().hash(&mut hasher);
        for point in selection.points() {
            point[0].to_bits().hash(&mut hasher);
            point[1].to_bits().hash(&mut hasher);
        }
        hasher.finish()
    });
    GradientPreviewKey {
        document,
        kind,
        start: start.map(f64::to_bits),
        end: end.map(f64::to_bits),
        colors,
        opacity,
        selection,
    }
}

/// Generate a bounded, document-space color preview. It never allocates more
/// than 512×512 texels and uses scanline selection spans for lasso efficiency.
fn gradient_preview_image(
    document: [u32; 2],
    kind: GradientKind,
    start: [f64; 2],
    end: [f64; 2],
    colors: [[u8; 3]; 2],
    opacity: u8,
    selection: Option<&Selection>,
) -> egui::ColorImage {
    let longest = document[0].max(document[1]).max(1);
    let (width, height) = if longest <= 512 {
        (document[0], document[1])
    } else if document[0] >= document[1] {
        (
            512,
            ((u64::from(document[1]) * 512) / u64::from(document[0])).max(1) as u32,
        )
    } else {
        (
            ((u64::from(document[0]) * 512) / u64::from(document[1])).max(1) as u32,
            512,
        )
    };
    let ramp = GradientRamp::new(colors[0], colors[1]);
    let mut pixels = vec![egui::Color32::TRANSPARENT; (width * height) as usize];
    for y in 0..height {
        let doc_y = (f64::from(y) + 0.5) * f64::from(document[1]) / f64::from(height);
        let spans = selection_row_spans(selection, doc_y, document[0]);
        for x in 0..width {
            let doc_x = (f64::from(x) + 0.5) * f64::from(document[0]) / f64::from(width);
            let selected = spans
                .iter()
                .any(|(left, right)| doc_x >= f64::from(*left) && doc_x < f64::from(*right));
            if !selected {
                continue;
            }
            let color = ramp.sample(gradient_parameter(kind, start, end, [doc_x, doc_y]));
            pixels[(y * width + x) as usize] =
                egui::Color32::from_rgba_unmultiplied(color[0], color[1], color[2], opacity);
        }
    }
    egui::ColorImage::new([width as usize, height as usize], pixels)
}

type AppearanceKey = (
    crate::workspace::AppearanceMode,
    crate::workspace::AccentScheme,
    Option<[u8; 3]>,
    bool,
    bool,
    bool,
    u32,
);

fn compact_floating_panel_id(name: &str, compact: bool, layout_key: usize) -> egui::Id {
    if compact {
        egui::Id::new((name, "compact", layout_key))
    } else {
        egui::Id::new(name)
    }
}

fn reference_panel_id(path: &std::path::Path, compact: bool, layout_key: usize) -> egui::Id {
    if compact {
        egui::Id::new(("reference-board-compact", path.to_owned(), layout_key))
    } else {
        egui::Id::new(("reference-board", path.to_owned()))
    }
}

fn activate_brush_preset(brush: &mut Brush, kind: BrushKind) {
    let color = brush.color;
    *brush = Brush::preset(kind);
    brush.color = color;
}

fn client_point_to_egui(client_px: [f64; 2], pixels_per_point: f32) -> Option<egui::Pos2> {
    if !pixels_per_point.is_finite()
        || pixels_per_point <= 0.0
        || !client_px[0].is_finite()
        || !client_px[1].is_finite()
    {
        return None;
    }
    let point = egui::pos2(
        (client_px[0] / f64::from(pixels_per_point)) as f32,
        (client_px[1] / f64::from(pixels_per_point)) as f32,
    );
    (point.x.is_finite() && point.y.is_finite()).then_some(point)
}

fn recent_project_cards(
    recent: &paint_document::recent::Recent,
    context: &egui::Context,
    thumbnail_directory: Option<&std::path::Path>,
) -> Vec<RecentProjectCard> {
    recent
        .paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let metadata = std::fs::metadata(path)
                .ok()
                .filter(|metadata| metadata.is_file());
            RecentProjectCard {
                path: path.clone(),
                bytes: metadata.map(|metadata| metadata.len()),
                dimensions: storage::peek_dimensions(path),
                opened_unix_seconds: recent.opened_unix_seconds.get(index).copied().unwrap_or(0),
                thumbnail: thumbnail_directory
                    .and_then(|directory| crate::home_thumbnails::load(directory, path, context)),
            }
        })
        .collect()
}

fn recent_opened_label(timestamp: u64) -> String {
    if timestamp == 0 {
        return "Opened date unavailable".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = now.saturating_sub(timestamp) / 86_400;
    match days {
        0 => "Opened today".into(),
        1 => "Opened yesterday".into(),
        days => format!("Opened {days} days ago"),
    }
}

fn recent_project_matches(path: &std::path::Path, query: &str) -> bool {
    let query = query.trim();
    query.is_empty()
        || path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
            .contains(&query.to_lowercase())
}

fn brush_size_after_shortcut(current: f64, increase: bool, fine: bool) -> f64 {
    let current = if current.is_finite() {
        current.clamp(1.0, 256.0)
    } else {
        1.0
    };
    let factor = if fine { 1.01 } else { 1.1 };
    if increase {
        (current * factor).min(256.0)
    } else {
        (current / factor).max(1.0)
    }
}

fn recent_gallery_max_columns(available_width: f32) -> usize {
    match available_width {
        width if width >= 1500.0 => 4,
        width if width >= 1000.0 => 3,
        width if width >= 600.0 => 2,
        _ => 1,
    }
}

fn home_open_card_needed(project_count: usize, max_columns: usize, search_is_empty: bool) -> bool {
    search_is_empty && project_count > 0 && !project_count.is_multiple_of(max_columns.max(1))
}

fn recent_gallery_layout(available_width: f32, item_count: usize) -> (usize, f32) {
    let columns = recent_gallery_max_columns(available_width).min(item_count.max(1));
    let gaps = 14.0 * (columns - 1) as f32;
    // `card_width` is the content width. Leave space for the shared card's
    // 12-point inset on each side so the outer card stays inside the grid cell.
    // Without this allowance, four 500-point cards overflow a 1920-point Home
    // and the rightmost project is silently clipped from the screenshot/window.
    let card_width = (((available_width - gaps) / columns as f32) - 24.0).clamp(180.0, 476.0);
    (columns, card_width)
}

fn recent_artwork_preview_height(card_width: f32) -> f32 {
    (card_width * 0.48).clamp(128.0, 176.0)
}

fn document_format_grid(available_width: f32) -> (usize, f32) {
    let columns = match available_width {
        width if width >= 780.0 => 4,
        width if width >= 560.0 => 3,
        width if width >= 350.0 => 2,
        _ => 1,
    };
    let gaps = 12.0 * (columns - 1) as f32;
    let card_width = ((available_width - gaps) / columns as f32).clamp(108.0, 190.0);
    (columns, card_width)
}

fn document_format_card_height(viewport_height: f32) -> f32 {
    if viewport_height.is_finite() && viewport_height <= 560.0 {
        112.0
    } else {
        // Two rows of seven formats, the preview, and the primary action should
        // fit in a regular laptop dialog without forcing the artist to scroll.
        132.0
    }
}

pub(crate) fn quick_document_card_layout(available_width: f32) -> (usize, f32) {
    let columns = if available_width >= 1150.0 {
        5
    } else if available_width >= 760.0 {
        3
    } else if available_width >= 420.0 {
        2
    } else {
        1
    };
    let card_width =
        ((available_width - 12.0 * (columns - 1) as f32) / columns as f32).clamp(172.0, 410.0);
    (columns, card_width)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormatIllustration {
    Portrait,
    Landscape,
    Square,
    Print,
    Comic,
    Screen,
    Custom,
}

fn format_illustration(label: &str) -> FormatIllustration {
    match label {
        "Portrait" => FormatIllustration::Portrait,
        "Landscape" => FormatIllustration::Landscape,
        "Square" => FormatIllustration::Square,
        "A4 Print" => FormatIllustration::Print,
        "Comic Page" => FormatIllustration::Comic,
        "Full HD" => FormatIllustration::Screen,
        _ => FormatIllustration::Custom,
    }
}

fn mix_rgb(left: [u8; 3], right: [u8; 3], amount: f32) -> egui::Color32 {
    let amount = amount.clamp(0.0, 1.0);
    let channel =
        |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * amount).round() as u8;
    egui::Color32::from_rgb(
        channel(left[0], right[0]),
        channel(left[1], right[1]),
        channel(left[2], right[2]),
    )
}

fn format_point(paper: egui::Rect, x: f32, y: f32) -> egui::Pos2 {
    egui::pos2(
        paper.left() + paper.width() * x,
        paper.top() + paper.height() * y,
    )
}

fn fit_paper_to_box(bounds: egui::Vec2, width: f32, height: f32) -> egui::Vec2 {
    let aspect = if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
        (width / height).clamp(0.05, 20.0)
    } else {
        1.0
    };
    if aspect >= bounds.x / bounds.y.max(1.0) {
        egui::vec2(bounds.x, bounds.x / aspect)
    } else {
        egui::vec2(bounds.y * aspect, bounds.y)
    }
}

fn format_polygon(
    painter: &egui::Painter,
    paper: egui::Rect,
    points: &[(f32, f32)],
    color: egui::Color32,
) {
    painter.add(egui::Shape::convex_polygon(
        points
            .iter()
            .map(|(x, y)| format_point(paper, *x, *y))
            .collect(),
        color,
        egui::Stroke::NONE,
    ));
}

/// Render an original, lightweight format illustration inside the paper
/// silhouette. These are schematic format cues, not artwork or project
/// thumbnails. Each supported preset gets a distinct miniature composition.
fn paint_format_illustration(
    painter: &egui::Painter,
    paper: egui::Rect,
    visuals: &egui::Visuals,
    label: &str,
) {
    let kind = format_illustration(label);
    let paper_fill = if matches!(kind, FormatIllustration::Print | FormatIllustration::Comic) {
        egui::Color32::from_rgb(0xF9, 0xF5, 0xEF)
    } else {
        egui::Color32::from_rgb(0x20, 0x18, 0x31)
    };
    painter.rect_filled(paper, 3.0, paper_fill);
    let art = painter.with_clip_rect(paper.shrink(1.0));
    let (top, bottom) = match kind {
        FormatIllustration::Portrait => ([0x53, 0x2B, 0x72], [0xF0, 0x8E, 0xBC]),
        FormatIllustration::Landscape => ([0x39, 0x55, 0x9C], [0xF1, 0xA3, 0xC1]),
        FormatIllustration::Square => ([0x4C, 0x2B, 0x80], [0xDB, 0x74, 0xBC]),
        FormatIllustration::Screen => ([0x17, 0x1A, 0x43], [0x66, 0x42, 0xA4]),
        FormatIllustration::Print | FormatIllustration::Comic => {
            ([0xFF, 0xF9, 0xF0], [0xF2, 0xE8, 0xE1])
        }
        FormatIllustration::Custom => ([0x42, 0x2E, 0x76], [0x76, 0x56, 0xB0]),
    };
    // Six thin bands give the tiny preview a soft depth without allocating
    // textures or adding another renderer dependency.
    for band in 0..6 {
        let y0 = paper.top() + paper.height() * band as f32 / 6.0;
        let y1 = paper.top() + paper.height() * (band + 1) as f32 / 6.0;
        let amount = band as f32 / 5.0;
        art.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(paper.left(), y0),
                egui::pos2(paper.right(), y1 + 0.4),
            ),
            0.0,
            mix_rgb(top, bottom, amount),
        );
    }

    let scale = paper.width().min(paper.height()).max(1.0);
    let violet = if visuals.dark_mode {
        egui::Color32::from_rgb(0xCE, 0x82, 0xFF)
    } else {
        egui::Color32::from_rgb(0x82, 0x3D, 0xC8)
    };
    let pink = egui::Color32::from_rgb(0xF5, 0x78, 0xC4);
    let teal = egui::Color32::from_rgb(0x68, 0xDF, 0xD2);
    let ink = egui::Color32::from_rgb(0x31, 0x20, 0x43);

    match kind {
        FormatIllustration::Portrait => {
            format_polygon(
                &art,
                paper,
                &[
                    (0.12, 1.0),
                    (0.2, 0.75),
                    (0.39, 0.62),
                    (0.67, 0.63),
                    (0.89, 0.82),
                    (0.94, 1.0),
                ],
                violet,
            );
            art.circle_filled(format_point(paper, 0.54, 0.43), scale * 0.2, ink);
            art.circle_filled(format_point(paper, 0.55, 0.42), scale * 0.15, pink);
            art.circle_filled(format_point(paper, 0.76, 0.24), scale * 0.07, teal);
            art.line_segment(
                [
                    format_point(paper, 0.26, 0.52),
                    format_point(paper, 0.38, 0.38),
                ],
                egui::Stroke::new((scale * 0.045).max(1.0), teal),
            );
        }
        FormatIllustration::Landscape => {
            art.circle_filled(format_point(paper, 0.77, 0.28), scale * 0.13, pink);
            format_polygon(
                &art,
                paper,
                &[
                    (0.0, 0.75),
                    (0.24, 0.43),
                    (0.4, 0.62),
                    (0.64, 0.34),
                    (1.0, 0.71),
                    (1.0, 1.0),
                    (0.0, 1.0),
                ],
                violet,
            );
            format_polygon(
                &art,
                paper,
                &[
                    (0.0, 0.84),
                    (0.31, 0.65),
                    (0.55, 0.8),
                    (0.82, 0.57),
                    (1.0, 0.72),
                    (1.0, 1.0),
                    (0.0, 1.0),
                ],
                teal,
            );
        }
        FormatIllustration::Square => {
            art.circle_filled(format_point(paper, 0.51, 0.51), scale * 0.3, pink);
            art.circle_filled(format_point(paper, 0.51, 0.51), scale * 0.2, violet);
            art.circle_filled(format_point(paper, 0.51, 0.51), scale * 0.1, teal);
            art.rect_filled(
                egui::Rect::from_min_max(
                    format_point(paper, 0.12, 0.77),
                    format_point(paper, 0.88, 0.86),
                ),
                2.0,
                ink,
            );
        }
        FormatIllustration::Print => {
            let margin = paper.shrink2(egui::vec2(paper.width() * 0.16, paper.height() * 0.14));
            art.rect_stroke(
                margin,
                0.0,
                egui::Stroke::new(0.8, egui::Color32::from_rgb(0xB8, 0xA9, 0xB5)),
                egui::StrokeKind::Inside,
            );
            art.circle_filled(format_point(margin, 0.73, 0.27), scale * 0.09, pink);
            format_polygon(
                &art,
                margin,
                &[
                    (0.05, 0.7),
                    (0.32, 0.43),
                    (0.5, 0.62),
                    (0.74, 0.38),
                    (0.96, 0.7),
                    (0.96, 0.82),
                    (0.05, 0.82),
                ],
                violet,
            );
            for line in 0..3 {
                let y = 0.9 + line as f32 * 0.035;
                art.line_segment(
                    [format_point(margin, 0.1, y), format_point(margin, 0.88, y)],
                    egui::Stroke::new(0.6, egui::Color32::from_rgb(0x8E, 0x7E, 0x8A)),
                );
            }
        }
        FormatIllustration::Comic => {
            let panels = [
                (0.08, 0.08, 0.47, 0.43, violet),
                (0.54, 0.08, 0.92, 0.43, teal),
                (0.08, 0.48, 0.92, 0.92, pink),
            ];
            for (left, top, right, bottom, color) in panels {
                let panel = egui::Rect::from_min_max(
                    format_point(paper, left, top),
                    format_point(paper, right, bottom),
                );
                art.rect_filled(panel.shrink(1.0), 1.0, color);
                art.rect_stroke(
                    panel,
                    1.0,
                    egui::Stroke::new(1.0, ink),
                    egui::StrokeKind::Inside,
                );
            }
            art.circle_filled(
                format_point(paper, 0.34, 0.27),
                scale * 0.1,
                egui::Color32::WHITE,
            );
            art.circle_filled(
                format_point(paper, 0.75, 0.27),
                scale * 0.1,
                egui::Color32::WHITE,
            );
            art.line_segment(
                [
                    format_point(paper, 0.18, 0.73),
                    format_point(paper, 0.42, 0.58),
                ],
                egui::Stroke::new(1.8, ink),
            );
            art.line_segment(
                [
                    format_point(paper, 0.42, 0.58),
                    format_point(paper, 0.68, 0.75),
                ],
                egui::Stroke::new(1.8, ink),
            );
        }
        FormatIllustration::Screen => {
            format_polygon(
                &art,
                paper,
                &[
                    (0.0, 0.7),
                    (0.25, 0.4),
                    (0.52, 0.72),
                    (0.78, 0.31),
                    (1.0, 0.62),
                    (1.0, 1.0),
                    (0.0, 1.0),
                ],
                teal,
            );
            art.circle_filled(format_point(paper, 0.22, 0.28), scale * 0.08, pink);
            let center = format_point(paper, 0.51, 0.53);
            art.circle_filled(center, scale * 0.19, egui::Color32::from_black_alpha(150));
            art.add(egui::Shape::convex_polygon(
                vec![
                    center + egui::vec2(-scale * 0.05, -scale * 0.08),
                    center + egui::vec2(scale * 0.1, 0.0),
                    center + egui::vec2(-scale * 0.05, scale * 0.08),
                ],
                egui::Color32::WHITE,
                egui::Stroke::NONE,
            ));
        }
        FormatIllustration::Custom => {
            art.circle_filled(format_point(paper, 0.72, 0.28), scale * 0.12, pink);
            format_polygon(
                &art,
                paper,
                &[
                    (0.0, 0.78),
                    (0.28, 0.48),
                    (0.47, 0.64),
                    (0.71, 0.43),
                    (1.0, 0.71),
                    (1.0, 1.0),
                    (0.0, 1.0),
                ],
                teal,
            );
            art.line_segment(
                [
                    format_point(paper, 0.12, 0.2),
                    format_point(paper, 0.43, 0.2),
                ],
                egui::Stroke::new((scale * 0.04).max(1.0), violet),
            );
        }
    }

    painter.rect_stroke(
        paper,
        3.0,
        egui::Stroke::new(1.0, visuals.window_stroke.color),
        egui::StrokeKind::Inside,
    );
}

fn home_document_card_with_rect(
    ui: &mut egui::Ui,
    name: &str,
    dimensions: [u32; 2],
    card_width: f32,
) -> (bool, egui::Rect) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(card_width, 132.0), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            format!(
                "New {name} artwork, {} by {} pixels",
                dimensions[0], dimensions[1]
            ),
        )
    });
    let visuals = ui.visuals();
    let fill = if response.hovered() {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.faint_bg_color
    };
    ui.painter().rect_filled(rect, 12.0, fill);
    ui.painter().rect_stroke(
        rect,
        12.0,
        if response.has_focus() || response.hovered() {
            visuals.selection.stroke
        } else {
            visuals.window_stroke
        },
        egui::StrokeKind::Inside,
    );

    let max_paper = egui::vec2(
        (card_width * 0.22).clamp(54.0, 82.0),
        (card_width * 0.18).clamp(44.0, 66.0),
    );
    let paper_size = fit_paper_to_box(max_paper, dimensions[0] as f32, dimensions[1] as f32);
    let paper =
        egui::Rect::from_center_size(egui::pos2(rect.center().x, rect.top() + 39.0), paper_size);
    paint_format_illustration(ui.painter(), paper, visuals, name);
    let fg = crate::appearance::readable_text_color(visuals.text_color(), fill);
    ui.painter().text(
        egui::pos2(rect.center().x, rect.bottom() - 28.0),
        egui::Align2::CENTER_CENTER,
        name,
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Button),
        fg,
    );
    ui.painter().text(
        egui::pos2(rect.center().x, rect.bottom() - 11.0),
        egui::Align2::CENTER_CENTER,
        format!("{} × {} px", dimensions[0], dimensions[1]),
        crate::ui_tokens::font_id_at(crate::ui_tokens::TypeRole::Metadata, 11.5),
        crate::appearance::readable_text_color(visuals.weak_text_color(), fill),
    );
    (
        response.clicked()
            || (response.has_focus()
                && ui.input(|input| {
                    input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
                })),
        rect,
    )
}

#[cfg(test)]
pub(crate) fn home_document_card(
    ui: &mut egui::Ui,
    name: &str,
    dimensions: [u32; 2],
    card_width: f32,
) -> bool {
    home_document_card_with_rect(ui, name, dimensions, card_width).0
}

pub(crate) fn home_custom_document_card(ui: &mut egui::Ui, card_width: f32) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(card_width, 132.0), egui::Sense::click());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            "Create artwork with a custom canvas size",
        )
    });
    let visuals = ui.visuals();
    let fill = if response.hovered() {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.faint_bg_color
    };
    ui.painter().rect_filled(rect, 12.0, fill);
    ui.painter().rect_stroke(
        rect,
        12.0,
        if response.has_focus() || response.hovered() {
            visuals.selection.stroke
        } else {
            visuals.window_stroke
        },
        egui::StrokeKind::Inside,
    );
    let plus_center = egui::pos2(rect.center().x, rect.top() + 37.0);
    ui.painter().line_segment(
        [
            plus_center - egui::vec2(11.0, 0.0),
            plus_center + egui::vec2(11.0, 0.0),
        ],
        egui::Stroke::new(2.5, visuals.hyperlink_color),
    );
    ui.painter().line_segment(
        [
            plus_center - egui::vec2(0.0, 11.0),
            plus_center + egui::vec2(0.0, 11.0),
        ],
        egui::Stroke::new(2.5, visuals.hyperlink_color),
    );
    ui.painter().text(
        egui::pos2(rect.center().x, rect.bottom() - 23.0),
        egui::Align2::CENTER_CENTER,
        "Custom size",
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Button),
        visuals.text_color(),
    );
    ui.painter().text(
        egui::pos2(rect.center().x, rect.bottom() - 8.0),
        egui::Align2::CENTER_CENTER,
        "Set exact dimensions",
        crate::ui_tokens::font_id_at(crate::ui_tokens::TypeRole::Metadata, 11.5),
        crate::appearance::readable_text_color(visuals.weak_text_color(), fill),
    );
    response.clicked()
        || (response.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            }))
}

pub(crate) fn home_open_project_card(
    ui: &mut egui::Ui,
    content_width: f32,
    test_mode: bool,
) -> bool {
    let size = egui::vec2(content_width + 24.0, 314.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.visuals();
    let fill = if response.hovered() {
        visuals.selection.bg_fill.gamma_multiply(0.34)
    } else {
        visuals.faint_bg_color
    };
    let stroke = if response.hovered() || response.has_focus() {
        visuals.selection.stroke
    } else {
        visuals.window_stroke
    };
    ui.painter().rect_filled(rect, 12.0, fill);
    ui.painter()
        .rect_stroke(rect, 12.0, stroke, egui::StrokeKind::Inside);

    let center = egui::pos2(rect.center().x, rect.top() + 96.0);
    let accent = visuals.hyperlink_color;
    ui.painter()
        .circle_filled(center, 32.0, accent.gamma_multiply(0.18));
    ui.painter().line_segment(
        [
            center - egui::vec2(12.0, 0.0),
            center + egui::vec2(12.0, 0.0),
        ],
        egui::Stroke::new(3.0, accent),
    );
    ui.painter().line_segment(
        [
            center - egui::vec2(0.0, 12.0),
            center + egui::vec2(0.0, 12.0),
        ],
        egui::Stroke::new(3.0, accent),
    );
    let foreground = crate::appearance::readable_text_color(visuals.text_color(), fill);
    let muted = crate::appearance::readable_text_color(visuals.weak_text_color(), fill);
    ui.painter().text(
        egui::pos2(rect.center().x, rect.bottom() - 65.0),
        egui::Align2::CENTER_CENTER,
        "Open another project",
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::CardTitle),
        foreground,
    );
    ui.painter().text(
        egui::pos2(rect.center().x, rect.bottom() - 38.0),
        egui::Align2::CENTER_CENTER,
        "Browse saved artwork on this device",
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Metadata),
        muted,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            "Open another project from this device",
        )
    });
    if test_mode {
        crate::studio_log!(
            "UI_TEST_HOME_OPEN_CARD_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            rect.left(),
            rect.top(),
            rect.width(),
            rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    response.clicked()
        || (response.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            }))
}

fn home_featured_artwork(
    ui: &mut egui::Ui,
    featured: Option<&RecentProjectCard>,
    open_recent: &mut Option<PathBuf>,
    screen_height: f32,
) -> bool {
    let Some(card) = featured.filter(|card| card.thumbnail.is_some()) else {
        return false;
    };
    let Some(texture) = card.thumbnail.as_ref() else {
        return false;
    };
    let width = ui.available_width().clamp(240.0, 640.0);
    let height = (width * 0.46)
        .clamp(150.0, 260.0)
        .min((screen_height * 0.36).clamp(120.0, 240.0));
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let visuals = ui.visuals();
    let size = texture.size_vec2();
    let available = rect.shrink(8.0);
    let scale = (available.width() / size.x).min(available.height() / size.y);
    let image_size = size * scale;
    let image = egui::Rect::from_center_size(rect.center(), image_size);
    ui.painter()
        .rect_filled(rect, 16.0, visuals.extreme_bg_color);
    ui.painter().image(
        texture.id(),
        image,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
    let caption = egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 58.0), rect.max);
    ui.painter()
        .rect_filled(caption, 0.0, egui::Color32::from_black_alpha(210));
    let title = card.path.file_stem().unwrap_or_default().to_string_lossy();
    ui.painter().text(
        egui::pos2(caption.left() + 16.0, caption.top() + 18.0),
        egui::Align2::LEFT_CENTER,
        title.as_ref(),
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::CardTitle),
        egui::Color32::WHITE,
    );
    ui.painter().text(
        egui::pos2(caption.left() + 16.0, caption.top() + 40.0),
        egui::Align2::LEFT_CENTER,
        "Continue creating",
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Metadata),
        egui::Color32::from_rgb(230, 218, 240),
    );
    if response.clicked() {
        *open_recent = Some(card.path.clone());
    }
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            format!("Continue artwork {}", card.path.display()),
        )
    });
    let border = if response.hovered() || response.has_focus() {
        visuals.selection.stroke
    } else {
        visuals.window_stroke
    };
    ui.painter()
        .rect_stroke(rect, 16.0, border, egui::StrokeKind::Inside);
    true
}

fn home_sections_stacked(screen_width: f32) -> bool {
    !(1050.0..1700.0).contains(&screen_width)
}

fn home_horizontal_section_widths(available_width: f32) -> (f32, f32) {
    const GAP: f32 = 24.0;
    const RIGHT_SAFE_GUTTER: f32 = 32.0;
    let available = (available_width - RIGHT_SAFE_GUTTER).max(1.0);
    let support = (available * 0.29).clamp(320.0, 420.0).min(available * 0.48);
    ((available - GAP - support).max(1.0), support)
}

fn home_hero_height(screen_width: f32) -> f32 {
    if screen_width < 760.0 { 280.0 } else { 340.0 }
}

pub(crate) fn recent_search_field(ui: &mut egui::Ui, query: &mut String) {
    let response = ui.add(
        egui::TextEdit::singleline(query)
            .desired_width(ui.available_width().min(420.0))
            .hint_text("Find recent artwork by filename…")
            .interactive(true),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::TextEdit,
            true,
            "Find recent artwork by filename",
        )
    });
    response.on_hover_text("Searches projects in this device's recent-artwork list.");
}

fn recovery_updated_label(timestamp: u64) -> String {
    if timestamp == 0 {
        return "Checkpoint time unavailable".into();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    match now.saturating_sub(timestamp) / 86_400 {
        0 => "Updated today".into(),
        1 => "Updated yesterday".into(),
        days => format!("Updated {days} days ago"),
    }
}

fn recovery_checkpoint_label(path: &std::path::Path, index: usize) -> String {
    let stem = path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let suffix = stem
        .strip_prefix("recovery-")
        .unwrap_or(stem)
        .trim_matches(['-', '_', ' ']);
    let readable: String = suffix
        .chars()
        .filter(|character| {
            character.is_ascii_alphabetic() || matches!(*character, ' ' | '-' | '_')
        })
        .take(48)
        .collect();
    if readable
        .chars()
        .any(|character| character.is_ascii_alphabetic())
    {
        let readable = readable.replace(['_', '-'], " ");
        let mut characters = readable.chars();
        return characters
            .next()
            .map(|first| first.to_uppercase().collect::<String>() + characters.as_str())
            .unwrap_or_else(|| "Artwork checkpoint".into());
    }
    if index == 0 {
        "Artwork checkpoint · Most recent".into()
    } else {
        format!("Artwork checkpoint · {}", index + 1)
    }
}

fn recovery_source_label(has_snapshot: bool, has_journal: bool, has_backup: bool) -> &'static str {
    if has_snapshot {
        "Snapshot available"
    } else if has_journal {
        "Journal checkpoint · validated on recovery"
    } else if has_backup {
        "Backup checkpoint · validated on recovery"
    } else {
        "Recovery data unavailable"
    }
}

pub(crate) fn activate_focusable_card(ui: &egui::Ui, response: &egui::Response) -> bool {
    response.clicked()
        || (response.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            }))
}

#[cfg(test)]
pub(crate) fn document_format_card(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    height: f32,
    dpi: u32,
    selected: bool,
    card_width: f32,
) -> bool {
    document_format_card_with_preview(ui, label, width, height, dpi, selected, card_width).0
}

fn document_format_card_with_preview(
    ui: &mut egui::Ui,
    label: &str,
    width: f32,
    height: f32,
    dpi: u32,
    selected: bool,
    card_width: f32,
) -> (bool, egui::Rect, egui::Rect) {
    let card_height = document_format_card_height(ui.ctx().content_rect().height());
    let size = egui::vec2(card_width, card_height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let accessible_name = format!("{label}, {width:.0} by {height:.0} pixels at {dpi} DPI");
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            selected,
            accessible_name.clone(),
        )
    });
    let visuals = ui.visuals();
    let fill = if selected {
        visuals.selection.bg_fill
    } else if response.hovered() {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.widgets.inactive.bg_fill
    };
    let outline = if selected || response.has_focus() {
        visuals.selection.stroke
    } else {
        visuals.widgets.inactive.bg_stroke
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 10.0, fill);
    painter.rect_stroke(rect, 10.0, outline, egui::StrokeKind::Inside);
    if selected {
        let center = egui::pos2(rect.right() - 15.0, rect.top() + 15.0);
        let badge = visuals.selection.stroke.color;
        let check = crate::appearance::readable_text_color(egui::Color32::WHITE, badge);
        painter.circle_filled(center, 9.0, badge);
        painter.line_segment(
            [
                center + egui::vec2(-4.0, 0.0),
                center + egui::vec2(-1.0, 3.0),
            ],
            egui::Stroke::new(2.0, check),
        );
        painter.line_segment(
            [
                center + egui::vec2(-1.0, 3.0),
                center + egui::vec2(4.0, -4.0),
            ],
            egui::Stroke::new(2.0, check),
        );
    }

    // A paper silhouette makes format choice legible at a glance even when
    // the label is translated or the dialog is narrow.
    let paper_max = egui::vec2(
        (card_width - 24.0).min(104.0),
        (card_height * 0.52).min(82.0),
    );
    let paper_size = fit_paper_to_box(paper_max, width, height);
    let paper = egui::Rect::from_center_size(
        egui::pos2(rect.center().x, rect.top() + card_height * 0.30),
        paper_size,
    );
    paint_format_illustration(painter, paper, visuals, label);
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 35.0),
        egui::Align2::CENTER_CENTER,
        label,
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Button),
        crate::appearance::readable_text_color(visuals.text_color(), fill),
    );
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 20.0),
        egui::Align2::CENTER_CENTER,
        format!("{}×{} px", width as u32, height as u32),
        crate::ui_tokens::font_id_at(crate::ui_tokens::TypeRole::Metadata, 11.5),
        crate::appearance::readable_text_color(visuals.weak_text_color(), fill),
    );
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 6.0),
        egui::Align2::CENTER_CENTER,
        format!("{dpi} DPI"),
        crate::ui_tokens::font_id_at(crate::ui_tokens::TypeRole::Metadata, 11.5),
        crate::appearance::readable_text_color(visuals.weak_text_color(), fill),
    );
    (
        activate_focusable_card(ui, &response),
        paper.intersect(rect),
        rect,
    )
}

fn log_format_preview_rect(ui: &egui::Ui, label: &str, paper: egui::Rect) {
    crate::studio_log!(
        "UI_TEST_FORMAT_PREVIEW_RECT|{label}|{:.1} {:.1} {:.1} {:.1} {:.2}",
        paper.left(),
        paper.top(),
        paper.width(),
        paper.height(),
        ui.ctx().pixels_per_point(),
    );
}

fn log_format_card_rect(ui: &egui::Ui, label: &str, rect: egui::Rect) {
    crate::studio_log!(
        "UI_TEST_FORMAT_CARD_RECT|{label}|{:.1} {:.1} {:.1} {:.1} {:.2}",
        rect.left(),
        rect.top(),
        rect.width(),
        rect.height(),
        ui.ctx().pixels_per_point(),
    );
}

pub(crate) fn brush_preset_card_with_preview(
    ui: &mut egui::Ui,
    kind: BrushKind,
    selected: bool,
    color: [u8; 3],
    card_width: f32,
    card_height: f32,
    preview: Option<egui::TextureId>,
) -> (bool, egui::Rect) {
    let name = brush_display_name(kind);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(card_width.max(120.0), card_height.clamp(60.0, 82.0)),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            selected,
            name,
        )
    });
    let visuals = ui.visuals();
    let fill = if selected {
        visuals.selection.bg_fill
    } else if response.hovered() {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.widgets.inactive.bg_fill
    };
    let stroke = if selected || response.has_focus() {
        visuals.selection.stroke
    } else {
        visuals.widgets.inactive.bg_stroke
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 8.0, fill);
    painter.rect_stroke(rect, 8.0, stroke, egui::StrokeKind::Inside);
    let line_color = if kind == BrushKind::Eraser {
        egui::Color32::from_rgb(239, 91, 124)
    } else {
        egui::Color32::from_rgb(color[0], color[1], color[2])
    };
    let y = rect.top() + 31.0;
    let left = rect.left() + 18.0;
    let right = rect.right() - 18.0;
    if let Some(texture) = preview {
        let sample_rect = egui::Rect::from_min_max(
            egui::pos2(left, rect.top() + 8.0),
            egui::pos2(right, rect.top() + 51.0),
        );
        painter.image(
            texture,
            sample_rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    } else {
        match kind {
            BrushKind::Soft | BrushKind::Airbrush => {
                for index in 0..5 {
                    let x = left + (right - left) * index as f32 / 4.0;
                    let radius = if kind == BrushKind::Soft { 5.5 } else { 4.0 };
                    let alpha = if kind == BrushKind::Soft { 95 } else { 52 };
                    painter.circle_filled(
                        egui::pos2(x, y),
                        radius,
                        egui::Color32::from_rgba_unmultiplied(
                            line_color.r(),
                            line_color.g(),
                            line_color.b(),
                            alpha,
                        ),
                    );
                }
            }
            BrushKind::Textured => {
                for index in 0..11 {
                    let x = left + (right - left) * index as f32 / 10.0;
                    if index % 2 == 0 {
                        painter.circle_filled(egui::pos2(x, y), 2.6, line_color);
                    }
                }
            }
            BrushKind::Wash | BrushKind::Marker => {
                painter.line_segment(
                    [egui::pos2(left, y), egui::pos2(right, y)],
                    egui::Stroke::new(
                        if kind == BrushKind::Wash { 5.0 } else { 7.0 },
                        egui::Color32::from_rgba_unmultiplied(
                            line_color.r(),
                            line_color.g(),
                            line_color.b(),
                            150,
                        ),
                    ),
                );
            }
            _ => {
                let steps = 8;
                let points: Vec<_> = (0..=steps)
                    .map(|index| {
                        let t = index as f32 / steps as f32;
                        egui::pos2(left + (right - left) * t, y + (t - 0.5).powi(2) * 8.0 - 2.0)
                    })
                    .collect();
                for (index, segment) in points.windows(2).enumerate() {
                    let weight = index.min(steps - 1 - index) as f32 / (steps as f32 * 0.5);
                    let width = match kind {
                        BrushKind::Calligraphy => 1.2 + weight * 6.0,
                        BrushKind::Pencil => 0.8 + weight * 1.0,
                        BrushKind::Ink => 1.2 + weight * 3.5,
                        _ => 1.8 + weight * 2.5,
                    };
                    painter.line_segment(
                        [segment[0], segment[1]],
                        egui::Stroke::new(width, line_color),
                    );
                }
                if kind == BrushKind::Eraser {
                    painter.circle_stroke(
                        egui::pos2((left + right) * 0.5, y),
                        6.0,
                        egui::Stroke::new(1.5, visuals.text_color()),
                    );
                }
            }
        }
    }
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 13.0),
        egui::Align2::CENTER_CENTER,
        name,
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::ToolName),
        visuals.text_color(),
    );
    if selected {
        let center = egui::pos2(rect.right() - 11.0, rect.top() + 11.0);
        painter.circle_filled(
            center,
            5.0,
            if visuals.override_text_color.is_some() {
                visuals.selection.stroke.color
            } else {
                visuals.hyperlink_color
            },
        );
        painter.circle_stroke(center, 7.0, egui::Stroke::new(1.0, visuals.window_fill));
    }
    (activate_focusable_card(ui, &response), rect)
}

fn active_brush_preview(
    ui: &mut egui::Ui,
    brush: &Brush,
    texture: &egui::TextureHandle,
    compact: bool,
) -> egui::Response {
    ui.horizontal(|ui| {
        let foreground = crate::appearance::readable_text_color(
            ui.visuals().text_color(),
            ui.visuals().window_fill,
        );
        ui.label(crate::ui_tokens::type_text(
            "Current brush",
            crate::ui_tokens::TypeRole::ToolName,
            foreground,
        ));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let metadata = crate::appearance::readable_text_color(
                ui.visuals().weak_text_color(),
                ui.visuals().window_fill,
            );
            ui.add_sized(
                egui::vec2(
                    ui.available_width(),
                    crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Metadata).size * 1.6,
                ),
                egui::Label::new(crate::ui_tokens::type_text(
                    format!(
                        "{:.0} px · {:.0}% opacity",
                        brush.size,
                        brush.opacity * 100.0
                    ),
                    crate::ui_tokens::TypeRole::Metadata,
                    metadata,
                ))
                .truncate(),
            );
        });
    });
    let response = if compact {
        crate::brush_preview::show_compact(ui, texture, brush)
    } else {
        crate::brush_preview::show(ui, texture, brush)
    };
    ui.add_space(6.0);
    response
}

fn show_active_brush_preview(
    ui: &mut egui::Ui,
    brush: &Brush,
    cache: &mut Option<BrushPreviewCache>,
    test_path_dialog: bool,
    preview_logged: &mut bool,
    status: &mut String,
) {
    if cache.as_ref().is_none_or(|preview| preview.brush != *brush) {
        match crate::brush_preview::render_rgba(brush) {
            Ok(pixels) => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [
                        crate::brush_preview::WIDTH as usize,
                        crate::brush_preview::HEIGHT as usize,
                    ],
                    &pixels,
                );
                if let Some(preview) = cache.as_mut() {
                    preview.brush = brush.clone();
                    preview.texture.set(image, egui::TextureOptions::LINEAR);
                } else {
                    *cache = Some(BrushPreviewCache {
                        brush: brush.clone(),
                        texture: ui.ctx().load_texture(
                            "active raster brush preview",
                            image,
                            egui::TextureOptions::LINEAR,
                        ),
                    });
                }
            }
            Err(error) => *status = format!("Brush preview unavailable: {error}"),
        }
    }
    if let Some(preview) = cache.as_ref() {
        let response = active_brush_preview(ui, brush, &preview.texture, true);
        if test_path_dialog {
            crate::studio_log!(
                "UI_TEST_ACTIVE_BRUSH_PREVIEW_BOUNDS: {:.1} {:.1} {:.1} {:.1} {:.2}",
                response.rect.left(),
                response.rect.top(),
                response.rect.width(),
                response.rect.height(),
                ui.ctx().pixels_per_point(),
            );
        }
        if test_path_dialog && !*preview_logged {
            *preview_logged = true;
            crate::studio_log!(
                "UI_TEST_BRUSH_PREVIEW_BOUNDS: {:.1} {:.1} {:.1} {:.1} {:.2}",
                response.rect.left(),
                response.rect.top(),
                response.rect.width(),
                response.rect.height(),
                ui.ctx().pixels_per_point(),
            );
        }
    }
}

fn color_swatch(ui: &mut egui::Ui, color: [u8; 3], label: &str, selected: bool, size: f32) -> bool {
    color_swatch_response(ui, color, label, selected, size).clicked()
}

pub(crate) fn color_swatch_response(
    ui: &mut egui::Ui,
    color: [u8; 3],
    label: &str,
    selected: bool,
    size: f32,
) -> egui::Response {
    let color32 = egui::Color32::from_rgb(color[0], color[1], color[2]);
    let response = ui.add_sized(
        [size, size],
        egui::Button::new(
            egui::RichText::new(" ")
                .size(1.0)
                .color(egui::Color32::TRANSPARENT),
        )
        .fill(color32),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let outline = if selected || response.has_focus() {
        ui.visuals().selection.stroke
    } else {
        ui.visuals().widgets.inactive.bg_stroke
    };
    ui.painter().rect_stroke(
        response.rect.shrink(1.0),
        6.0,
        outline,
        egui::StrokeKind::Inside,
    );
    response.on_hover_text(label)
}

fn saved_color_palette_contents(
    ui: &mut egui::Ui,
    current_color: &mut [u8; 3],
    swatches: &mut Vec<[u8; 3]>,
    test_mode: bool,
    ready_logged: &mut bool,
    workspace_changed: &mut bool,
    status: &mut String,
) {
    ui.separator();
    ui.horizontal(|ui| {
        ui.strong("Saved palette");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let add = ui.button("+ Save current");
            add.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    ui.is_enabled(),
                    "Save current brush color to the workspace palette",
                )
            });
            if test_mode {
                crate::studio_log!(
                    "UI_TEST_COLOR_PALETTE_ADD_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                    add.rect.left(),
                    add.rect.top(),
                    add.rect.width(),
                    add.rect.height(),
                    ui.ctx().pixels_per_point(),
                );
            }
            if add.clicked() {
                if test_mode {
                    crate::studio_log!("UI_TEST_COLOR_PALETTE_ADD_CLICKED");
                }
                if swatches.contains(current_color) {
                    *status = "That color is already in the saved palette".into();
                } else if crate::workspace::add_saved_color_swatch(swatches, *current_color) {
                    *status = "Color saved to workspace palette".into();
                    *workspace_changed = true;
                } else {
                    *status = format!(
                        "Saved palette is limited to {} colors",
                        crate::workspace::MAX_SAVED_COLOR_SWATCHES,
                    );
                }
            }
        });
    });
    if test_mode && !*ready_logged {
        *ready_logged = true;
        crate::studio_log!("UI_TEST_COLOR_PALETTE_READY: {}", swatches.len());
    }
    if swatches.is_empty() {
        ui.weak("Save colors here for reuse across projects.");
        return;
    }

    let mut remove_swatch = None;
    ui.horizontal_wrapped(|ui| {
        for (index, color) in swatches.iter().copied().enumerate() {
            ui.horizontal(|ui| {
                let hex = crate::color_controls::format_hex_rgb(color);
                let swatch = color_swatch_response(
                    ui,
                    color,
                    &format!("Use saved color {hex}"),
                    *current_color == color,
                    38.0,
                );
                if index == 0 && test_mode {
                    crate::studio_log!(
                        "UI_TEST_COLOR_SWATCH_RECT: {:.1} {:.1} {:.1} {:.1} {:.2} {} {} {}",
                        swatch.rect.left(),
                        swatch.rect.top(),
                        swatch.rect.width(),
                        swatch.rect.height(),
                        ui.ctx().pixels_per_point(),
                        color[0],
                        color[1],
                        color[2],
                    );
                }
                if test_mode && color == [35, 65, 180] {
                    crate::studio_log!(
                        "UI_TEST_COLOR_ORIGINAL_SWATCH_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        swatch.rect.left(),
                        swatch.rect.top(),
                        swatch.rect.width(),
                        swatch.rect.height(),
                        ui.ctx().pixels_per_point(),
                    );
                }
                if swatch.clicked() {
                    *current_color = color;
                    if test_mode {
                        crate::studio_log!("UI_TEST_COLOR_SWATCH_APPLIED: {}", hex);
                    }
                }
                let remove = ui.add_sized([32.0, 38.0], egui::Button::new("×"));
                let remove_label = format!("Remove saved color {hex}");
                remove.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        &remove_label,
                    )
                });
                let remove = remove.on_hover_text(&remove_label);
                if index == 0 && test_mode {
                    crate::studio_log!(
                        "UI_TEST_COLOR_PALETTE_REMOVE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        remove.rect.left(),
                        remove.rect.top(),
                        remove.rect.width(),
                        remove.rect.height(),
                        ui.ctx().pixels_per_point(),
                    );
                }
                if remove.clicked() {
                    remove_swatch = Some(index);
                    if test_mode {
                        crate::studio_log!("UI_TEST_COLOR_SWATCH_REMOVAL_REQUESTED: {hex}");
                    }
                }
            });
        }
    });
    if let Some(index) = remove_swatch
        && let Some(removed) = crate::workspace::remove_saved_color_swatch(swatches, index)
    {
        *status = format!(
            "Removed {} from saved palette",
            crate::color_controls::format_hex_rgb(removed),
        );
        *workspace_changed = true;
    }
}

pub(crate) fn saturation_value_field(
    ui: &mut egui::Ui,
    hue: f32,
    saturation: f32,
    value: f32,
) -> Option<[f32; 2]> {
    const COLUMNS: usize = 24;
    const ROWS: usize = 14;
    let width = ui.available_width().clamp(1.0, 224.0);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, 132.0), egui::Sense::click_and_drag());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            "Saturation and brightness color field",
        )
    });
    let painter = ui.painter_at(rect);
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let left = rect.left() + rect.width() * column as f32 / COLUMNS as f32;
            let right = rect.left() + rect.width() * (column + 1) as f32 / COLUMNS as f32;
            let top = rect.top() + rect.height() * row as f32 / ROWS as f32;
            let bottom = rect.top() + rect.height() * (row + 1) as f32 / ROWS as f32;
            let s = (column as f32 + 0.5) / COLUMNS as f32;
            let v = 1.0 - (row as f32 + 0.5) / ROWS as f32;
            let color = crate::color_controls::hsv_to_rgb([hue, s, v]);
            painter.rect_filled(
                egui::Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom)),
                0.0,
                egui::Color32::from_rgb(color[0], color[1], color[2]),
            );
        }
    }
    painter.rect_stroke(
        rect,
        6.0,
        ui.visuals().window_stroke,
        egui::StrokeKind::Inside,
    );
    let marker = egui::pos2(
        rect.left() + rect.width() * saturation.clamp(0.0, 1.0),
        rect.bottom() - rect.height() * value.clamp(0.0, 1.0),
    );
    painter.circle_stroke(marker, 5.0, egui::Stroke::new(2.5, egui::Color32::BLACK));
    painter.circle_stroke(marker, 3.5, egui::Stroke::new(1.5, egui::Color32::WHITE));
    if (response.clicked() || response.dragged())
        && let Some(position) = response.interact_pointer_pos()
    {
        return crate::color_controls::saturation_value_at(rect, position);
    }
    None
}

pub(crate) fn hue_selection_wheel(
    ui: &mut egui::Ui,
    hue: f32,
    saturation: f32,
    value: f32,
) -> (Option<f32>, egui::Response) {
    const SEGMENTS: usize = 96;
    let diameter = ui.available_width().clamp(120.0, 152.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(diameter, diameter),
        egui::Sense::click_and_drag(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Slider,
            ui.is_enabled(),
            format!(
                "Hue selection wheel, {:.0} degrees",
                hue.rem_euclid(1.0) * 360.0
            ),
        )
    });

    let center = rect.center();
    let radius = rect.width().min(rect.height()) * 0.5 - 5.0;
    let inner_radius = radius * 0.72;
    let painter = ui.painter_at(rect);
    for index in 0..SEGMENTS {
        let start =
            index as f32 / SEGMENTS as f32 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let end = (index + 1) as f32 / SEGMENTS as f32 * std::f32::consts::TAU
            - std::f32::consts::FRAC_PI_2;
        let point = |distance: f32, angle: f32| {
            center + egui::vec2(angle.cos() * distance, angle.sin() * distance)
        };
        let rgb =
            crate::color_controls::hsv_to_rgb([(index as f32 + 0.5) / SEGMENTS as f32, 1.0, 1.0]);
        painter.add(egui::Shape::convex_polygon(
            vec![
                point(inner_radius, start),
                point(radius, start),
                point(radius, end),
                point(inner_radius, end),
            ],
            egui::Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
            egui::Stroke::NONE,
        ));
    }

    let clean_hue = if hue.is_finite() {
        hue.rem_euclid(1.0)
    } else {
        0.0
    };
    let selected_color = crate::color_controls::hsv_to_rgb([
        clean_hue,
        saturation.clamp(0.0, 1.0),
        value.clamp(0.0, 1.0),
    ]);
    let sample_fill =
        egui::Color32::from_rgb(selected_color[0], selected_color[1], selected_color[2]);
    painter.circle_filled(center, inner_radius - 2.0, sample_fill);
    painter.circle_stroke(center, inner_radius - 2.0, ui.visuals().window_stroke);
    let sample_text =
        crate::appearance::readable_text_color(ui.visuals().text_color(), sample_fill);
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        format!("{:.0}°", clean_hue * 360.0),
        crate::ui_tokens::font_id(crate::ui_tokens::TypeRole::Numeric),
        sample_text,
    );

    let marker_angle = clean_hue * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
    let marker = center
        + egui::vec2(
            marker_angle.cos() * (radius + inner_radius) * 0.5,
            marker_angle.sin() * (radius + inner_radius) * 0.5,
        );
    painter.circle_filled(marker, 6.5, egui::Color32::WHITE);
    painter.circle_stroke(marker, 6.5, egui::Stroke::new(1.5, egui::Color32::BLACK));
    let response = response.on_hover_text(
        "Choose a hue by clicking or dragging around the ring; use the Hue slider for precise keyboard adjustment.",
    );

    let selected = if response.clicked() || response.dragged() {
        response
            .interact_pointer_pos()
            .and_then(|position| crate::color_controls::hue_wheel_value_at(rect, position))
    } else {
        None
    };
    (selected, response)
}

const MAX_REFERENCE_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_REFERENCE_SOURCE_EDGE: u32 = 16_384;
const MAX_REFERENCE_DECODE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_REFERENCE_PREVIEW_EDGE: u32 = 1_448;
const MAX_REFERENCE_TEXTURE_BYTES: usize = 8 * 1024 * 1024;

fn load_reference_texture(
    context: &egui::Context,
    layout: crate::workspace::ReferenceLayout,
) -> Result<ReferenceImage, String> {
    let metadata = std::fs::metadata(&layout.path).map_err(|e| e.to_string())?;
    if metadata.len() > MAX_REFERENCE_FILE_BYTES {
        return Err(
            "reference file exceeds 32 MiB; resize or export a smaller JPEG/PNG and try again"
                .into(),
        );
    }
    let mut reader = image::ImageReader::open(&layout.path)
        .and_then(|reader| reader.with_guessed_format())
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_REFERENCE_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_REFERENCE_SOURCE_EDGE);
    limits.max_alloc = Some(MAX_REFERENCE_DECODE_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|error| match error {
        image::ImageError::Limits(_) => format!(
            "Reference exceeds safe decode limits ({} px per edge / {} MiB source memory); resize it or export a smaller JPEG/PNG",
            MAX_REFERENCE_SOURCE_EDGE,
            MAX_REFERENCE_DECODE_BYTES / (1024 * 1024)
        ),
        error => error.to_string(),
    })?;
    let source_size = [decoded.width(), decoded.height()];
    if source_size.contains(&0) {
        return Err("Reference image has an empty dimension".into());
    }
    let preview = if source_size[0] > MAX_REFERENCE_PREVIEW_EDGE
        || source_size[1] > MAX_REFERENCE_PREVIEW_EDGE
    {
        decoded.thumbnail(MAX_REFERENCE_PREVIEW_EDGE, MAX_REFERENCE_PREVIEW_EDGE)
    } else {
        decoded
    };
    let rgba = preview.into_rgba8();
    let (width, height) = (rgba.width() as usize, rgba.height() as usize);
    let decoded_bytes = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "Reference preview dimensions overflow the safe limit".to_string())?;
    if decoded_bytes > MAX_REFERENCE_TEXTURE_BYTES {
        return Err("Reference preview exceeds the 8 MiB GPU texture budget".into());
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], rgba.as_raw());
    let name = layout
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("reference image");
    let texture = context.load_texture(name, image, egui::TextureOptions::LINEAR);
    Ok(ReferenceImage {
        layout,
        texture,
        source_size,
        viewport: None,
        touches: Default::default(),
        initial_layout_pending: false,
    })
}

fn add_reference_path(
    context: &egui::Context,
    references: &mut Vec<ReferenceImage>,
    path: PathBuf,
) -> Result<(), String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "reference image".into());
    if references.len() >= crate::workspace::MAX_REFERENCES {
        return Err(format!(
            "{name}: the reference board is full ({} images maximum)",
            crate::workspace::MAX_REFERENCES
        ));
    }
    if references
        .iter()
        .any(|reference| reference.layout.path == path)
    {
        return Err(format!(
            "{name}: this image is already on the reference board"
        ));
    }
    let index = references.len();
    let layout = crate::workspace::ReferenceLayout {
        path,
        position: [40.0 + index as f32 * 28.0, 80.0 + index as f32 * 24.0],
        size: [360.0, 300.0],
        opacity: 0.72,
        view_zoom: 1.0,
        view_pan: [0.0, 0.0],
        position_locked: false,
    };
    load_reference_texture(context, layout)
        .map(|mut reference| {
            reference.initial_layout_pending = true;
            references.push(reference);
        })
        .map_err(|error| format!("{name}: {error}"))
}

#[cfg(test)]
fn reference_contains_client(
    layout: &crate::workspace::ReferenceLayout,
    client_px: [f64; 2],
    pixels_per_point: f32,
) -> bool {
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return false;
    }
    let point = [
        client_px[0] / f64::from(pixels_per_point),
        client_px[1] / f64::from(pixels_per_point),
    ];
    point.iter().all(|value| value.is_finite())
        && layout.position.iter().all(|value| value.is_finite())
        && layout
            .size
            .iter()
            .all(|value| value.is_finite() && *value > 0.0)
        && point[0] >= f64::from(layout.position[0])
        && point[1] >= f64::from(layout.position[1])
        && point[0] <= f64::from(layout.position[0] + layout.size[0])
        && point[1] <= f64::from(layout.position[1] + layout.size[1])
}

fn reference_image_rect(
    viewport: egui::Rect,
    source_size: egui::Vec2,
    zoom: f32,
    pan: [f32; 2],
) -> Option<egui::Rect> {
    if !viewport.is_finite()
        || viewport.width() <= 0.0
        || viewport.height() <= 0.0
        || !source_size.is_finite()
        || source_size.x <= 0.0
        || source_size.y <= 0.0
        || !zoom.is_finite()
        || !pan.iter().all(|value| value.is_finite())
    {
        return None;
    }
    let fit = (viewport.width() / source_size.x).min(viewport.height() / source_size.y);
    let size = source_size
        * fit
        * zoom.clamp(
            crate::workspace::MIN_REFERENCE_ZOOM,
            crate::workspace::MAX_REFERENCE_ZOOM,
        );
    let center = viewport.center()
        + egui::vec2(
            pan[0].clamp(-10000.0, 10000.0),
            pan[1].clamp(-10000.0, 10000.0),
        );
    Some(egui::Rect::from_center_size(center, size))
}

fn clamp_reference_position(
    position: [f32; 2],
    size: [f32; 2],
    viewport: egui::Rect,
) -> egui::Pos2 {
    let max_x = (viewport.max.x - size[0].min(viewport.width())).max(viewport.min.x);
    let max_y = (viewport.max.y - size[1].min(viewport.height())).max(viewport.min.y);
    egui::pos2(
        position[0].clamp(viewport.min.x, max_x),
        position[1].clamp(viewport.min.y, max_y),
    )
}

fn centered_reference_position(size: [f32; 2], viewport: egui::Rect) -> egui::Pos2 {
    clamp_reference_position(
        [
            viewport.center().x - size[0] * 0.5,
            viewport.center().y - size[1] * 0.5,
        ],
        size,
        viewport,
    )
}

fn default_reference_size(viewport: egui::Rect) -> [f32; 2] {
    [
        (viewport.width() - 32.0).clamp(1.0, 360.0),
        (viewport.height() - 96.0).clamp(1.0, 300.0),
    ]
}

/// Choose a visible corner for a newly imported reference image. Favor the
/// side away from the primary palette, then minimize overlap with existing
/// boards. This keeps the first image off the artist's controls and cascades
/// later images into unused corners instead of stacking them exactly.
fn default_reference_position(
    viewport: egui::Rect,
    size: [f32; 2],
    palette: Option<egui::Rect>,
    occupied: &[egui::Rect],
) -> egui::Pos2 {
    let margin = 16.0;
    let left = viewport.left() + margin;
    let right = viewport.right() - size[0] - margin;
    let top = viewport.top() + margin;
    let bottom = viewport.bottom() - size[1] - margin;
    let prefer_right = palette
        .map(|rect| rect.center().x < viewport.center().x)
        .unwrap_or(true);
    let corners = if prefer_right {
        [[right, top], [right, bottom], [left, top], [left, bottom]]
    } else {
        [[left, top], [left, bottom], [right, top], [right, bottom]]
    };
    let area = |rect: egui::Rect| rect.width().max(0.0) * rect.height().max(0.0);
    let overlap = |a: egui::Rect, b: egui::Rect| area(a.intersect(b));
    corners
        .into_iter()
        .map(|position| clamp_reference_position(position, size, viewport))
        .min_by(|left_pos, right_pos| {
            let score = |position: egui::Pos2| {
                let rect = egui::Rect::from_min_size(position, egui::vec2(size[0], size[1]));
                let palette_overlap = palette.map(|other| overlap(rect, other)).unwrap_or(0.0);
                // Palette overlap is more disruptive than board overlap, while
                // a lighter board penalty still spreads multi-image imports.
                palette_overlap * 4.0
                    + occupied
                        .iter()
                        .map(|other| overlap(rect, *other) * 1.5)
                        .sum::<f32>()
            };
            score(*left_pos).total_cmp(&score(*right_pos))
        })
        .unwrap_or_else(|| clamp_reference_position([left, top], size, viewport))
}

fn reference_zoom_about(
    layout: &mut crate::workspace::ReferenceLayout,
    viewport: egui::Rect,
    from: egui::Pos2,
    to: egui::Pos2,
    ratio: f32,
) -> bool {
    if !ratio.is_finite() || ratio <= 0.0 || !from.is_finite() || !to.is_finite() {
        return false;
    }
    let old_zoom = layout.view_zoom;
    let next_zoom = (old_zoom * ratio).clamp(
        crate::workspace::MIN_REFERENCE_ZOOM,
        crate::workspace::MAX_REFERENCE_ZOOM,
    );
    if !old_zoom.is_finite() || old_zoom <= 0.0 {
        return false;
    }
    let ratio = next_zoom / old_zoom;
    let origin = viewport.center() + egui::vec2(layout.view_pan[0], layout.view_pan[1]);
    let next_origin = to - (from - origin) * ratio;
    let next_pan = next_origin - viewport.center();
    if !next_pan.is_finite() {
        return false;
    }
    let changed = layout.view_zoom != next_zoom || layout.view_pan != [next_pan.x, next_pan.y];
    layout.view_zoom = next_zoom;
    layout.view_pan = [
        next_pan.x.clamp(-10000.0, 10000.0),
        next_pan.y.clamp(-10000.0, 10000.0),
    ];
    changed
}

#[cfg(test)]
mod reference_tests {
    use super::*;

    fn overlaps(left: egui::Rect, right: egui::Rect) -> bool {
        let intersection = left.intersect(right);
        intersection.width() > 0.0 && intersection.height() > 0.0
    }

    #[test]
    fn new_reference_boards_avoid_palette_and_stagger_around_existing_boards() {
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let size = default_reference_size(viewport);
        assert_eq!(size, [360.0, 300.0]);
        let left_palette =
            egui::Rect::from_min_size(egui::pos2(8.0, 48.0), egui::vec2(210.0, 700.0));
        let first = default_reference_position(viewport, size, Some(left_palette), &[]);
        let first_rect = egui::Rect::from_min_size(first, egui::vec2(size[0], size[1]));
        assert!(first.x > viewport.center().x);
        assert!(!overlaps(first_rect, left_palette));

        let second = default_reference_position(viewport, size, Some(left_palette), &[first_rect]);
        let second_rect = egui::Rect::from_min_size(second, egui::vec2(size[0], size[1]));
        assert_ne!(first_rect, second_rect);
        assert!(!overlaps(first_rect, second_rect));

        let right_palette =
            egui::Rect::from_min_size(egui::pos2(1060.0, 48.0), egui::vec2(210.0, 700.0));
        let left_side = default_reference_position(viewport, size, Some(right_palette), &[]);
        assert!(left_side.x < viewport.center().x);
        assert!(!overlaps(
            egui::Rect::from_min_size(left_side, egui::vec2(size[0], size[1])),
            right_palette
        ));

        let top_palette =
            egui::Rect::from_min_size(egui::pos2(300.0, 90.0), egui::vec2(680.0, 120.0));
        let below_top_palette = default_reference_position(viewport, size, Some(top_palette), &[]);
        assert!(!overlaps(
            egui::Rect::from_min_size(below_top_palette, egui::vec2(size[0], size[1])),
            top_palette
        ));
    }

    #[test]
    fn new_reference_board_fits_a_narrow_window_without_covering_left_palette() {
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let size = default_reference_size(viewport);
        let palette = egui::Rect::from_min_size(egui::pos2(8.0, 32.0), egui::vec2(210.0, 440.0));
        let position = default_reference_position(viewport, size, Some(palette), &[]);
        let board = egui::Rect::from_min_size(position, egui::vec2(size[0], size[1]));
        assert!(viewport.contains_rect(board));
        assert!(!overlaps(board, palette));
    }

    #[test]
    fn reference_window_bounds_block_canvas_input_in_physical_pixels() {
        let layout = crate::workspace::ReferenceLayout {
            path: PathBuf::from("reference.png"),
            position: [10.0, 20.0],
            size: [100.0, 80.0],
            opacity: 0.7,
            view_zoom: 1.0,
            view_pan: [0.0, 0.0],
            position_locked: false,
        };
        assert!(reference_contains_client(&layout, [220.0, 100.0], 2.0));
        assert!(!reference_contains_client(&layout, [19.0, 100.0], 2.0));
        assert!(!reference_contains_client(&layout, [0.0, 0.0], 0.0));
        assert!(!reference_contains_client(&layout, [f64::NAN, 0.0], 1.0));
    }

    #[test]
    fn reference_image_zoom_and_pan_map_to_bounded_viewport_geometry() {
        let viewport = egui::Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(200.0, 100.0));
        let fitted =
            reference_image_rect(viewport, egui::vec2(100.0, 50.0), 1.0, [0.0, 0.0]).unwrap();
        assert_eq!(fitted, viewport);
        let zoomed =
            reference_image_rect(viewport, egui::vec2(100.0, 50.0), 2.0, [10.0, -5.0]).unwrap();
        assert_eq!(zoomed.size(), egui::vec2(400.0, 200.0));
        assert_eq!(zoomed.center(), viewport.center() + egui::vec2(10.0, -5.0));
        assert!(reference_image_rect(viewport, egui::Vec2::ZERO, 1.0, [0.0, 0.0]).is_none());
        assert!(
            reference_image_rect(viewport, egui::vec2(1.0, 1.0), f32::NAN, [0.0, 0.0]).is_none()
        );
    }

    #[test]
    fn offscreen_reference_panels_are_clamped_to_the_current_viewport() {
        let viewport = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1000.0, 700.0));
        assert_eq!(
            clamp_reference_position([50_000.0, -50_000.0], [360.0, 300.0], viewport),
            egui::pos2(640.0, 0.0)
        );
        assert_eq!(
            clamp_reference_position([-50_000.0, 50_000.0], [1200.0, 900.0], viewport),
            egui::Pos2::ZERO
        );
        assert_eq!(
            centered_reference_position([360.0, 300.0], viewport),
            egui::pos2(320.0, 200.0)
        );
    }

    #[test]
    fn reference_gesture_keeps_the_focal_artwork_point_under_the_fingers() {
        let viewport = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(200.0, 100.0));
        let mut layout = crate::workspace::ReferenceLayout {
            path: PathBuf::from("reference.png"),
            position: [0.0, 0.0],
            size: [360.0, 300.0],
            opacity: 0.7,
            view_zoom: 1.0,
            view_pan: [0.0, 0.0],
            position_locked: false,
        };
        let from = egui::pos2(130.0, 70.0);
        let to = egui::pos2(140.0, 75.0);
        assert!(reference_zoom_about(&mut layout, viewport, from, to, 2.0));
        let new_origin = viewport.center() + egui::vec2(layout.view_pan[0], layout.view_pan[1]);
        let old_relative = from - viewport.center();
        assert!((new_origin.x + old_relative.x * layout.view_zoom - to.x).abs() < 0.001);
        assert!((new_origin.y + old_relative.y * layout.view_zoom - to.y).abs() < 0.001);
        assert!(!reference_zoom_about(
            &mut layout,
            viewport,
            from,
            to,
            f32::NAN
        ));
    }

    #[test]
    fn external_reference_decodes_into_a_ui_texture() {
        let path = std::env::temp_dir().join(format!(
            "rpl-reference-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let image = image::RgbaImage::from_pixel(2, 3, image::Rgba([240, 16, 120, 255]));
        image.save(&path).unwrap();
        let loaded = load_reference_texture(
            &egui::Context::default(),
            crate::workspace::ReferenceLayout {
                path: path.clone(),
                position: [0.0, 0.0],
                size: [300.0, 300.0],
                opacity: 0.5,
                view_zoom: 1.0,
                view_pan: [0.0, 0.0],
                position_locked: false,
            },
        )
        .unwrap();
        assert_eq!(loaded.texture.size(), [2, 3]);
        assert_eq!(loaded.layout.path, path);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reference_board_adds_jpeg_and_downscales_photos_with_partial_failure_feedback() {
        let dir = std::env::temp_dir().join(format!(
            "rpl-reference-import-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let large_jpeg = dir.join("phone-photo.jpg");
        image::RgbImage::from_pixel(2400, 1800, image::Rgb([120, 80, 200]))
            .save(&large_jpeg)
            .unwrap();
        let missing = dir.join("missing.png");
        let mut references = Vec::new();
        let context = egui::Context::default();

        add_reference_path(&context, &mut references, large_jpeg.clone()).unwrap();
        let reference = &references[0];
        assert_eq!(reference.source_size, [2400, 1800]);
        assert!(reference.texture.size()[0] <= MAX_REFERENCE_PREVIEW_EDGE as usize);
        assert!(reference.texture.size()[1] <= MAX_REFERENCE_PREVIEW_EDGE as usize);
        assert_eq!(references[0].layout.path, large_jpeg);

        let error = add_reference_path(&context, &mut references, missing).unwrap_err();
        assert!(error.contains("missing.png"));
        assert_eq!(
            references.len(),
            1,
            "successful imports survive later errors"
        );
        let duplicate = references[0].layout.path.clone();
        assert!(
            add_reference_path(&context, &mut references, duplicate)
                .unwrap_err()
                .contains("already on the reference board")
        );

        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LassoAppend {
    Unchanged,
    Added,
    LimitReached,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct QuickShapeRecognition {
    kind: ShapeKind,
    start: [f64; 2],
    end: [f64; 2],
}

/// Recognize deliberately simple single-stroke lines and closed shapes. The
/// returned geometry is rendered by the normal raster shape operation; noisy
/// or incomplete gestures are rejected rather than guessed.
fn recognize_quick_shape(points: &[[f64; 2]]) -> Option<QuickShapeRecognition> {
    use paint_document::editing::MAX_SELECTION_POINTS;
    if points.len() < 3
        || points.len() > MAX_SELECTION_POINTS
        || points
            .iter()
            .flatten()
            .any(|value| !value.is_finite() || !(0.0..=4096.0).contains(value))
    {
        return None;
    }
    let first = points[0];
    let last = *points.last()?;
    let bounds = points
        .iter()
        .fold([first[0], first[1], first[0], first[1]], |bounds, point| {
            [
                bounds[0].min(point[0]),
                bounds[1].min(point[1]),
                bounds[2].max(point[0]),
                bounds[3].max(point[1]),
            ]
        });
    let width = bounds[2] - bounds[0];
    let height = bounds[3] - bounds[1];
    let diagonal = width.hypot(height);
    if diagonal < 8.0 {
        return None;
    }
    let closed = (first[0] - last[0]).hypot(first[1] - last[1]) <= (diagonal * 0.15).max(6.0);
    if !closed {
        let delta = [last[0] - first[0], last[1] - first[1]];
        let length = delta[0].hypot(delta[1]);
        if length < 8.0 {
            return None;
        }
        let max_deviation = points[1..points.len() - 1]
            .iter()
            .map(|point| {
                ((point[0] - first[0]) * delta[1] - (point[1] - first[1]) * delta[0]).abs() / length
            })
            .fold(0.0_f64, f64::max);
        return (max_deviation <= (length * 0.06).max(2.0)).then_some(QuickShapeRecognition {
            kind: ShapeKind::Line,
            start: first,
            end: last,
        });
    }
    let tolerance = (width.min(height) * 0.09).max(2.0);
    if width < 8.0 || height < 8.0 {
        return None;
    }
    let mut edge_counts = [0_usize; 4];
    let mut near_edge = 0_usize;
    let mut radial_error = 0.0;
    let mut radial_max = 0.0_f64;
    let center = [(bounds[0] + bounds[2]) * 0.5, (bounds[1] + bounds[3]) * 0.5];
    for point in points {
        let distances = [
            (point[0] - bounds[0]).abs(),
            (point[1] - bounds[1]).abs(),
            (point[0] - bounds[2]).abs(),
            (point[1] - bounds[3]).abs(),
        ];
        let (edge, distance) = distances
            .iter()
            .copied()
            .enumerate()
            .min_by(|left, right| left.1.total_cmp(&right.1))?;
        if distance <= tolerance {
            near_edge += 1;
            edge_counts[edge] += 1;
        }
        let normalized_x = (point[0] - center[0]) / (width * 0.5);
        let normalized_y = (point[1] - center[1]) / (height * 0.5);
        let error = (normalized_x.hypot(normalized_y) - 1.0).abs();
        radial_error += error;
        radial_max = radial_max.max(error);
    }
    let four_sides = edge_counts.into_iter().filter(|count| *count > 0).count();
    let (aligned_segments, segment_count) =
        points
            .windows(2)
            .fold((0_usize, 0_usize), |(aligned, count), pair| {
                let dx = (pair[1][0] - pair[0][0]).abs();
                let dy = (pair[1][1] - pair[0][1]).abs();
                let length = dx.hypot(dy);
                (
                    aligned
                        + usize::from(length > 0.0 && (dx <= length * 0.15 || dy <= length * 0.15)),
                    count + usize::from(length > 0.0),
                )
            });
    if four_sides >= 3
        && near_edge * 100 >= points.len() * 72
        && segment_count > 0
        && aligned_segments * 100 >= segment_count * 75
    {
        return Some(QuickShapeRecognition {
            kind: ShapeKind::Rectangle,
            start: [bounds[0], bounds[1]],
            end: [bounds[2], bounds[3]],
        });
    }
    radial_error /= points.len() as f64;
    (radial_error <= 0.1 && radial_max <= 0.25).then_some(QuickShapeRecognition {
        kind: ShapeKind::Ellipse,
        start: [bounds[0], bounds[1]],
        end: [bounds[2], bounds[3]],
    })
}

fn append_lasso_point(points: &mut Vec<[f64; 2]>, position: [f64; 2]) -> LassoAppend {
    let Some(last) = points.last().copied() else {
        return LassoAppend::LimitReached;
    };
    if (position[0] - last[0]).hypot(position[1] - last[1]) < 2.0 {
        return LassoAppend::Unchanged;
    }
    if points.len() >= paint_document::editing::MAX_SELECTION_POINTS {
        return LassoAppend::LimitReached;
    }
    points.push(position);
    LassoAppend::Added
}

fn native_project_path(path: &std::path::Path) -> PathBuf {
    path.with_extension("rpl")
}

fn brush_display_name(kind: BrushKind) -> &'static str {
    match kind {
        BrushKind::Round => "Hard round",
        BrushKind::Ink => "Ink pen",
        BrushKind::Pencil => "Pencil",
        BrushKind::Marker => "Marker",
        BrushKind::Airbrush => "Airbrush",
        BrushKind::Soft => "Soft brush",
        BrushKind::Textured => "Textured brush",
        BrushKind::Calligraphy => "Calligraphy",
        BrushKind::Eraser => "Eraser",
        BrushKind::Wash => "Wash · experimental",
    }
}

#[derive(Clone)]
pub(crate) enum Action {
    Fill(bool),
    Deselect,
    Transform([f64; 6]),
    Crop,
    New,
    Open,
    Save,
    SaveAs,
    RetryClose,
    SaveBrush,
    LoadBrush,
    Export,
    Import,
    PlaceFile(PathBuf),
    CommitPlacedImage,
    CancelPlacedImage,
    ImportOra,
    ExportOra,
    ExportSvg,
    Recover(PathBuf),
    Recent(PathBuf),
    RemoveRecovery(PathBuf),
    RemoveDraft(PathBuf),
    AddReference(PathBuf),
    Undo,
    Redo,
    Add,
    Duplicate,
    Delete,
    DuplicateLayer(u64),
    CopySelectionToLayer,
    MoveSelectionToLayer,
    DeleteLayer(u64),
    ClearLayer(u64),
    DeleteVectorPath(u64),
    DuplicateVectorPath(u64),
    TransformVectorPath(u64, f64, f64),
    SetVectorPathStyle(u64, [u8; 4], f64),
    SetVectorPathClosed(u64, bool),
    SetVectorPathFill(u64, Option<[u8; 4]>),
    SetVectorPathVisibility(u64, bool),
    SelectVectorPath(u64),
    MoveVectorPathAnchor(u64, usize, [f64; 2]),
    MoveVectorPathHandle(u64, usize, VectorHandle, [f64; 2]),
    ConvertVectorPathSegmentToCubic(u64, usize),
    InsertVectorPathAnchor(u64, usize),
    DeleteVectorPathAnchor(u64, usize),
    Clear,
    Select(u64),
    SelectRasterTarget(u64),
    SelectMaskTarget(u64),
    Move(i32),
    MoveLayer(u64, i32),
    MoveLayerTo(u64, usize),
    Layer(u64, String, bool, bool, u8, Blend),
    AddLayerMask(u64),
    SetLayerMaskEnabled(u64, bool),
    InvertLayerMask(u64),
    ClearLayerMask(u64),
    RemoveLayerMask(u64),
    EditLayerMask(u64, bool),
}

pub(crate) fn vector_handle_editor_contents(
    ui: &mut egui::Ui,
    path: &paint_document::vector::VectorPath,
    anchor: usize,
    selected: &mut Option<(u64, usize, VectorHandle)>,
    actions: &mut Vec<Action>,
    emit_test_markers: bool,
) {
    ui.horizontal(|ui| {
        for (handle, label) in [
            (VectorHandle::Incoming, "Incoming"),
            (VectorHandle::Outgoing, "Outgoing"),
        ] {
            let available = path.control_handle(anchor, handle).is_some();
            let is_selected = *selected == Some((path.id, anchor, handle));
            let button_width = ((ui.available_width() - 4.0) / 2.0).max(72.0);
            let button = ui
                .add_enabled_ui(available, |ui| {
                    ui.add_sized(
                        [button_width, 44.0],
                        egui::Button::selectable(is_selected, format!("{label} handle")),
                    )
                })
                .inner;
            if emit_test_markers {
                crate::studio_log!(
                    "UI_TEST_VECTOR_HANDLE_SELECTOR_RECT: {handle:?} {:.1} {:.1} {:.1} {:.1} {:.2}",
                    button.rect.left(),
                    button.rect.top(),
                    button.rect.width(),
                    button.rect.height(),
                    ui.ctx().pixels_per_point()
                );
            }
            if button.clicked() {
                *selected = Some((path.id, anchor, handle));
                if emit_test_markers {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_HANDLE_SELECTED: {} {anchor} {handle:?}",
                        path.id
                    );
                }
            }
        }
    });
    if let Some((handle_path, handle_anchor, handle)) = selected.filter(|(id, index, handle)| {
        *id == path.id && *index == anchor && path.control_handle(*index, *handle).is_some()
    }) && let Some(mut point) = path.control_handle(handle_anchor, handle)
    {
        let mut changed = false;
        ui.horizontal(|ui| {
            let x = ui.add(
                egui::DragValue::new(&mut point[0])
                    .speed(0.5)
                    .range(
                        -paint_document::vector::MAX_VECTOR_COORDINATE
                            ..=paint_document::vector::MAX_VECTOR_COORDINATE,
                    )
                    .prefix("X "),
            );
            x.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::DragValue,
                    ui.is_enabled(),
                    format!("Vector {handle:?} handle X position"),
                )
            });
            changed |= x.changed();
            let y = ui.add(
                egui::DragValue::new(&mut point[1])
                    .speed(0.5)
                    .range(
                        -paint_document::vector::MAX_VECTOR_COORDINATE
                            ..=paint_document::vector::MAX_VECTOR_COORDINATE,
                    )
                    .prefix("Y "),
            );
            y.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::DragValue,
                    ui.is_enabled(),
                    format!("Vector {handle:?} handle Y position"),
                )
            });
            changed |= y.changed();
        });
        let apply = ui
            .add_enabled_ui(changed, |ui| {
                ui.add_sized(
                    [ui.available_width(), 44.0],
                    egui::Button::new("Apply handle position"),
                )
            })
            .inner;
        if emit_test_markers {
            crate::studio_log!(
                "UI_TEST_VECTOR_HANDLE_APPLY_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                apply.rect.left(),
                apply.rect.top(),
                apply.rect.width(),
                apply.rect.height(),
                ui.ctx().pixels_per_point()
            );
        }
        if apply.clicked() {
            actions.push(Action::MoveVectorPathHandle(
                handle_path,
                handle_anchor,
                handle,
                point,
            ));
        }
    }
}

/// Show the selected vector object's editable anchor, curve-handle, and
/// appearance controls inside Inspector → Edit. Canvas dragging remains the
/// fastest direct manipulation path; these controls provide precise and
/// keyboard-operable alternatives over the same document transaction model.
pub(crate) struct VectorPathInspectorState<'a> {
    pub(crate) node_editor: &'a mut Option<(u64, usize, [f64; 2])>,
    pub(crate) handle_editor: &'a mut Option<(u64, usize, VectorHandle)>,
    pub(crate) pending_style: &'a mut Option<(u64, [u8; 4], f64)>,
    pub(crate) canvas_input_exclusions: &'a mut Vec<egui::Rect>,
}

pub(crate) fn vector_path_inspector_contents(
    ui: &mut egui::Ui,
    path: &paint_document::vector::VectorPath,
    document_size: [f64; 2],
    brush_color: [u8; 3],
    state: VectorPathInspectorState<'_>,
    actions: &mut Vec<Action>,
    emit_test_markers: bool,
) {
    let VectorPathInspectorState {
        node_editor,
        handle_editor,
        pending_style,
        canvas_input_exclusions,
    } = state;
    ui.label(format!("Selected vector · path {}", path.id));
    let editing = node_editor.is_some_and(|(path_id, _, _)| path_id == path.id);
    let edit_nodes = ui.add_sized(
        [ui.available_width(), 44.0],
        egui::Button::selectable(editing, "Edit anchors"),
    );
    edit_nodes.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            ui.is_enabled(),
            editing,
            "Edit vector anchors",
        )
    });
    let edit_nodes =
        edit_nodes.on_hover_text("Show editable anchors and Bézier handles on the canvas");
    if emit_test_markers {
        crate::studio_log!(
            "UI_TEST_INSPECTOR_VECTOR_EDIT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            edit_nodes.rect.left(),
            edit_nodes.rect.top(),
            edit_nodes.rect.width(),
            edit_nodes.rect.height(),
            ui.ctx().pixels_per_point()
        );
        crate::studio_log!(
            "UI_TEST_VECTOR_EDIT_NODES_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            edit_nodes.rect.left(),
            edit_nodes.rect.top(),
            edit_nodes.rect.width(),
            edit_nodes.rect.height(),
            ui.ctx().pixels_per_point()
        );
    }
    if edit_nodes.clicked() {
        *node_editor = if editing {
            None
        } else {
            Some((path.id, 0, path.start))
        };
        *handle_editor = None;
        if emit_test_markers {
            crate::studio_log!("UI_TEST_VECTOR_NODE_EDITING: {} {}", path.id, !editing);
        }
    }

    let pending = pending_style.filter(|(pending_id, _, _)| *pending_id == path.id);
    let mut width = pending.map_or(path.width as f32, |(_, _, width)| width as f32);
    let mut stroke = pending.map_or(path.stroke, |(_, stroke, _)| stroke);
    ui.label(format!("Stroke width · {width:.0} px"));
    let width_response = ui.add_sized(
        [ui.available_width(), 44.0],
        egui::Slider::new(&mut width, 0.25..=512.0).text("Stroke width"),
    );
    width_response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Slider,
            ui.is_enabled(),
            format!("Vector stroke width, {width:.1} pixels"),
        )
    });
    if emit_test_markers {
        crate::studio_log!(
            "UI_TEST_VECTOR_WIDTH_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            width_response.rect.left(),
            width_response.rect.top(),
            width_response.rect.width(),
            width_response.rect.height(),
            ui.ctx().pixels_per_point()
        );
        let pointer = ui.ctx().input(|input| {
            (
                input.pointer.hover_pos(),
                input.pointer.button_pressed(egui::PointerButton::Primary),
                input.pointer.button_released(egui::PointerButton::Primary),
                input.pointer.primary_down(),
            )
        });
        if width_response.hovered() || pointer.1 || pointer.2 {
            crate::studio_log!(
                "UI_TEST_VECTOR_SLIDER_POINTER: down={} pressed={} released={} pos={:?} hovered={} changed={} value={width:.4}",
                pointer.3,
                pointer.1,
                pointer.2,
                pointer.0,
                width_response.hovered(),
                width_response.changed(),
            );
        }
    }
    ui.horizontal(|ui| {
        let color = egui::Color32::from_rgb(brush_color[0], brush_color[1], brush_color[2]);
        ui.label("Path color");
        ui.colored_label(color, crate::color_controls::format_hex_rgb(brush_color));
    });
    let apply_color = ui.add_sized(
        [ui.available_width(), 44.0],
        egui::Button::new("Apply current color to path"),
    );
    apply_color.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            "Apply current color to vector path",
        )
    });
    if emit_test_markers {
        crate::studio_log!(
            "UI_TEST_VECTOR_APPLY_COLOR_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            apply_color.rect.left(),
            apply_color.rect.top(),
            apply_color.rect.width(),
            apply_color.rect.height(),
            ui.ctx().pixels_per_point()
        );
    }
    if apply_color.clicked() {
        stroke[..3].copy_from_slice(&brush_color);
    }
    {
        if width_response.dragged() {
            *pending_style = Some((path.id, stroke, f64::from(width)));
        } else if width_response.changed() || apply_color.clicked() || width_response.drag_stopped()
        {
            if stroke != path.stroke || (f64::from(width) - path.width).abs() > 1.0e-9 {
                actions.push(Action::SetVectorPathStyle(
                    path.id,
                    stroke,
                    f64::from(width),
                ));
            }
            *pending_style = None;
        }
    }

    if !editing {
        ui.weak("Select Edit anchors to expose point and handle controls.");
        return;
    }

    let anchors = path.anchor_points();
    if anchors.is_empty() {
        *node_editor = None;
        return;
    }
    let (editor_path, selected_index, _) = node_editor.unwrap_or((path.id, 0, path.start));
    let selected_index = selected_index.min(anchors.len() - 1);
    let anchor_button = ui.add_sized(
        [ui.available_width(), 44.0],
        egui::Button::new(format!(
            "Anchor {} of {} · edit points",
            selected_index + 1,
            anchors.len()
        )),
    );
    anchor_button.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            format!("Vector anchor {} controls", selected_index + 1),
        )
    });
    let mut popup_rect = None;
    let popup = egui::Popup::menu(&anchor_button)
        .id(egui::Id::new(("vector-anchor-controls", path.id)))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            let mut next_index = selected_index;
            let mut point = anchors[next_index];
            ui.label(format!("Anchor {} of {}", next_index + 1, anchors.len()));
            ui.horizontal(|ui| {
                let previous = ui
                    .add_enabled_ui(next_index > 0, |ui| {
                        ui.add_sized([72.0, 44.0], egui::Button::new("Previous"))
                    })
                    .inner;
                if previous.clicked() {
                    next_index -= 1;
                }
                let next = ui
                    .add_enabled_ui(next_index + 1 < anchors.len(), |ui| {
                        ui.add_sized([72.0, 44.0], egui::Button::new("Next"))
                    })
                    .inner;
                if next.clicked() {
                    next_index += 1;
                }
            });
            if next_index != selected_index {
                point = anchors[next_index];
                *handle_editor = None;
            }
            ui.horizontal(|ui| {
                let coordinate_width = ((ui.available_width() - 8.0) / 2.0).max(80.0);
                ui.add_sized(
                    [coordinate_width, 44.0],
                    egui::DragValue::new(&mut point[0])
                        .speed(0.5)
                        .range(0.0..=document_size[0])
                        .prefix("X "),
                )
                .widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::DragValue,
                        ui.is_enabled(),
                        "Vector anchor X position",
                    )
                });
                ui.add_sized(
                    [coordinate_width, 44.0],
                    egui::DragValue::new(&mut point[1])
                        .speed(0.5)
                        .range(0.0..=document_size[1])
                        .prefix("Y "),
                )
                .widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::DragValue,
                        ui.is_enabled(),
                        "Vector anchor Y position",
                    )
                });
            });
            if point != anchors[next_index] {
                if ui
                    .add_sized(
                        [ui.available_width(), 44.0],
                        egui::Button::new("Apply position"),
                    )
                    .clicked()
                {
                    actions.push(Action::MoveVectorPathAnchor(path.id, next_index, point));
                }
            } else {
                ui.weak("Drag an anchor on the canvas or enter exact coordinates.");
            }

            if path.segments.iter().any(|segment| {
                matches!(
                    segment,
                    paint_document::vector::VectorSegment::CubicTo { .. }
                )
            }) {
                let handles = ui.collapsing("Bézier handles", |ui| {
                    vector_handle_editor_contents(
                        ui,
                        path,
                        next_index,
                        handle_editor,
                        actions,
                        emit_test_markers,
                    );
                });
                if emit_test_markers {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_HANDLES_SECTION_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        handles.header_response.rect.left(),
                        handles.header_response.rect.top(),
                        handles.header_response.rect.width(),
                        handles.header_response.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
            }
            let curve_segment_index = if matches!(
                path.segments.get(next_index),
                Some(paint_document::vector::VectorSegment::LineTo { .. })
            ) {
                Some(next_index)
            } else if next_index > 0
                && matches!(
                    path.segments.get(next_index - 1),
                    Some(paint_document::vector::VectorSegment::LineTo { .. })
                )
            {
                Some(next_index - 1)
            } else {
                None
            };
            let curve = ui
                .add_enabled_ui(curve_segment_index.is_some(), |ui| {
                    ui.add_sized(
                        [ui.available_width(), 44.0],
                        egui::Button::new("Convert adjacent line to curve"),
                    )
                })
                .inner;
            if emit_test_markers {
                crate::studio_log!(
                    "UI_TEST_VECTOR_CURVE_SEGMENT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                    curve.rect.left(),
                    curve.rect.top(),
                    curve.rect.width(),
                    curve.rect.height(),
                    ui.ctx().pixels_per_point()
                );
            }
            if curve.clicked()
                && let Some(after_anchor) = curve_segment_index
            {
                actions.push(Action::ConvertVectorPathSegmentToCubic(
                    path.id,
                    after_anchor,
                ));
            }
            ui.horizontal(|ui| {
                let button_width = ((ui.available_width() - 8.0) / 2.0).max(80.0);
                let insert = ui
                    .add_enabled_ui(next_index + 1 < anchors.len(), |ui| {
                        ui.add_sized([button_width, 44.0], egui::Button::new("Insert midpoint"))
                    })
                    .inner;
                let remove = ui
                    .add_enabled_ui(path.can_remove_anchor(next_index), |ui| {
                        ui.add_sized([button_width, 44.0], egui::Button::new("Delete anchor"))
                    })
                    .inner;
                if emit_test_markers {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_ANCHOR_INSERT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        insert.rect.left(),
                        insert.rect.top(),
                        insert.rect.width(),
                        insert.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                    crate::studio_log!(
                        "UI_TEST_VECTOR_ANCHOR_DELETE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        remove.rect.left(),
                        remove.rect.top(),
                        remove.rect.width(),
                        remove.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                if insert.clicked() {
                    actions.push(Action::InsertVectorPathAnchor(path.id, next_index));
                }
                if remove.clicked() {
                    actions.push(Action::DeleteVectorPathAnchor(path.id, next_index));
                }
            });
            popup_rect = Some(ui.min_rect().expand(6.0));
            *node_editor = Some((editor_path, next_index, point));
        });
    if emit_test_markers {
        crate::studio_log!("UI_TEST_VECTOR_EDITOR_POPUP_OPEN: {}", popup.is_some());
    }
    if let Some(rect) = popup_rect {
        canvas_input_exclusions.push(rect);
        ui.ctx().data_mut(|data| {
            data.insert_temp(
                egui::Id::new(("vector-anchor-controls-rect", path.id)),
                rect,
            );
        });
        if emit_test_markers {
            crate::studio_log!(
                "UI_TEST_VECTOR_EDITOR_POPUP_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                rect.left(),
                rect.top(),
                rect.width(),
                rect.height(),
                ui.ctx().pixels_per_point()
            );
        }
    }
    if emit_test_markers {
        crate::studio_log!(
            "UI_TEST_VECTOR_ANCHOR_CONTROLS_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            anchor_button.rect.left(),
            anchor_button.rect.top(),
            anchor_button.rect.width(),
            anchor_button.rect.height(),
            ui.ctx().pixels_per_point()
        );
    }
}

#[derive(Clone)]
struct LayerMenuTarget {
    id: u64,
    layer_count: usize,
    layer_index: usize,
    emit_test_markers: bool,
    name: String,
    visible: bool,
    locked: bool,
    selected: bool,
    has_selection: bool,
    opacity: u8,
    blend: Blend,
}

fn compact_layer_label(name: &str, available_width: f32) -> String {
    // Manrope 14pt semi-bold averages under eight logical points per glyph;
    // use a conservative bound so long names cannot expand the canvas-first
    // Inspector beyond its dock width. The full name remains in AccessKit and
    // the row tooltip, and the editable name field keeps the original value.
    let max_chars = (available_width.max(0.0) / 8.5).floor() as usize;
    let chars = name.chars().collect::<Vec<_>>();
    if chars.len() <= max_chars {
        return name.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut shortened = chars.into_iter().take(max_chars - 1).collect::<String>();
    shortened.push('…');
    shortened
}

pub(crate) struct LayerDragUi<'a> {
    pub handles: &'a mut Vec<(u64, egui::Rect)>,
    pub drop_targets: &'a mut Vec<(u64, egui::Rect)>,
    pub source: Option<u64>,
    pub target: Option<u64>,
}

fn layer_actions_menu(
    ui: &mut egui::Ui,
    target: LayerMenuTarget,
    actions: &mut Vec<Action>,
    focus_rename: &mut bool,
) {
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_MENU_STATE: {} visible={} locked={}",
            target.id,
            target.visible,
            target.locked
        );
    }
    let select = ui.button("Select layer");
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_SELECT_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            select.rect.left(),
            select.rect.top(),
            select.rect.width(),
            select.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if select.clicked() {
        actions.push(Action::Select(target.id));
        ui.close();
    }
    if ui.button("Rename layer…").clicked() {
        actions.push(Action::Select(target.id));
        *focus_rename = true;
        ui.close();
    }
    let mut visible = target.visible;
    let visibility = ui.checkbox(&mut visible, "Visible");
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_VISIBLE_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            visibility.rect.left(),
            visibility.rect.top(),
            visibility.rect.width(),
            visibility.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if visibility.changed() {
        if target.emit_test_markers {
            crate::studio_log!(
                "UI_TEST_LAYER_VISIBILITY_CHANGED: {} {}",
                target.id,
                visible
            );
        }
        actions.push(Action::Layer(
            target.id,
            target.name.clone(),
            visible,
            target.locked,
            target.opacity,
            target.blend,
        ));
    }
    let mut locked = target.locked;
    let locking = ui.checkbox(&mut locked, "Locked");
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_LOCKED_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            locking.rect.left(),
            locking.rect.top(),
            locking.rect.width(),
            locking.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if locking.changed() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_LOCK_CHANGED: {} {}", target.id, locked);
        }
        actions.push(Action::Layer(
            target.id,
            target.name.clone(),
            target.visible,
            locked,
            target.opacity,
            target.blend,
        ));
    }
    ui.separator();
    let duplicate = ui.button("Duplicate layer");
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_DUPLICATE_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            duplicate.rect.left(),
            duplicate.rect.top(),
            duplicate.rect.width(),
            duplicate.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if duplicate.clicked() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_DUPLICATE_CLICKED: {}", target.id);
        }
        actions.push(Action::DuplicateLayer(target.id));
        ui.close();
    }
    let copy_selection = ui
        .add_enabled(
            target.selected && target.has_selection && target.visible && !target.locked,
            egui::Button::new("Copy selected pixels to new layer"),
        )
        .on_hover_text(if !target.has_selection {
            "Make a rectangle, ellipse, or lasso selection first"
        } else if !target.selected {
            "Select this layer before copying selected pixels"
        } else if !target.visible || target.locked {
            "The active source layer must be visible and unlocked"
        } else {
            "Copy selected pixels above this layer; the source remains unchanged"
        });
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_COPY_SELECTION_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            copy_selection.rect.left(),
            copy_selection.rect.top(),
            copy_selection.rect.width(),
            copy_selection.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if copy_selection.clicked() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_COPY_SELECTION_CLICKED: {}", target.id);
        }
        actions.push(Action::CopySelectionToLayer);
        ui.close();
    }
    let move_selection = ui
        .add_enabled(
            target.selected && target.has_selection && target.visible && !target.locked,
            egui::Button::new("Move selected pixels to new layer"),
        )
        .on_hover_text(
            "Move selected pixels above this layer; opacity and blend mode are retained",
        );
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_MOVE_SELECTION_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            move_selection.rect.left(),
            move_selection.rect.top(),
            move_selection.rect.width(),
            move_selection.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if move_selection.clicked() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_MOVE_SELECTION_CLICKED: {}", target.id);
        }
        actions.push(Action::MoveSelectionToLayer);
        ui.close();
    }
    let clear = ui.add_enabled(!target.locked, egui::Button::new("Clear layer contents"));
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_CLEAR_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            clear.rect.left(),
            clear.rect.top(),
            clear.rect.width(),
            clear.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if clear.clicked() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_CLEAR_CLICKED: {}", target.id);
        }
        actions.push(Action::ClearLayer(target.id));
        ui.close();
    }
    let delete = ui.add_enabled(target.layer_count > 1, egui::Button::new("Delete layer"));
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_DELETE_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            delete.rect.left(),
            delete.rect.top(),
            delete.rect.width(),
            delete.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if delete.clicked() {
        actions.push(Action::DeleteLayer(target.id));
        ui.close();
    }
    ui.separator();
    ui.small("Mask actions are in Selected layer settings.");
    ui.separator();
    let bring_forward = ui.add_enabled(
        target.layer_index + 1 < target.layer_count,
        egui::Button::new("Bring forward"),
    );
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_BRING_FORWARD_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            bring_forward.rect.left(),
            bring_forward.rect.top(),
            bring_forward.rect.width(),
            bring_forward.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if bring_forward.clicked() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_MOVE_MENU_CLICKED: {} 1", target.id);
        }
        actions.push(Action::MoveLayer(target.id, 1));
        ui.close();
    }
    let send_backward = ui.add_enabled(target.layer_index > 0, egui::Button::new("Send backward"));
    if target.emit_test_markers {
        crate::studio_log!(
            "UI_TEST_LAYER_SEND_BACKWARD_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            send_backward.rect.left(),
            send_backward.rect.top(),
            send_backward.rect.width(),
            send_backward.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if send_backward.clicked() {
        if target.emit_test_markers {
            crate::studio_log!("UI_TEST_LAYER_MOVE_MENU_CLICKED: {} -1", target.id);
        }
        actions.push(Action::MoveLayer(target.id, -1));
        ui.close();
    }
}

#[derive(Clone, Copy)]
enum FileRequest {
    OpenProject,
    SaveProjectAs,
    SaveBrush,
    LoadBrush,
    ExportPng,
    PlaceImage,
    ImportOra,
    ExportOra,
    ExportSvg,
    AddReferences,
}
impl FileRequest {
    fn action(self) -> Option<Action> {
        Some(match self {
            Self::OpenProject => Action::Open,
            Self::SaveProjectAs => Action::SaveAs,
            Self::SaveBrush => Action::SaveBrush,
            Self::LoadBrush => Action::LoadBrush,
            Self::ExportPng => Action::Export,
            Self::PlaceImage => return None,
            Self::ImportOra => Action::ImportOra,
            Self::ExportOra => Action::ExportOra,
            Self::ExportSvg => Action::ExportSvg,
            Self::AddReferences => return None,
        })
    }
}

fn selected_layer_settings(
    ui: &mut egui::Ui,
    project: &mut Engine,
    actions: &mut Vec<Action>,
    test_mode: bool,
    editing_mask: Option<u64>,
) {
    if let Some(layer) = project
        .state()
        .layers
        .iter()
        .find(|layer| layer.id == project.state().selected)
    {
        let id = layer.id;
        let mut percent = f32::from(layer.opacity) * (100.0 / 255.0);
        let mut opacity = layer.opacity;
        let mut blend = layer.blend;
        let mask_exists = layer.mask.is_some();
        let mut mask_enabled = layer.mask.as_ref().is_none_or(|mask| mask.enabled);
        let mask_inverted = layer.mask.as_ref().is_some_and(|mask| mask.inverted);
        let is_editing_mask = editing_mask == Some(id);
        let mut changed = false;
        let mut mask_enabled_changed = false;
        let settings_width = ui.available_width().clamp(180.0, 260.0);
        let mut layer_name = layer.name.clone();
        let rename = ui.add_sized(
            [ui.available_width(), 36.0],
            egui::TextEdit::singleline(&mut layer_name)
                .id(egui::Id::new(("layer-flyout-name", id)))
                .char_limit(64)
                .hint_text("Selected layer name"),
        );
        rename.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::TextEdit,
                ui.is_enabled(),
                "Selected layer name",
            )
        });
        if rename.changed() {
            actions.push(Action::Layer(
                id,
                layer_name,
                layer.visible,
                layer.locked,
                layer.opacity,
                layer.blend,
            ));
        }
        let settings = egui::CollapsingHeader::new("Selected layer settings")
            .id_salt(("layer-settings", id))
            .default_open(true)
            .show(ui, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(settings_width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Opacity");
                            ui.label(format!("{percent:.0}%"));
                        });
                        ui.spacing_mut().slider_width = settings_width;
                        let opacity_control = ui.add_sized(
                            [ui.available_width(), 26.0],
                            egui::Slider::new(&mut percent, 0.0..=100.0).show_value(false),
                        );
                        opacity_control.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Slider,
                                ui.is_enabled(),
                                format!("Layer opacity, {percent:.0}%"),
                            )
                        });
                        if test_mode {
                            let pointer = ui.ctx().input(|input| {
                                (
                                    input.pointer.hover_pos(),
                                    input.pointer.button_pressed(egui::PointerButton::Primary),
                                    input.pointer.button_released(egui::PointerButton::Primary),
                                    input.pointer.primary_down(),
                                )
                            });
                            if opacity_control.hovered() || pointer.1 || pointer.2 {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_OPACITY_POINTER: hovered={} changed={} value={percent:.3} pos={:?} pressed={} released={} down={}",
                                    opacity_control.hovered(),
                                    opacity_control.changed(),
                                    pointer.0,
                                    pointer.1,
                                    pointer.2,
                                    pointer.3,
                                );
                            }
                        }
                        if test_mode {
                            crate::studio_log!(
                                "UI_TEST_LAYER_OPACITY_SLIDER_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                opacity_control.rect.left(),
                                opacity_control.rect.top(),
                                opacity_control.rect.width(),
                                opacity_control.rect.height(),
                                ui.ctx().pixels_per_point(),
                            );
                        }
                        if opacity_control.changed() {
                            opacity = (percent * 2.55).round() as u8;
                            changed = true;
                        }
                        let blend_control = egui::ComboBox::from_id_salt(("flyout-blend", id))
                            .selected_text(format!("{blend:?}"))
                            .show_ui(ui, |ui| {
                                for mode in [
                                    Blend::Normal,
                                    Blend::Multiply,
                                    Blend::Screen,
                                    Blend::Overlay,
                                ] {
                                    let option = ui.selectable_value(
                                        &mut blend,
                                        mode,
                                        format!("{mode:?}"),
                                    );
                                    if test_mode {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_BLEND_OPTION_RECT: {mode:?} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            option.rect.left(),
                                            option.rect.top(),
                                            option.rect.width(),
                                            option.rect.height(),
                                            ui.ctx().pixels_per_point(),
                                        );
                                    }
                                }
                            });
                        if test_mode {
                            crate::studio_log!(
                                "UI_TEST_LAYER_BLEND_COMBO_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                blend_control.response.rect.left(),
                                blend_control.response.rect.top(),
                                blend_control.response.rect.width(),
                                blend_control.response.rect.height(),
                                ui.ctx().pixels_per_point(),
                            );
                        }
                        changed |= blend != layer.blend;

                        ui.separator();
                        if !mask_exists {
                            ui.label(crate::ui_tokens::type_text(
                                "Layer mask",
                                crate::ui_tokens::TypeRole::SectionTitle,
                                ui.visuals().text_color(),
                            ));
                            let add = ui.button("Add white mask");
                            add.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    "Add white layer mask",
                                )
                            });
                            if test_mode {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_MASK_ADD_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    add.rect.left(), add.rect.top(), add.rect.width(),
                                    add.rect.height(), ui.ctx().pixels_per_point(),
                                );
                            }
                            if add.clicked() {
                                actions.push(Action::AddLayerMask(id));
                            }
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(crate::ui_tokens::type_text(
                                    "Layer mask",
                                    crate::ui_tokens::TypeRole::SectionTitle,
                                    ui.visuals().text_color(),
                                ));
                                let enabled = ui.checkbox(&mut mask_enabled, "Enabled");
                                enabled.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Checkbox,
                                        ui.is_enabled(),
                                        "Layer mask enabled",
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_ENABLED_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        enabled.rect.left(), enabled.rect.top(), enabled.rect.width(),
                                        enabled.rect.height(), ui.ctx().pixels_per_point(),
                                    );
                                }
                                mask_enabled_changed = enabled.changed();
                            });
                            ui.horizontal_wrapped(|ui| {
                                let edit = ui.button(if is_editing_mask { "Stop" } else { "Edit" });
                                edit.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        if is_editing_mask {
                                            "Stop editing layer mask"
                                        } else {
                                            "Edit layer mask with brush"
                                        },
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_EDIT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        edit.rect.left(), edit.rect.top(), edit.rect.width(),
                                        edit.rect.height(), ui.ctx().pixels_per_point(),
                                    );
                                }
                                if edit.clicked() {
                                    if test_mode {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_MASK_EDIT_CLICKED: {id} {}",
                                            !is_editing_mask
                                        );
                                    }
                                    actions.push(Action::EditLayerMask(id, !is_editing_mask));
                                }

                                let invert = ui.button("Invert");
                                invert.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        "Invert layer mask",
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_INVERT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        invert.rect.left(), invert.rect.top(), invert.rect.width(),
                                        invert.rect.height(), ui.ctx().pixels_per_point(),
                                    );
                                }
                                if invert.clicked() {
                                    actions.push(Action::InvertLayerMask(id));
                                }

                                let clear = ui.button("Clear");
                                clear.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        "Clear layer mask to white",
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_CLEAR_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        clear.rect.left(), clear.rect.top(), clear.rect.width(),
                                        clear.rect.height(), ui.ctx().pixels_per_point(),
                                    );
                                    if clear.hovered() || clear.clicked() {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_MASK_CLEAR_POINTER: hovered={} clicked={} pointer={:?}",
                                            clear.hovered(), clear.clicked(),
                                            ui.ctx().pointer_latest_pos(),
                                        );
                                    }
                                }
                                if clear.clicked() {
                                    actions.push(Action::ClearLayerMask(id));
                                }

                                let remove = ui.button("Remove");
                                remove.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        "Remove layer mask",
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_REMOVE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        remove.rect.left(), remove.rect.top(), remove.rect.width(),
                                        remove.rect.height(), ui.ctx().pixels_per_point(),
                                    );
                                }
                                if remove.clicked() {
                                    actions.push(Action::RemoveLayerMask(id));
                                }
                            });
                            ui.small(if mask_inverted {
                                "Inverted · black reveals"
                            } else {
                                "Normal · black hides"
                            });
                            ui.small("Saved in .rpl · each mask action supports Undo");
                        }
                    },
                );
            });
        if test_mode {
            crate::studio_log!(
                "UI_TEST_LAYER_SETTINGS_HEADER_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                settings.body_returned.is_some(),
                settings.header_response.rect.left(),
                settings.header_response.rect.top(),
                settings.header_response.rect.width(),
                settings.header_response.rect.height(),
                ui.ctx().pixels_per_point(),
            );
        }
        if changed {
            actions.push(Action::Layer(
                id,
                layer.name.clone(),
                layer.visible,
                layer.locked,
                opacity,
                blend,
            ));
        }
        if mask_enabled_changed {
            actions.push(Action::SetLayerMaskEnabled(id, mask_enabled));
        }
    }
}

pub(crate) struct LayerThumbnailContext<'a> {
    pub cache: &'a mut crate::layer_thumbnails::LayerThumbnailCache,
    pub document_epoch: u64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LayerFlyoutOptions {
    pub test_mode: bool,
    pub compact: bool,
    pub inspector_mode: bool,
    pub editing_mask: Option<u64>,
    pub selected_mask_target: Option<u64>,
    pub selected_vector_path: Option<u64>,
}

#[derive(Clone)]
struct InspectorLayerRow {
    id: u64,
    name: String,
    visible: bool,
    locked: bool,
    opacity: u8,
    blend: Blend,
    thumbnail: Option<egui::TextureHandle>,
    mask: Option<(bool, bool, Option<egui::TextureHandle>)>,
    vector_paths: Vec<(u64, bool)>,
}

/// Return the usable layer-row width without treating egui's expanded clip
/// margin as real layout space. `ScrollArea` and resizable `Window` expand
/// their clip rectangles slightly to avoid edge flicker; using that expanded
/// right edge as a requested widget width can make the compact Inspector's
/// auto-sized content wider than its safe viewport after a resize.
fn layer_rows_viewport_width(
    clip_rect: egui::Rect,
    max_rect: egui::Rect,
    row_left: f32,
    stack_viewport_right: f32,
) -> f32 {
    (clip_rect
        .right()
        .min(max_rect.right())
        .min(stack_viewport_right)
        - row_left)
        .max(44.0)
}

fn layer_inspector_contents(
    ui: &mut egui::Ui,
    project: &mut Engine,
    thumbnail_cache: &crate::layer_thumbnails::LayerThumbnailCache,
    actions: &mut Vec<Action>,
    options: LayerFlyoutOptions,
    drag_ui: &mut LayerDragUi<'_>,
) {
    let LayerFlyoutOptions {
        test_mode,
        compact,
        editing_mask,
        selected_mask_target,
        selected_vector_path,
        ..
    } = options;
    let selected_id = project.state().selected;
    let layer_count = project.state().layers.len();
    let selected_index = project
        .state()
        .layers
        .iter()
        .position(|layer| layer.id == selected_id)
        .unwrap_or(0);
    let active = project
        .state()
        .layers
        .iter()
        .find(|layer| layer.id == selected_id)
        .cloned();

    ui.horizontal(|ui| {
        let new = ui.add_sized(
            [ui.available_width().clamp(88.0, 152.0), 44.0],
            egui::Button::new("＋  New layer"),
        );
        new.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "New layer")
        });
        if new.clicked() {
            actions.push(Action::Add);
        }
        if compact && let Some(layer) = active.as_ref() {
            let target = LayerMenuTarget {
                id: layer.id,
                layer_count,
                layer_index: selected_index,
                emit_test_markers: test_mode,
                name: layer.name.clone(),
                visible: layer.visible,
                locked: layer.locked,
                selected: true,
                has_selection: project.state().selection.is_some(),
                opacity: layer.opacity,
                blend: layer.blend,
            };
            ui.scope(|ui| {
                let mut focus_rename = false;
                let button = crate::studio_icons::button(
                    ui,
                    crate::studio_icons::Icon::More,
                    "Selected layer actions",
                    None,
                    false,
                    [44.0, 44.0],
                );
                button.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        "Selected layer actions",
                    )
                });
                let _menu = egui::Popup::menu(&button)
                    .id(egui::Id::new(("inspector-layer-actions", layer.id)))
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| layer_actions_menu(ui, target, actions, &mut focus_rename));
                if test_mode {
                    crate::studio_log!(
                        "UI_TEST_LAYER_MORE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        button.rect.left(),
                        button.rect.top(),
                        button.rect.width(),
                        button.rect.height(),
                        ui.ctx().pixels_per_point(),
                    );
                    crate::studio_log!(
                        "UI_TEST_LAYER_SETTINGS_HEADER_RECT: true {:.1} {:.1} {:.1} {:.1} {:.2}",
                        new.rect.left(),
                        new.rect.top(),
                        new.rect.width(),
                        new.rect.height(),
                        ui.ctx().pixels_per_point(),
                    );
                    if button.clicked() {
                        crate::studio_log!("UI_TEST_LAYER_ACTIONS_OPENED: {}", layer.id);
                    }
                }
                button.on_hover_text("Selected layer actions");
                if focus_rename {
                    ui.ctx().memory_mut(|memory| {
                        memory.request_focus(egui::Id::new(("layer-flyout-name", selected_id)))
                    });
                }
            });
        }
        if !compact {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(format!("{layer_count}"));
            });
        }
    });
    if test_mode {
        crate::studio_log!("UI_TEST_LAYER_COUNT_VISIBLE: {}", !compact);
    }
    ui.separator();

    let rows: Vec<InspectorLayerRow> = project
        .state()
        .layers
        .iter()
        .rev()
        .map(|layer| InspectorLayerRow {
            id: layer.id,
            name: layer.name.clone(),
            visible: layer.visible,
            locked: layer.locked,
            opacity: layer.opacity,
            blend: layer.blend,
            thumbnail: thumbnail_cache.texture(layer.id).cloned(),
            mask: layer.mask.as_ref().map(|mask| {
                (
                    mask.enabled,
                    mask.inverted,
                    thumbnail_cache.mask_texture(layer.id).cloned(),
                )
            }),
            vector_paths: layer
                .vector_paths
                .iter()
                .map(|path| (path.id, path.visible))
                .collect(),
        })
        .collect();

    drag_ui.handles.clear();
    drag_ui.drop_targets.clear();
    // Reserve a stable footer budget before constructing the independently
    // scrollable hierarchy. A short window can show fewer rows, but the active
    // layer, opacity/blend, and current mask action remain reachable.
    let footer_reserve = 220.0;
    let stack_height = (ui.available_height() - footer_reserve).max(56.0);
    let stack_width = ui.available_width().max(44.0);
    let scroll = egui::ScrollArea::vertical()
        .id_salt("studio-inspector-layer-stack")
        .max_height(stack_height)
        .max_width(stack_width)
        .auto_shrink([false, false]);
    // At compact heights the whole tab already scrolls to expose its pinned
    // properties. Avoid nesting a second tiny scroll viewport for the layer
    // rows; use the one outer tab scrollbar there. Roomier compact drawers and
    // desktop docks retain the independent stack scroll and fixed footer.
    let compact_outer_scroll = compact && ui.available_height() < 320.0;
    let mut draw_rows = |ui: &mut egui::Ui, viewport_width: f32| {
        // A vertical ScrollArea normally lets its children request their
        // preferred width. Layer rows contain several fixed-size controls,
        // so a long name could silently widen the entire SidePanel past its
        // viewport constraint. The scrollbar also reduces the visible inner
        // width; use that viewport (rather than the outer scroll-area width)
        // so row actions cannot end up underneath its thumb or gutter.
        let row_left = ui.min_rect().left();
        let viewport_left = ui.available_rect_before_wrap().left();
        let stack_viewport_right = viewport_left + viewport_width;
        let row_viewport_width = layer_rows_viewport_width(
            ui.clip_rect(),
            ui.max_rect(),
            row_left,
            stack_viewport_right,
        );
        ui.set_width(row_viewport_width);
        for (row_index, row_data) in rows.iter().enumerate() {
            let row = row_data.clone();
            let selected = row.id == selected_id;
            let menu_target = LayerMenuTarget {
                id: row.id,
                layer_count,
                layer_index: project
                    .state()
                    .layers
                    .iter()
                    .position(|layer| layer.id == row.id)
                    .unwrap_or(0),
                emit_test_markers: test_mode && row_index == 0,
                name: row.name.clone(),
                visible: row.visible,
                locked: row.locked,
                selected,
                has_selection: project.state().selection.is_some(),
                opacity: row.opacity,
                blend: row.blend,
            };
            let rename_id = egui::Id::new(("layer-flyout-name", row.id));
            crate::ui_tokens::card_frame(ui.visuals(), selected)
                .inner_margin(egui::Margin::same(2))
                .show(ui, |ui| {
                    ui.set_max_width((row_viewport_width - 4.0).max(44.0));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        if compact {
                            // Compact rows use the full layer-name target as
                            // their drag surface. The desktop keeps its
                            // dedicated 44pt grip; compact rows use the saved
                            // Move Up/Down menu actions as the keyboard path.
                        } else {
                            let drag_handle = crate::studio_icons::layer_drag_handle(
                                ui,
                                &row.name,
                                [44.0, 44.0],
                            );
                            drag_ui.handles.push((row.id, drag_handle.rect));
                            if test_mode && row_index == 0 {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_DRAG_HANDLE_RECT: {} {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    row_index,
                                    row.id,
                                    drag_handle.rect.left(),
                                    drag_handle.rect.top(),
                                    drag_handle.rect.width(),
                                    drag_handle.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                        }
                        let raster = layer_thumbnail(
                            ui,
                            row.thumbnail.as_ref(),
                            selected,
                            true,
                            &format!("Raster target for {}", row.name),
                        );
                        if test_mode && row_index == 0 {
                            crate::studio_log!(
                                "UI_TEST_LAYER_THUMBNAIL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                raster.rect.left(), raster.rect.top(), raster.rect.width(),
                                raster.rect.height(), ui.ctx().pixels_per_point(),
                            );
                        }
                        if raster.clicked() {
                            actions.push(Action::SelectRasterTarget(row.id));
                        }
                        if test_mode && row_index == 0 {
                            crate::studio_log!(
                                "UI_TEST_LAYER_RASTER_TARGET_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                raster.rect.left(), raster.rect.top(), raster.rect.width(),
                                raster.rect.height(), ui.ctx().pixels_per_point(),
                            );
                        }
                        let visibility = crate::studio_icons::button(
                            ui,
                            if row.visible {
                                crate::studio_icons::Icon::Eye
                            } else {
                                crate::studio_icons::Icon::EyeOff
                            },
                            "Visible",
                            None,
                            row.visible,
                            [44.0, 44.0],
                        );
                        visibility.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                true,
                                row.visible,
                                "Layer visible",
                            )
                        });
                        if test_mode && row_index == 0 {
                            crate::studio_log!(
                                "UI_TEST_LAYER_VISIBILITY_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                visibility.rect.left(), visibility.rect.top(),
                                visibility.rect.width(), visibility.rect.height(),
                                ui.ctx().pixels_per_point(),
                            );
                        }
                        let visibility_clicked = visibility.clicked();
                        if test_mode {
                            let pointer = ui.ctx().input(|input| {
                                (
                                    input.pointer.hover_pos(),
                                    input.pointer.button_pressed(egui::PointerButton::Primary),
                                    input.pointer.button_released(egui::PointerButton::Primary),
                                )
                            });
                            if visibility.hovered() || pointer.1 || pointer.2 {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_VISIBILITY_POINTER: hovered={} clicked={} rect={:?} pos={:?} pressed={} released={}",
                                    visibility.hovered(),
                                    visibility_clicked,
                                    visibility.rect,
                                    pointer.0,
                                    pointer.1,
                                    pointer.2,
                                );
                            }
                        }
                        if visibility_clicked {
                            if test_mode {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_VISIBILITY_BUTTON_CHANGED: {} {}",
                                    row.id,
                                    !row.visible
                                );
                            }
                            actions.push(Action::Layer(
                                row.id,
                                row.name.clone(),
                                !row.visible,
                                row.locked,
                                row.opacity,
                                row.blend,
                            ));
                        }
                        let locking = crate::studio_icons::button(
                            ui,
                            if row.locked {
                                crate::studio_icons::Icon::Lock
                            } else {
                                crate::studio_icons::Icon::Unlock
                            },
                            "Locked",
                            None,
                            row.locked,
                            [44.0, 44.0],
                        );
                        locking.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                true,
                                row.locked,
                                "Layer locked",
                            )
                        });
                        if test_mode && row_index == 0 {
                            crate::studio_log!(
                                "UI_TEST_LAYER_LOCK_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                locking.rect.left(), locking.rect.top(), locking.rect.width(),
                                locking.rect.height(), ui.ctx().pixels_per_point(),
                            );
                        }
                        if locking.clicked() {
                            if test_mode {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_LOCK_BUTTON_CHANGED: {} {}",
                                    row.id,
                                    !row.locked
                                );
                            }
                            actions.push(Action::Layer(
                                row.id,
                                row.name.clone(),
                                row.visible,
                                !row.locked,
                                row.opacity,
                                row.blend,
                            ));
                        }
                        if !compact {
                            ui.scope(|ui| {
                                let mut focus_rename = false;
                                let button = crate::studio_icons::button(
                                    ui,
                                    crate::studio_icons::Icon::More,
                                    "Layer actions",
                                    None,
                                    false,
                                    [44.0, 44.0],
                                );
                                button.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        format!("Layer actions for {}", row.name),
                                    )
                                });
                                let _menu = egui::Popup::menu(&button)
                                    .id(egui::Id::new(("inspector-layer-actions", row.id)))
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .show(|ui| {
                                        layer_actions_menu(
                                            ui,
                                            menu_target.clone(),
                                            actions,
                                            &mut focus_rename,
                                        )
                                    });
                                if test_mode && row_index == 0 {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MORE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        button.rect.left(), button.rect.top(),
                                        button.rect.width(), button.rect.height(),
                                        ui.ctx().pixels_per_point(),
                                    );
                                    if button.clicked() {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_ACTIONS_OPENED: {}",
                                            row.id
                                        );
                                    }
                                }
                                button.on_hover_text("Layer actions");
                                if focus_rename {
                                    ui.ctx().memory_mut(|memory| memory.request_focus(rename_id));
                                }
                            });
                        }
                        let name_width = if compact {
                            ui.available_width().max(44.0)
                        } else {
                            // Desktop rows reserve five 44pt controls plus
                            // their inter-control spacing. Clamp the name to
                            // what actually fits instead of allowing long
                            // names to grow the parent dock off-screen.
                            (row_viewport_width - 4.0 - 5.0 * 44.0 - 5.0 * 2.0)
                                .max(44.0)
                                .min(ui.available_width().max(44.0))
                        };
                        let label = ui.add_sized(
                            [name_width, 44.0],
                            egui::Button::selectable(
                                selected,
                                crate::ui_tokens::type_text(
                                    compact_layer_label(&row.name, name_width),
                                    crate::ui_tokens::TypeRole::LayerName,
                                    ui.visuals().text_color(),
                                ),
                            )
                            .truncate(),
                        );
                        label.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::RadioButton,
                                ui.is_enabled(),
                                selected,
                                format!("Raster layer {}", row.name),
                            )
                        });
                        if label.clicked() {
                            actions.push(Action::SelectRasterTarget(row.id));
                        }
                        if test_mode && row_index == 0 {
                            crate::studio_log!(
                                "UI_TEST_LAYER_NAME_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                label.rect.left(), label.rect.top(), label.rect.width(),
                                label.rect.height(), ui.ctx().pixels_per_point(),
                            );
                        }
                        if compact {
                            drag_ui.handles.push((row.id, label.rect));
                            if test_mode && row_index == 0 {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_ROW_DRAG_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    label.rect.left(),
                                    label.rect.top(),
                                    label.rect.width(),
                                    label.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                        }
                        let label = label.on_hover_text(row.name.clone());
                        let context_menu = label.context_menu(|ui| {
                            let mut focus_rename = false;
                            layer_actions_menu(ui, menu_target.clone(), actions, &mut focus_rename);
                            if focus_rename {
                                ui.ctx().memory_mut(|memory| memory.request_focus(rename_id));
                            }
                        });
                        if test_mode && row_index == 0 && context_menu.is_some() {
                            crate::studio_log!("UI_TEST_LAYER_NATIVE_CONTEXT_OPENED");
                        }
                    });
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_FRONT_ROW_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            row.id,
                            ui.min_rect().left(),
                            ui.min_rect().top(),
                            ui.min_rect().width(),
                            ui.min_rect().height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    if test_mode {
                        crate::studio_log!(
                            "UI_TEST_LAYER_ROW_RECT: {} {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            row_index,
                            row.id,
                            ui.min_rect().left(),
                            ui.min_rect().top(),
                            ui.min_rect().width(),
                            ui.min_rect().height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    drag_ui.drop_targets.push((row.id, ui.min_rect()));

                    if !row.vector_paths.is_empty() {
                        for (path_id, path_visible) in &row.vector_paths {
                            ui.horizontal(|ui| {
                                ui.add_space(18.0);
                                let visibility = crate::studio_icons::button(
                                    ui,
                                    if *path_visible {
                                        crate::studio_icons::Icon::Eye
                                    } else {
                                        crate::studio_icons::Icon::EyeOff
                                    },
                                    "Vector path visible",
                                    None,
                                    *path_visible,
                                    [44.0, 44.0],
                                );
                                visibility.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::Checkbox,
                                        ui.is_enabled(),
                                        *path_visible,
                                        format!("Vector path {path_id} visible"),
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_VECTOR_PATH_VISIBILITY_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        path_id, visibility.rect.left(), visibility.rect.top(),
                                        visibility.rect.width(), visibility.rect.height(),
                                        ui.ctx().pixels_per_point(),
                                    );
                                }
                                if visibility.clicked() {
                                    actions.push(Action::SetVectorPathVisibility(
                                        *path_id,
                                        !*path_visible,
                                    ));
                                }
                                let is_selected = selected_vector_path == Some(*path_id);
                                let label = ui.add_sized(
                                    [ui.available_width().max(1.0), 44.0],
                                    egui::Button::selectable(
                                        is_selected,
                                        format!("Vector path {path_id}"),
                                    ),
                                );
                                label.widget_info(|| {
                                    egui::WidgetInfo::selected(
                                        egui::WidgetType::RadioButton,
                                        ui.is_enabled(),
                                        is_selected,
                                        format!("Vector path {path_id}"),
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_VECTOR_PATH_ROW_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        path_id, label.rect.left(), label.rect.top(),
                                        label.rect.width(), label.rect.height(),
                                        ui.ctx().pixels_per_point(),
                                    );
                                }
                                if label.clicked() {
                                    actions.push(Action::SelectVectorPath(*path_id));
                                }
                            });
                        }
                    }

                    if let Some((enabled, inverted, mask_texture)) = row.mask.as_ref() {
                        ui.horizontal(|ui| {
                            ui.add_space(18.0);
                            let target_selected = selected_mask_target == Some(row.id);
                            let mask_thumb = mask_thumbnail_target(
                                ui,
                                mask_texture.as_ref(),
                                target_selected,
                                &format!("Layer mask for {}", row.name),
                            );
                            if mask_thumb.clicked() {
                                actions.push(Action::SelectMaskTarget(row.id));
                            }
                            if test_mode {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_MASK_TARGET_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    mask_thumb.rect.left(), mask_thumb.rect.top(),
                                    mask_thumb.rect.width(), mask_thumb.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                            let is_editing = editing_mask == Some(row.id);
                            let active_text = if is_editing {
                                "Editing mask"
                            } else if !enabled {
                                "Mask · disabled"
                            } else if *inverted {
                                "Mask · inverted"
                            } else {
                                "Mask"
                            };
                            // `available_width` is measured after the mask
                            // thumbnail, but the horizontal layout still adds
                            // a gap before the status label and between both
                            // action buttons. Reserve all three gaps so the
                            // final More target stays inside narrow Inspectors.
                            let reserved_controls = 44.0 * 2.0
                                + ui.spacing().item_spacing.x * 3.0;
                            let status_width = (ui.available_width() - reserved_controls).max(1.0);
                            let status = ui.add_sized(
                                [status_width, 44.0],
                                egui::Label::new(active_text),
                            );
                            status.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Label,
                                    true,
                                    format!("Layer mask for {}", row.name),
                                )
                            });
                            let edit = ui.add_sized(
                                [44.0, 44.0],
                                egui::Button::new(if is_editing { "Stop" } else { "Edit" }),
                            );
                            edit.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    if is_editing {
                                        "Stop editing layer mask"
                                    } else {
                                        "Edit layer mask with brush"
                                    },
                                )
                            });
                            if test_mode {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_MASK_EDIT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    edit.rect.left(), edit.rect.top(), edit.rect.width(),
                                    edit.rect.height(), ui.ctx().pixels_per_point(),
                                );
                            }
                            if edit.clicked() {
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_EDIT_CLICKED: {} {}",
                                        row.id,
                                        !is_editing
                                    );
                                }
                                actions.push(Action::EditLayerMask(row.id, !is_editing));
                            }
                            ui.scope(|ui| {
                                let button = crate::studio_icons::button(
                                    ui,
                                    crate::studio_icons::Icon::More,
                                    &format!("Mask actions for {}", row.name),
                                    None,
                                    false,
                                    [44.0, 44.0],
                                );
                                let _menu = egui::Popup::menu(&button)
                                    .id(egui::Id::new(("inspector-mask-actions", row.id)))
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                                    .show(|ui| {
                                    let mut enabled = *enabled;
                                    let enabled_control = ui.add_sized(
                                        [ui.available_width(), 44.0],
                                        egui::Checkbox::new(&mut enabled, "Enable mask"),
                                    );
                                    enabled_control.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::WidgetType::Checkbox,
                                            ui.is_enabled(),
                                            enabled,
                                            format!("Layer mask for {} enabled", row.name),
                                        )
                                    });
                                    if test_mode {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_MASK_ENABLED_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            enabled_control.rect.left(), enabled_control.rect.top(),
                                            enabled_control.rect.width(), enabled_control.rect.height(),
                                            ui.ctx().pixels_per_point(),
                                        );
                                    }
                                    if enabled_control.changed() {
                                        actions.push(Action::SetLayerMaskEnabled(row.id, enabled));
                                        ui.close();
                                    }
                                    let invert = ui.add_sized(
                                        [ui.available_width(), 44.0],
                                        egui::Button::new("Invert mask"),
                                    );
                                    if test_mode {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_MASK_INVERT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            invert.rect.left(), invert.rect.top(), invert.rect.width(),
                                            invert.rect.height(), ui.ctx().pixels_per_point(),
                                        );
                                    }
                                    if invert.clicked() {
                                        actions.push(Action::InvertLayerMask(row.id));
                                        ui.close();
                                    }
                                    let clear = ui.add_sized(
                                        [ui.available_width(), 44.0],
                                        egui::Button::new("Clear mask to white"),
                                    );
                                    if test_mode {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_MASK_CLEAR_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            clear.rect.left(), clear.rect.top(), clear.rect.width(),
                                            clear.rect.height(), ui.ctx().pixels_per_point(),
                                        );
                                    }
                                    if clear.clicked() {
                                        actions.push(Action::ClearLayerMask(row.id));
                                        ui.close();
                                    }
                                    let remove = ui.add_sized(
                                        [ui.available_width(), 44.0],
                                        egui::Button::new("Remove mask"),
                                    );
                                    if test_mode {
                                        crate::studio_log!(
                                            "UI_TEST_LAYER_MASK_REMOVE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            remove.rect.left(), remove.rect.top(), remove.rect.width(),
                                            remove.rect.height(), ui.ctx().pixels_per_point(),
                                        );
                                    }
                                    if remove.clicked() {
                                        actions.push(Action::RemoveLayerMask(row.id));
                                        ui.close();
                                    }
                                });
                                button.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        format!("Mask actions for {}", row.name),
                                    )
                                });
                                if test_mode {
                                    crate::studio_log!(
                                        "UI_TEST_LAYER_MASK_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        button.rect.left(), button.rect.top(),
                                        button.rect.width(), button.rect.height(),
                                        ui.ctx().pixels_per_point(),
                                    );
                                    if button.clicked() {
                                        crate::studio_log!("UI_TEST_LAYER_MASK_MENU_OPENED: {}", row.id);
                                    }
                                }
                                button.on_hover_text(format!("Mask actions for {}", row.name));
                            });
                        });
                    }
                });
        }
    };
    let stack_viewport = if compact_outer_scroll {
        let viewport = ui.available_rect_before_wrap();
        draw_rows(ui, viewport.width());
        viewport
    } else {
        scroll
            .show_viewport(ui, |ui, viewport| draw_rows(ui, viewport.width()))
            .inner_rect
    };
    if test_mode {
        crate::studio_log!(
            "UI_TEST_LAYER_STACK_VIEWPORT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            stack_viewport.left(),
            stack_viewport.top(),
            stack_viewport.width(),
            stack_viewport.height(),
            ui.ctx().pixels_per_point(),
        );
        crate::studio_log!(
            "UI_TEST_LAYERS_SCROLL_CLIP_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            stack_viewport.left(),
            stack_viewport.top(),
            stack_viewport.right(),
            stack_viewport.bottom(),
            ui.ctx().pixels_per_point(),
        );
    }

    ui.separator();
    if let Some(layer) = active.as_ref() {
        selected_layer_inspector_footer(
            ui,
            layer,
            actions,
            editing_mask,
            selected_mask_target,
            test_mode,
        );
    }
}

fn selected_layer_inspector_footer(
    ui: &mut egui::Ui,
    layer: &paint_document::Layer,
    actions: &mut Vec<Action>,
    editing_mask: Option<u64>,
    selected_mask_target: Option<u64>,
    test_mode: bool,
) {
    let id = layer.id;
    let mut name = layer.name.clone();
    let header = ui.horizontal(|ui| {
        ui.strong("Selected layer");
        let rename = ui.add_sized(
            [ui.available_width(), 44.0],
            egui::TextEdit::singleline(&mut name)
                .id(egui::Id::new(("layer-flyout-name", id)))
                .char_limit(64)
                .hint_text("Selected layer name"),
        );
        rename.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::TextEdit,
                ui.is_enabled(),
                "Selected raster layer name",
            )
        });
        rename.on_hover_text(format!("Rename {}", layer.name))
    });
    if test_mode {
        crate::studio_log!(
            "UI_TEST_LAYER_SETTINGS_HEADER_RECT: true {:.1} {:.1} {:.1} {:.1} {:.2}",
            header.response.rect.left(),
            header.response.rect.top(),
            header.response.rect.width(),
            header.response.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if header.inner.changed() {
        actions.push(Action::Layer(
            id,
            name,
            layer.visible,
            layer.locked,
            layer.opacity,
            layer.blend,
        ));
    }
    let mut percent = f32::from(layer.opacity) * (100.0 / 255.0);
    let slider_row = ui.horizontal(|ui| {
        ui.label("Opacity");
        let slider_width = (ui.available_width() - 52.0).max(44.0);
        let slider = ui.add_sized(
            [slider_width, 44.0],
            egui::Slider::new(&mut percent, 0.0..=100.0).show_value(false),
        );
        ui.weak(format!("{percent:.0}%"));
        slider
    });
    let slider = slider_row.inner;
    slider.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Slider,
            ui.is_enabled(),
            format!("Layer opacity, {percent:.0}%"),
        )
    });
    if test_mode {
        crate::studio_log!(
            "UI_TEST_LAYER_OPACITY_SLIDER_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            slider.rect.left(),
            slider.rect.top(),
            slider.rect.width(),
            slider.rect.height(),
            ui.ctx().pixels_per_point(),
        );
        let pointer = ui.ctx().input(|input| {
            (
                input.pointer.hover_pos(),
                input.pointer.button_pressed(egui::PointerButton::Primary),
                input.pointer.button_released(egui::PointerButton::Primary),
                input.pointer.primary_down(),
            )
        });
        if slider.hovered() || pointer.1 || pointer.2 {
            crate::studio_log!(
                "UI_TEST_LAYER_OPACITY_POINTER: hovered={} changed={} value={percent:.3} pos={:?} pressed={} released={} down={}",
                slider.hovered(),
                slider.changed(),
                pointer.0,
                pointer.1,
                pointer.2,
                pointer.3,
            );
        }
    }
    let opacity = if slider.changed() {
        (percent * 2.55).round() as u8
    } else {
        layer.opacity
    };
    let mut blend = layer.blend;
    let blend_control = ui.horizontal(|ui| {
        ui.label("Blend mode");
        ui.scope(|ui| {
            ui.spacing_mut().interact_size = egui::vec2(44.0, 44.0);
            egui::ComboBox::from_id_salt(("inspector-layer-blend", id))
                .selected_text(format!("{:?}", blend))
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                for mode in [
                    Blend::Normal,
                    Blend::Multiply,
                    Blend::Screen,
                    Blend::Overlay,
                ] {
                    let option = ui.selectable_value(&mut blend, mode, format!("{mode:?}"));
                    if test_mode {
                        crate::studio_log!(
                            "UI_TEST_LAYER_BLEND_OPTION_RECT: {mode:?} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            option.rect.left(), option.rect.top(), option.rect.width(),
                            option.rect.height(), ui.ctx().pixels_per_point(),
                        );
                    }
                }
                })
        })
    });
    if test_mode {
        crate::studio_log!(
            "UI_TEST_LAYER_BLEND_COMBO_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            blend_control.response.rect.left(),
            blend_control.response.rect.top(),
            blend_control.response.rect.width(),
            blend_control.response.rect.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    if slider.changed() || blend != layer.blend {
        actions.push(Action::Layer(
            id,
            layer.name.clone(),
            layer.visible,
            layer.locked,
            opacity,
            blend,
        ));
    }

    if editing_mask == Some(id) {
        let stop = ui.add_sized(
            [ui.available_width(), 44.0],
            egui::Button::new("Stop editing mask"),
        );
        stop.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                "Stop editing layer mask",
            )
        });
        if test_mode {
            crate::studio_log!(
                "UI_TEST_LAYER_MASK_STOP_FOOTER_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                stop.rect.left(),
                stop.rect.top(),
                stop.rect.width(),
                stop.rect.height(),
                ui.ctx().pixels_per_point(),
            );
        }
        if stop.clicked() {
            actions.push(Action::EditLayerMask(id, false));
        }
    } else if selected_mask_target == Some(id) && layer.mask.is_some() {
        let edit = ui.add_sized(
            [ui.available_width(), 44.0],
            egui::Button::new("Edit selected mask"),
        );
        edit.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                "Edit selected layer mask",
            )
        });
        if edit.clicked() {
            actions.push(Action::EditLayerMask(id, true));
        }
    } else if layer.mask.is_none() {
        let add = ui.add_sized(
            [ui.available_width(), 44.0],
            egui::Button::new("＋  Add white mask"),
        );
        add.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                "Add white layer mask",
            )
        });
        if test_mode {
            crate::studio_log!(
                "UI_TEST_LAYER_MASK_ADD_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                add.rect.left(),
                add.rect.top(),
                add.rect.width(),
                add.rect.height(),
                ui.ctx().pixels_per_point(),
            );
        }
        if add.clicked() {
            actions.push(Action::AddLayerMask(id));
        }
    }
}

fn mask_thumbnail_target(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    selected: bool,
    accessible_name: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::click());
    ui.painter()
        .rect_filled(rect, 3.0, ui.visuals().extreme_bg_color);
    if let Some(texture) = texture {
        ui.painter().image(
            texture.id(),
            rect.shrink(2.0),
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
    let stroke = if selected || response.has_focus() {
        ui.visuals().selection.stroke
    } else {
        ui.visuals().widgets.noninteractive.bg_stroke
    };
    ui.painter()
        .rect_stroke(rect, 3.0, stroke, egui::StrokeKind::Inside);
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            selected,
            accessible_name,
        )
    });
    response.on_hover_text(accessible_name)
}

pub(crate) fn layer_flyout_contents(
    ui: &mut egui::Ui,
    project: &mut Engine,
    thumbnail_context: &mut LayerThumbnailContext<'_>,
    actions: &mut Vec<Action>,
    options: LayerFlyoutOptions,
    drag_ui: &mut LayerDragUi<'_>,
) {
    let LayerFlyoutOptions {
        test_mode,
        compact,
        inspector_mode,
        editing_mask,
        ..
    } = options;
    let compact = compact || inspector_mode;
    if test_mode {
        let clip = ui.clip_rect();
        crate::studio_log!(
            "UI_TEST_LAYERS_SCROLL_CLIP_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            clip.left(),
            clip.top(),
            clip.width(),
            clip.height(),
            ui.ctx().pixels_per_point(),
        );
    }
    drag_ui.handles.clear();
    drag_ui.drop_targets.clear();
    let thumbnail_updates =
        thumbnail_context
            .cache
            .refresh(ui.ctx(), thumbnail_context.document_epoch, project);
    if test_mode {
        for update in thumbnail_updates {
            crate::studio_log!(
                "UI_TEST_LAYER_THUMBNAIL_UPDATED: {} {:016x} {} {}",
                update.layer_id,
                update.fingerprint,
                update.covered_pixels,
                update.colored_pixels
            );
        }
    }
    if inspector_mode {
        layer_inspector_contents(
            ui,
            project,
            thumbnail_context.cache,
            actions,
            options,
            drag_ui,
        );
        return;
    }
    let selected = project.state().selected;
    let selected_index = project
        .state()
        .layers
        .iter()
        .position(|layer| layer.id == selected)
        .unwrap_or(0);
    let layer_count = project.state().layers.len();
    let layers: Vec<_> = project
        .state()
        .layers
        .iter()
        .rev()
        .map(|layer| {
            (
                layer.id,
                layer.name.clone(),
                layer.visible,
                layer.locked,
                thumbnail_context.cache.texture(layer.id).cloned(),
            )
        })
        .collect();
    let mut layer_actions = |ui: &mut egui::Ui| {
        let new = ui
            .button(if compact { "+" } else { "New" })
            .on_hover_text("New layer");
        new.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "New layer")
        });
        if new.clicked() {
            actions.push(Action::Add);
        }
        let duplicate = ui
            .button(if compact { "Copy" } else { "Duplicate" })
            .on_hover_text("Duplicate selected layer");
        duplicate.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                "Duplicate selected layer",
            )
        });
        if duplicate.clicked() {
            actions.push(Action::Duplicate);
        }
        let delete = ui
            .add_enabled(
                layers.len() > 1,
                egui::Button::new(if compact { "Del" } else { "Delete" }),
            )
            .on_hover_text("Delete selected layer");
        delete.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                "Delete selected layer",
            )
        });
        if delete.clicked() {
            actions.push(Action::Delete);
        }
        let clear = ui
            .button("Clear")
            .on_hover_text("Clear the selected layer; Undo restores its pixels");
        clear.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                ui.is_enabled(),
                "Clear selected layer",
            )
        });
        if clear.clicked() {
            actions.push(Action::Clear);
        }
    };
    if inspector_mode {
        let show_layer_count = ui.available_width() >= 300.0;
        if test_mode {
            crate::studio_log!("UI_TEST_LAYER_COUNT_VISIBLE: {show_layer_count}");
        }
        // The Inspector is intentionally allowed to narrow far enough to
        // retain a usable canvas strip at 640 px. At that width, the full
        // "New layer" and "Layer actions" buttons no longer fit side by side;
        // wrapping them keeps their real controls accessible without letting
        // the egui Window silently grow beyond its bounded compact width.
        ui.horizontal_wrapped(|ui| {
            let new = ui.add_sized(
                [ui.available_width().min(120.0), 44.0],
                egui::Button::new("＋  New layer"),
            );
            new.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "New layer")
            });
            if new.clicked() {
                actions.push(Action::Add);
            }
            let active = project
                .state()
                .layers
                .iter()
                .find(|layer| layer.id == selected);
            let target = active.map(|layer| LayerMenuTarget {
                id: layer.id,
                layer_count,
                layer_index: selected_index,
                emit_test_markers: false,
                name: layer.name.clone(),
                visible: layer.visible,
                locked: layer.locked,
                selected: true,
                has_selection: project.state().selection.is_some(),
                opacity: layer.opacity,
                blend: layer.blend,
            });
            if let Some(target) = target {
                let mut focus_rename = false;
                let menu = ui.menu_button("Layer actions", |ui| {
                    layer_actions_menu(ui, target, actions, &mut focus_rename);
                });
                menu.response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        ui.is_enabled(),
                        "Selected layer actions",
                    )
                });
                if focus_rename {
                    ui.ctx().memory_mut(|memory| {
                        memory.request_focus(egui::Id::new(("layer-flyout-name", selected)))
                    });
                }
            }
            if show_layer_count {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak(format!("{layer_count} layers"));
                });
            }
        });
        ui.separator();
    } else {
        // Compact labels keep the common actions on one row in the legacy
        // detached panel; the Inspector uses a single contextual menu above.
        ui.horizontal(&mut layer_actions);
    }
    if !compact && !inspector_mode {
        ui.horizontal(|ui| {
            ui.label("Order");
            if ui
                .add_enabled(selected_index + 1 < layer_count, egui::Button::new("Raise"))
                .on_hover_text("Move the selected layer toward the front")
                .clicked()
            {
                actions.push(Action::Move(1));
            }
            if ui
                .add_enabled(selected_index > 0, egui::Button::new("Lower"))
                .on_hover_text("Move the selected layer toward the back")
                .clicked()
            {
                actions.push(Action::Move(-1));
            }
        });
        ui.separator();
        ui.small("Frontmost layer appears first.");
    } else {
        ui.separator();
    }
    if !compact && !inspector_mode {
        selected_layer_settings(ui, project, actions, test_mode, editing_mask);
        ui.separator();
    }
    let draw_layer_rows = |ui: &mut egui::Ui| {
        for (row_index, (id, mut name, mut visible, mut locked, thumbnail)) in
            layers.into_iter().enumerate()
        {
            crate::ui_tokens::card_frame(ui.visuals(), id == selected)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    let layer_index = project
                        .state()
                        .layers
                        .iter()
                        .position(|layer| layer.id == id)
                        .unwrap_or(0);
                    let (opacity, blend) = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == id)
                        .map(|layer| (layer.opacity, layer.blend))
                        .unwrap_or((255, Blend::Normal));
                    let menu_target = LayerMenuTarget {
                        id,
                        layer_count,
                        layer_index,
                        emit_test_markers: test_mode && row_index == 0,
                        name: name.clone(),
                        visible,
                        locked,
                        selected: id == selected,
                        has_selection: project.state().selection.is_some(),
                        opacity,
                        blend,
                    };
                    let rename_id = egui::Id::new(("layer-flyout-name", id));
                    let mut focus_rename = false;
                    let row = ui.horizontal(|ui| {
                    let drag_handle = crate::studio_icons::layer_drag_handle(
                        ui,
                        &name,
                        if compact { [20.0, 44.0] } else { [36.0, 44.0] },
                    );
                    drag_ui.handles.push((id, drag_handle.rect));
                    if test_mode {
                        crate::studio_log!(
                            "UI_TEST_LAYER_DRAG_HANDLE_RECT: {} {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            row_index,
                            id,
                            drag_handle.rect.left(),
                            drag_handle.rect.top(),
                            drag_handle.rect.width(),
                            drag_handle.rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    let thumbnail_rect = layer_thumbnail(
                        ui,
                        thumbnail.as_ref(),
                        id == selected,
                        compact,
                        &format!("Raster target for {name}"),
                    )
                    .rect;
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_THUMBNAIL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            thumbnail_rect.left(),
                            thumbnail_rect.top(),
                            thumbnail_rect.width(),
                            thumbnail_rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    let more = if compact {
                        egui::containers::menu::MenuButton::new("⋯")
                            .config(
                                egui::containers::menu::MenuConfig::new()
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                            )
                            .ui(ui, |ui| {
                                layer_actions_menu(
                                    ui,
                                    menu_target.clone(),
                                    actions,
                                    &mut focus_rename,
                                );
                            })
                            .0
                    } else {
                        ui.menu_button("Actions", |ui| {
                            layer_actions_menu(ui, menu_target.clone(), actions, &mut focus_rename);
                        })
                        .response
                    };
                    let more = more.on_hover_text("Layer actions");
                    more.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::Button,
                            ui.is_enabled(),
                            "Layer actions",
                        )
                    });
                    if test_mode && row_index == 0 && more.clicked() {
                        crate::studio_log!("UI_TEST_LAYER_ACTIONS_OPENED: {id}");
                    }
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_MORE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            more.rect.left(),
                            more.rect.top(),
                            more.rect.width(),
                            more.rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    let label = ui.selectable_label(
                        id == selected,
                        crate::ui_tokens::type_text(
                            name.clone(),
                            crate::ui_tokens::TypeRole::LayerName,
                            ui.visuals().text_color(),
                        ),
                    );
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_NAME_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            label.rect.left(),
                            label.rect.top(),
                            label.rect.width(),
                            label.rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    if label.clicked() {
                        if test_mode {
                            crate::studio_log!("UI_TEST_LAYER_SELECTED: {id}");
                        }
                        actions.push(Action::Select(id));
                    }
                    label
                });
                    if test_mode {
                        crate::studio_log!(
                            "UI_TEST_LAYER_ROW_RECT: {} {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            row_index,
                            id,
                            row.response.rect.left(),
                            row.response.rect.top(),
                            row.response.rect.width(),
                            row.response.rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_FRONT_ROW_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            id,
                            row.response.rect.left(),
                            row.response.rect.top(),
                            row.response.rect.width(),
                            row.response.rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    drag_ui.drop_targets.push((id, row.response.rect));
                    if drag_ui.source.is_some()
                        && drag_ui.target == Some(id)
                        && ui
                            .ctx()
                            .pointer_interact_pos()
                            .is_some_and(|pointer| row.response.rect.contains(pointer))
                    {
                        ui.painter().rect_stroke(
                            row.response.rect.shrink(1.0),
                            7.0,
                            ui.visuals().selection.stroke,
                            egui::StrokeKind::Inside,
                        );
                    }
                    let context_menu = row.inner.context_menu(|ui| {
                        layer_actions_menu(ui, menu_target.clone(), actions, &mut focus_rename);
                    });
                    if test_mode && row_index == 0 && context_menu.is_some() {
                        crate::studio_log!("UI_TEST_LAYER_NATIVE_CONTEXT_OPENED");
                    }
                    if focus_rename {
                        ui.ctx()
                            .memory_mut(|memory| memory.request_focus(rename_id));
                    }
                    let mut layer_state_changed = false;
                    ui.horizontal(|ui| {
                    let visibility = if compact {
                        let response = crate::studio_icons::button(
                            ui,
                            if visible {
                                crate::studio_icons::Icon::Eye
                            } else {
                                crate::studio_icons::Icon::EyeOff
                            },
                            "Visible",
                            None,
                            visible,
                            [32.0, 32.0],
                        );
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                true,
                                visible,
                                "Visible",
                            )
                        });
                        let response = response.on_hover_text(if visible {
                            "Visible — activate to hide this layer"
                        } else {
                            "Hidden — activate to show this layer"
                        });
                        let changed = response.clicked();
                        if changed {
                            visible = !visible;
                        }
                        (changed, response.rect)
                    } else {
                        let response = ui.checkbox(&mut visible, "Visible");
                        (response.changed(), response.rect)
                    };
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_VISIBILITY_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            visibility.1.left(),
                            visibility.1.top(),
                            visibility.1.width(),
                            visibility.1.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    if visibility.0 {
                        layer_state_changed = true;
                        if test_mode {
                            crate::studio_log!(
                                "UI_TEST_LAYER_VISIBILITY_BUTTON_CHANGED: {id} {visible}"
                            );
                        }
                    }
                    let locking = if compact {
                        let response = crate::studio_icons::button(
                            ui,
                            if locked {
                                crate::studio_icons::Icon::Lock
                            } else {
                                crate::studio_icons::Icon::Unlock
                            },
                            "Locked",
                            None,
                            locked,
                            [32.0, 32.0],
                        );
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::Checkbox,
                                true,
                                locked,
                                "Locked",
                            )
                        });
                        let response = response.on_hover_text(if locked {
                            "Locked — activate to unlock this layer"
                        } else {
                            "Unlocked — activate to lock this layer"
                        });
                        let changed = response.clicked();
                        if changed {
                            locked = !locked;
                        }
                        (changed, response.rect)
                    } else {
                        let response = ui.checkbox(&mut locked, "Locked");
                        (response.changed(), response.rect)
                    };
                    if test_mode && row_index == 0 {
                        crate::studio_log!(
                            "UI_TEST_LAYER_LOCK_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            locking.1.left(),
                            locking.1.top(),
                            locking.1.width(),
                            locking.1.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    if locking.0 {
                        layer_state_changed = true;
                        if test_mode {
                            crate::studio_log!("UI_TEST_LAYER_LOCK_BUTTON_CHANGED: {id} {locked}");
                        }
                    }
                });
                    if layer_state_changed
                        && let Some(layer) = project.state().layers.iter().find(|l| l.id == id)
                    {
                        actions.push(Action::Layer(
                            id,
                            layer.name.clone(),
                            visible,
                            locked,
                            layer.opacity,
                            layer.blend,
                        ));
                    }
                    if id == selected && !compact {
                        let selected_layer =
                            project.state().layers.iter().find(|layer| layer.id == id);
                        let changed = ui
                            .add(
                                egui::TextEdit::singleline(&mut name)
                                    .id(rename_id)
                                    .char_limit(64)
                                    .hint_text("Layer name"),
                            )
                            .changed();
                        if changed && let Some(layer) = selected_layer {
                            actions.push(Action::Layer(
                                id,
                                name.clone(),
                                visible,
                                locked,
                                layer.opacity,
                                layer.blend,
                            ));
                        }
                    }
                });
        }
    };
    if inspector_mode {
        // The unified Inspector already owns a vertical ScrollArea for its
        // selected tab. A second scroll area around only the layer rows traps
        // wheel input over the stack and can leave the selected-layer mask
        // actions permanently below the visible Inspector viewport. Keep the
        // complete Layers workflow in that single tab scroll area so wheel,
        // touch, and keyboard users can all reach the mask controls.
        draw_layer_rows(ui);
        ui.separator();
        ui.strong("Selected layer");
        selected_layer_settings(ui, project, actions, test_mode, editing_mask);
    } else {
        draw_layer_rows(ui);
    }
    if compact && !inspector_mode {
        selected_layer_settings(ui, project, actions, test_mode, editing_mask);
    }
}

fn layer_thumbnail(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    selected: bool,
    compact: bool,
    accessible_name: &str,
) -> egui::Response {
    let bounds = if compact {
        egui::vec2(44.0, 44.0)
    } else {
        egui::vec2(64.0, 44.0)
    };
    let (rect, response) = ui.allocate_exact_size(bounds, egui::Sense::click());
    let painter = ui.painter();
    let checker_columns = 8;
    let checker_rows = 6;
    let cell = egui::vec2(
        rect.width() / checker_columns as f32,
        rect.height() / checker_rows as f32,
    );
    for row in 0..checker_rows {
        for column in 0..checker_columns {
            let checker = if (row + column) % 2 == 0 {
                ui.visuals().extreme_bg_color
            } else {
                ui.visuals().faint_bg_color
            };
            let cell_rect = egui::Rect::from_min_size(
                rect.min + egui::vec2(column as f32 * cell.x, row as f32 * cell.y),
                cell,
            );
            painter.rect_filled(cell_rect, 0.0, checker);
        }
    }
    if let Some(texture) = texture {
        let image_size = texture.size_vec2();
        let scale = (bounds.x / image_size.x).min(bounds.y / image_size.y);
        let image_rect = egui::Rect::from_center_size(rect.center(), image_size * scale);
        painter.image(
            texture.id(),
            image_rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
    painter.rect_stroke(
        rect,
        4.0,
        if selected || response.has_focus() {
            ui.visuals().selection.stroke
        } else {
            ui.visuals().widgets.inactive.bg_stroke
        },
        egui::StrokeKind::Inside,
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            selected,
            accessible_name,
        )
    });
    response.on_hover_text(accessible_name)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EditTool {
    Brush,
    Smudge,
    ColorMix,
    Fill,
    Rectangle,
    Ellipse,
    Lasso,
    Eyedropper,
    ShapeLine,
    ShapeRectangle,
    ShapeEllipse,
    QuickShape,
    VectorPath,
    Gradient,
}

fn stroke_mode_for_tool(
    tool: EditTool,
    color_mix_strength: f64,
    editing_mask: bool,
) -> paint_document::StrokeMode {
    if editing_mask && tool == EditTool::Brush {
        return paint_document::StrokeMode::MaskPaint;
    }
    match tool {
        EditTool::Smudge => paint_document::StrokeMode::Smudge,
        EditTool::ColorMix => paint_document::StrokeMode::ColorMix {
            strength: color_mix_strength,
        },
        _ => paint_document::StrokeMode::Paint,
    }
}

/// Render one section of the unified Inspector as a named radio control.
/// Keeping the selected-state semantics here makes the pointer, keyboard,
/// touch, and AccessKit behavior identical for every workspace destination.
pub(crate) fn inspector_tab_button_named(
    ui: &mut egui::Ui,
    selected_tab: &mut crate::workspace::InspectorTab,
    tab: crate::workspace::InspectorTab,
    accessible_name: &str,
    visible_label: &str,
    width: f32,
) -> (egui::Response, bool) {
    let response = ui.add_sized(
        [width, 44.0],
        egui::Button::selectable(*selected_tab == tab, visible_label),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            *selected_tab == tab,
            accessible_name,
        )
    });
    let changed = response.clicked() && *selected_tab != tab;
    if changed {
        *selected_tab = tab;
    }
    (response, changed)
}

pub(crate) fn symmetry_panel_contents(
    ui: &mut egui::Ui,
    symmetry: &mut paint_document::Symmetry,
    origin_armed: &mut bool,
    test_markers: bool,
) -> bool {
    let before = *symmetry;
    ui.label("Mirrored strokes are one editable transaction.");
    ui.horizontal_wrapped(|ui| {
        for (mode, label) in [
            (paint_document::SymmetryMode::Off, "Off"),
            (paint_document::SymmetryMode::Vertical, "Vertical"),
            (paint_document::SymmetryMode::Horizontal, "Horizontal"),
            (
                paint_document::SymmetryMode::VerticalAndHorizontal,
                "Both axes",
            ),
            (paint_document::SymmetryMode::Radial, "Radial"),
        ] {
            let response = ui.selectable_value(&mut symmetry.mode, mode, label);
            if test_markers {
                crate::studio_log!(
                    "UI_TEST_SYMMETRY_MODE_RECT: {label} {:.1} {:.1} {:.1} {:.1} {:.2}",
                    response.rect.left(),
                    response.rect.top(),
                    response.rect.width(),
                    response.rect.height(),
                    ui.ctx().pixels_per_point()
                );
            }
        }
    });
    if symmetry.mode == paint_document::SymmetryMode::Radial {
        ui.add(egui::Slider::new(&mut symmetry.axes, 2..=16).text("Radial axes"));
    }
    ui.label("Origin · normalized to the document");
    let origin_button = ui
        .selectable_label(*origin_armed, "Place origin on canvas")
        .on_hover_text(
            "Click or use the pen on the canvas to place the symmetry origin. Escape cancels.",
        );
    if test_markers {
        crate::studio_log!(
            "UI_TEST_SYMMETRY_ORIGIN_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
            origin_button.rect.left(),
            origin_button.rect.top(),
            origin_button.rect.width(),
            origin_button.rect.height(),
            ui.ctx().pixels_per_point()
        );
    }
    if origin_button.clicked() {
        *origin_armed = !*origin_armed;
    }
    if *origin_armed {
        ui.label("Click or use the pen on the artwork · Esc cancels");
    }
    ui.horizontal(|ui| {
        ui.add(
            egui::DragValue::new(&mut symmetry.center[0])
                .prefix("Origin X ")
                .range(0.0..=1.0)
                .speed(0.01),
        );
        ui.add(
            egui::DragValue::new(&mut symmetry.center[1])
                .prefix("Origin Y ")
                .range(0.0..=1.0)
                .speed(0.01),
        );
        if ui
            .button("Center")
            .on_hover_text("Reset symmetry origin to canvas center")
            .clicked()
        {
            symmetry.center = [0.5, 0.5];
        }
    });
    if ui.button("Turn symmetry off").clicked() {
        symmetry.mode = paint_document::SymmetryMode::Off;
    }
    before != *symmetry
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymmetryOriginPointer {
    Mouse,
    Pen(u64),
}

fn symmetry_origin_from_client(mapping: CanvasMapping, client_px: [f64; 2]) -> Option<[f64; 2]> {
    if !mapping.contains_client(client_px) {
        return None;
    }
    let size = mapping.document_size();
    if !size.iter().all(|value| value.is_finite() && *value > 0.0) {
        return None;
    }
    let point = mapping.routing_viewport().to_document(client_px).ok()?.0;
    if !point.iter().all(|value| value.is_finite())
        || point
            .iter()
            .zip(size)
            .any(|(value, limit)| !(0.0..=limit).contains(value))
    {
        return None;
    }
    let normalized = [point[0] / size[0], point[1] / size[1]];
    normalized
        .iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(value))
        .then_some(normalized)
}

pub struct Studio {
    pub context: egui::Context,
    pub input: egui_winit::State,
    painter: egui_wgpu::Renderer,
    pub mapping: Option<CanvasMapping>,
    path: String,
    store: Option<Store>,
    status: String,
    new_name: String,
    new_width: f64,
    new_height: f64,
    new_dpi: u32,
    new_unit: crate::document_setup::DocumentUnit,
    new_background: [u8; 3],
    new_transparent: bool,
    new_custom_size_selected: bool,
    recent_document_sizes: Vec<crate::workspace::RecentDocumentSize>,
    recent_brush_colors: Vec<[u8; 3]>,
    saved_color_swatches: Vec<[u8; 3]>,
    favorite_brushes: Vec<BrushKind>,
    color_mix_strength: f64,
    smooth_vector_paths: bool,
    mask_editing_layer: Option<u64>,
    mask_target_layer: Option<u64>,
    symmetry: paint_document::Symmetry,
    symmetry_panel_open: bool,
    symmetry_origin_armed: bool,
    symmetry_origin_pointer: Option<SymmetryOriginPointer>,
    barrel_action: crate::barrel::BarrelAction,
    barrel_router: crate::barrel::BarrelRouter,
    brush_search: String,
    brush_preview: Option<BrushPreviewCache>,
    brush_preset_previews: Vec<BrushPresetPreviewCache>,
    favorites_only: bool,
    observed_brush_color: Option<[u8; 3]>,
    hex_color: String,
    hex_color_for: Option<[u8; 3]>,
    color_hue: f32,
    new_dialog: bool,
    picker: Option<FileRequest>,
    manual_file_dialog: bool,
    manual_file_action: Option<Action>,
    manual_file_submit: bool,
    test_path_dialog: bool,
    test_reference_import: Option<PathBuf>,
    test_placement_import: Option<PathBuf>,
    test_reference_centered: bool,
    test_palette_rect_logged: Option<[i32; 5]>,
    test_palette_grip_rect_logged: Option<[i32; 5]>,
    test_toolbar_direct_rects: Vec<(&'static str, [i32; 5])>,
    test_toolbar_reference_rect: Option<[i32; 5]>,
    test_toolbar_library_rect: Option<[i32; 5]>,
    test_toolbar_undo_rect: Option<[i32; 5]>,
    test_toolbar_redo_rect: Option<[i32; 5]>,
    test_toolbar_history_state: Option<(bool, bool)>,
    test_toolbar_scroll_state_logged: Option<[i32; 6]>,
    test_direct_toolbar_logged: bool,
    test_direct_toolbar_visible: Option<[i32; 7]>,
    test_file_menu_bottom_rect: Option<[i32; 5]>,
    test_view_menu_rect_logged: Option<[i32; 5]>,
    test_ui_scale_slider_rect_logged: Option<[i32; 5]>,
    test_brush_rect_logged: Option<[i32; 5]>,
    test_brush_layout_logged: bool,
    test_brush_preview_logged: bool,
    test_brush_window_logged: bool,
    test_brush_panel_visible: bool,
    test_brush_preset_previews_logged: bool,
    test_inspector_brush_rects: Vec<(BrushKind, [i32; 5])>,
    test_inspector_brush_visible_cards: Option<(bool, usize)>,
    test_brush_narrow_card_logged: bool,
    test_brush_narrow_layout_logged: bool,
    test_brush_narrow_visible_card_count: Option<usize>,
    test_color_palette_logged: bool,
    test_palette_clearance_logged: bool,
    test_home_preview_logged: bool,
    test_home_quick_start_logged: bool,
    test_recovery_label_logged: bool,
    test_recovery_preview_hover_logged: bool,
    test_recovery_preview_logged: bool,
    test_reference_preview_logged: bool,
    test_reference_overlay_state: Option<bool>,
    test_new_artwork_logged: bool,
    test_home_dark_contrast_logged: bool,
    test_home_light_contrast_logged: bool,
    test_home_content_bounds_logged: bool,
    test_home_preset_rect_logged: Option<[i32; 5]>,
    test_drafts_page_logged: Option<usize>,
    test_drafts_next_rect_logged: Option<[i32; 5]>,
    test_drafts_next_hover_logged: Option<(usize, bool)>,
    test_hidden_reference_wheel_logged: bool,
    test_strong_text_contrast_logged: bool,
    confirm: Option<Action>,
    pub close_requested: bool,
    pub close_ready: bool,
    close_save_error: Option<String>,
    recovery: Option<Recovery>,
    recovery_files: Vec<PathBuf>,
    recovery_preview: Option<(PathBuf, Option<egui::TextureHandle>)>,
    recovery_manager: bool,
    recovery_manager_from_home: bool,
    drafts: Vec<PathBuf>,
    drafts_page: usize,
    recent: paint_document::recent::Recent,
    recent_cards: Vec<RecentProjectCard>,
    recent_search: String,
    thumbnail_directory: Option<PathBuf>,
    recent_path: Option<PathBuf>,
    cleanup: Option<PathBuf>,
    draft_cleanup: Option<PathBuf>,
    last_submitted: u64,
    autosave_schedule: crate::autosave::AutosaveDebounce,
    recovery_saving: bool,
    appearance_mode: crate::workspace::AppearanceMode,
    accent_scheme: crate::workspace::AccentScheme,
    custom_accent_rgb: Option<[u8; 3]>,
    custom_accent_hex: String,
    system_dark: bool,
    appearance_cache: Option<AppearanceKey>,
    high_contrast: bool,
    reduced_motion: bool,
    ui_scale: f32,
    palette_dock: crate::workspace::PaletteDock,
    // Preserve the serialized legacy preference while the approved compact
    // toolbar replaces the old expanding shelf.
    palette_collapsed: bool,
    palette_dragging: bool,
    palette_drag_offset: [f32; 2],
    toolbar_focus_ids: Vec<egui::Id>,
    toolbar_last_focused_id: Option<egui::Id>,
    toolbar_last_layout_key: Option<[i32; 3]>,
    last_non_eraser_brush: BrushKind,
    handedness: crate::workspace::Handedness,
    palette_position: [f32; 2],
    palette_rect: Option<egui::Rect>,
    inspector_rect: Option<egui::Rect>,
    layers_flyout_position: [f32; 2],
    layers_flyout_size: [f32; 2],
    brush_flyout_position: [f32; 2],
    color_flyout_position: [f32; 2],
    workspace_controls_position: [f32; 2],
    workspace_controls_size: [f32; 2],
    inspector_width: f32,
    inspector_width_customized: bool,
    compact_inspector_position: [f32; 2],
    compact_inspector_size: [f32; 2],
    brush_flyout_open: bool,
    layers_flyout_open: bool,
    layer_drag_source: Option<u64>,
    layer_drag_origin: Option<[f64; 2]>,
    layer_drag_moved: bool,
    layer_drag_target: Option<u64>,
    layer_drag_handles: Vec<(u64, egui::Rect)>,
    layer_drop_targets: Vec<(u64, egui::Rect)>,
    pending_layer_move: Option<(u64, usize)>,
    pending_layer_select: Option<u64>,
    layer_thumbnail_cache: crate::layer_thumbnails::LayerThumbnailCache,
    layer_thumbnail_document_epoch: u64,
    color_flyout_open: bool,
    navigation: crate::navigation::Navigation,
    touches: crate::navigation::TouchNavigation,
    touch_routes: crate::navigation::TouchTargetRouter,
    control_held: bool,
    workspace_needs_save: bool,
    pan_cursor: Option<[f64; 2]>,
    workspace_center: [f64; 2],
    tool: EditTool,
    shape_filled: bool,
    gradient_kind: GradientKind,
    gradient_end_color: [u8; 3],
    gradient_preview_texture: Option<egui::TextureHandle>,
    gradient_preview_key: Option<GradientPreviewKey>,
    edit_pointer: Option<u64>,
    /// The curve-creation preference is captured at pointer-down so changing
    /// workspace controls cannot change an in-flight gesture's geometry.
    active_vector_smoothing: bool,
    /// Canvas-to-document mapping captured when the current edit gesture began.
    /// Context controls can reflow the canvas after selection; using the new
    /// mapping for PointerUp would otherwise turn a stationary click into a
    /// small, unintended vector-path translation.
    edit_mapping: Option<CanvasMapping>,
    edit_points: Vec<[f64; 2]>,
    selected_vector_path: Option<u64>,
    vector_drag_path: Option<u64>,
    vector_drag_node: Option<(u64, usize)>,
    vector_drag_handle: Option<(u64, usize, VectorHandle)>,
    vector_node_editor: Option<(u64, usize, [f64; 2])>,
    vector_handle_editor: Option<(u64, usize, VectorHandle)>,
    test_vector_node_editor_state: Option<(u64, bool)>,
    canvas_input_exclusions: Vec<egui::Rect>,
    test_vector_node_rect_logged: bool,
    pending_vector_style: Option<(u64, [u8; 4], f64)>,
    selection_transform: Option<SelectionTransformDrag>,
    test_selection_handles_logged: bool,
    test_shape_preview_bounds_logged: Option<[f32; 4]>,
    test_selection_bounds_logged: bool,
    transform_offset: [f64; 2],
    transform_scale: f64,
    transform_angle: f64,
    placed_image: Option<PendingImagePlacement>,
    placement_drag: Option<u64>,
    placement_drag_offset: [f64; 2],
    pen_ui: std::collections::BTreeSet<u64>,
    mouse_position: Option<[f64; 2]>,
    ui_drag: bool,
    pub last_upload_us: u128,
    pub last_frame_us: u128,
    preferences_path: Option<PathBuf>,
    references: Vec<ReferenceImage>,
    references_pinned: bool,
    reference_pip_position: [f32; 2],
    reference_pip_drag_origin: Option<[f32; 2]>,
    reference_pip_snap_pending: Option<[f32; 2]>,
    reference_pip_visible: bool,
    reference_layout_was_pinned: bool,
    workspace_save_pending: bool,
    compact_reference_index: usize,
    brush_panel_width: f32,
    show_controls: bool,
    inspector_tab: crate::workspace::InspectorTab,
    welcome: bool,
    new_from_welcome: bool,
    picker_from_welcome: bool,
}

/// Reflow the contents of a floating Area to the current viewport without
/// forcing egui's invisible sizing pass. The Area itself holds its previous
/// frame size, so the child UI needs the current bounds before its contents
/// are laid out.
fn show_area_contents_with_size<R>(
    ui: &mut egui::Ui,
    size: egui::Vec2,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let rect = egui::Rect::from_min_size(ui.cursor().min, size);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("area-viewport-reflow")
            .max_rect(rect),
    );
    let output = add_contents(&mut child);
    ui.advance_cursor_after_rect(child.min_rect());
    output
}

impl Studio {
    pub fn new(g: &Renderer, window: &Window, format: wgpu::TextureFormat) -> Self {
        let context = egui::Context::default();
        crate::ui_tokens::install(&context);
        let input = egui_winit::State::new(
            context.clone(),
            egui::ViewportId::ROOT,
            window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(g.device.limits().max_texture_dimension_2d as usize),
        );
        let dir = paint_document::recovery::directory();
        let files = dir
            .as_ref()
            .map(|p| paint_document::recovery::available(p))
            .unwrap_or_default();
        let (recovery, recovery_unavailable_reason) = match dir.as_ref() {
            Ok(path) => match Recovery::start(path) {
                Ok(recovery) => (Some(recovery), None),
                Err(error) => {
                    crate::studio_log!("RECOVERY_INITIALIZATION_FAILED: {error}");
                    (None, Some(error.to_string()))
                }
            },
            Err(error) => {
                crate::studio_log!("RECOVERY_DIRECTORY_FAILED: {error}");
                (None, Some(error.to_string()))
            }
        };
        let recent_path = dir
            .as_ref()
            .ok()
            .and_then(|p| p.parent())
            .map(|p| p.join("recent.json"));
        let thumbnail_directory = recent_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(|directory| directory.join("home-thumbnails"));
        let recent = recent_path
            .as_ref()
            .and_then(|p| paint_document::recent::Recent::load(p).ok())
            .unwrap_or_default();
        let recent_cards = recent_project_cards(&recent, &context, thumbnail_directory.as_deref());
        let preferences_path = dir
            .as_ref()
            .ok()
            .and_then(|p| p.parent())
            .map(|p| p.join("workspace.json"));
        let test_path_dialog = std::env::var_os("RPL_TEST_PATH_DIALOG").is_some();
        let test_reference_import = test_path_dialog
            .then(|| std::env::var_os("RPL_TEST_REFERENCE_IMPORT_PATH"))
            .flatten()
            .map(PathBuf::from);
        let test_placement_import = test_path_dialog
            .then(|| std::env::var_os("RPL_TEST_IMAGE_PLACEMENT_PATH"))
            .flatten()
            .map(PathBuf::from);
        let new_name = if test_path_dialog {
            std::env::var("RPL_TEST_DOCUMENT_NAME").unwrap_or_else(|_| "Untitled".into())
        } else {
            "Untitled".into()
        };
        let preferences = preferences_path
            .as_ref()
            .and_then(|p| crate::workspace::load(p))
            .unwrap_or_default();
        let document_setup = preferences.new_document.clone();
        let recent_document_sizes = preferences.recent_document_sizes.clone();
        let recent_brush_colors = preferences.recent_brush_colors.clone();
        let saved_color_swatches = preferences.saved_color_swatches.clone();
        let favorite_brushes = preferences.favorite_brushes.clone();
        let color_mix_strength = preferences.color_mix_strength;
        let symmetry = preferences.symmetry;
        let barrel_action = preferences.barrel_action;
        let references: Vec<ReferenceImage> = preferences
            .references
            .iter()
            .cloned()
            .filter_map(|layout| load_reference_texture(&context, layout).ok())
            .collect();
        if test_path_dialog {
            crate::studio_log!("UI_TEST_REFERENCE_COUNT: {}", references.len());
        }
        let appearance_mode = preferences.effective_appearance_mode();
        let custom_accent_rgb = preferences.custom_accent_rgb;
        let custom_accent_hex = custom_accent_rgb
            .map(crate::color_controls::format_hex_rgb)
            .unwrap_or_else(|| "#C55CFF".into());
        let status = if recovery.is_some() {
            "Ready — local recovery enabled".into()
        } else {
            format!(
                "Recovery unavailable: {}; choose a writable project path and save frequently",
                recovery_unavailable_reason
                    .as_deref()
                    .unwrap_or("could not initialize local recovery")
            )
        };
        Self {
            context,
            input,
            painter: egui_wgpu::Renderer::new(&g.device, format, Default::default()),
            mapping: None,
            path: "artwork.rpl".into(),
            store: None,
            status,
            new_name,
            new_width: document_setup.width,
            new_height: document_setup.height,
            new_dpi: document_setup.dpi,
            new_unit: document_setup.unit,
            new_background: document_setup.background,
            new_transparent: document_setup.transparent,
            new_custom_size_selected: false,
            recent_document_sizes,
            recent_brush_colors,
            saved_color_swatches,
            favorite_brushes,
            color_mix_strength,
            smooth_vector_paths: preferences.smooth_vector_paths,
            mask_editing_layer: None,
            mask_target_layer: None,
            symmetry,
            symmetry_panel_open: false,
            symmetry_origin_armed: false,
            symmetry_origin_pointer: None,
            barrel_action,
            barrel_router: crate::barrel::BarrelRouter::default(),
            brush_search: String::new(),
            brush_preview: None,
            brush_preset_previews: Vec::new(),
            favorites_only: false,
            observed_brush_color: None,
            hex_color: String::new(),
            hex_color_for: None,
            color_hue: 0.0,
            new_dialog: false,
            picker: None,
            manual_file_dialog: false,
            manual_file_action: None,
            manual_file_submit: false,
            test_path_dialog,
            test_reference_import,
            test_placement_import,
            test_reference_centered: false,
            test_palette_rect_logged: None,
            test_palette_grip_rect_logged: None,
            test_toolbar_direct_rects: Vec::new(),
            test_toolbar_reference_rect: None,
            test_toolbar_library_rect: None,
            test_toolbar_undo_rect: None,
            test_toolbar_redo_rect: None,
            test_toolbar_history_state: None,
            test_toolbar_scroll_state_logged: None,
            test_direct_toolbar_logged: false,
            test_direct_toolbar_visible: None,
            test_file_menu_bottom_rect: None,
            test_view_menu_rect_logged: None,
            test_ui_scale_slider_rect_logged: None,
            test_brush_rect_logged: None,
            test_brush_layout_logged: false,
            test_brush_preview_logged: false,
            test_brush_window_logged: false,
            test_brush_panel_visible: false,
            test_brush_preset_previews_logged: false,
            test_inspector_brush_rects: Vec::new(),
            test_inspector_brush_visible_cards: None,
            test_brush_narrow_card_logged: false,
            test_brush_narrow_layout_logged: false,
            test_brush_narrow_visible_card_count: None,
            test_color_palette_logged: false,
            test_palette_clearance_logged: false,
            test_home_preview_logged: false,
            test_home_quick_start_logged: false,
            test_recovery_label_logged: false,
            test_recovery_preview_hover_logged: false,
            test_recovery_preview_logged: false,
            test_reference_preview_logged: false,
            test_reference_overlay_state: None,
            test_new_artwork_logged: false,
            test_home_dark_contrast_logged: false,
            test_home_light_contrast_logged: false,
            test_home_content_bounds_logged: false,
            test_home_preset_rect_logged: None,
            test_drafts_page_logged: None,
            test_drafts_next_rect_logged: None,
            test_drafts_next_hover_logged: None,
            test_hidden_reference_wheel_logged: false,
            test_strong_text_contrast_logged: false,
            confirm: None,
            close_requested: false,
            close_ready: false,
            close_save_error: None,
            recovery,
            recovery_files: files,
            recovery_preview: None,
            recovery_manager: false,
            recovery_manager_from_home: false,
            drafts: crate::drafts::list(),
            drafts_page: 0,
            recent,
            recent_cards,
            recent_search: String::new(),
            thumbnail_directory,
            recent_path,
            cleanup: None,
            draft_cleanup: None,
            last_submitted: 0,
            autosave_schedule: Default::default(),
            recovery_saving: false,
            appearance_mode,
            accent_scheme: preferences.accent_scheme,
            custom_accent_rgb,
            custom_accent_hex,
            system_dark: window
                .theme()
                .map(|theme| theme == winit::window::Theme::Dark)
                .unwrap_or(preferences.dark_theme),
            appearance_cache: None,
            high_contrast: preferences.high_contrast,
            reduced_motion: preferences.reduced_motion,
            ui_scale: preferences.ui_scale,
            palette_dock: preferences.palette_dock,
            palette_collapsed: preferences.palette_collapsed,
            palette_dragging: false,
            palette_drag_offset: [0.0; 2],
            toolbar_focus_ids: Vec::new(),
            toolbar_last_focused_id: None,
            toolbar_last_layout_key: None,
            last_non_eraser_brush: BrushKind::Round,
            handedness: preferences.handedness,
            palette_position: preferences.palette_position,
            palette_rect: None,
            inspector_rect: None,
            layers_flyout_position: preferences.layers_flyout_position,
            layers_flyout_size: preferences.layers_flyout_size,
            brush_flyout_position: preferences.brush_flyout_position,
            color_flyout_position: preferences.color_flyout_position,
            workspace_controls_position: preferences.workspace_controls_position,
            workspace_controls_size: preferences.workspace_controls_size,
            inspector_width: preferences.inspector_width,
            inspector_width_customized: preferences.inspector_width_customized,
            compact_inspector_position: preferences.compact_inspector_position,
            compact_inspector_size: preferences.compact_inspector_size,
            brush_flyout_open: false,
            layers_flyout_open: false,
            layer_drag_source: None,
            layer_drag_origin: None,
            layer_drag_moved: false,
            layer_drag_target: None,
            layer_drag_handles: Vec::new(),
            layer_drop_targets: Vec::new(),
            pending_layer_move: None,
            pending_layer_select: None,
            layer_thumbnail_cache: Default::default(),
            layer_thumbnail_document_epoch: 0,
            color_flyout_open: false,
            navigation: crate::navigation::Navigation {
                zoom: preferences.canvas_zoom,
                pan: preferences.canvas_pan,
            },
            touches: Default::default(),
            touch_routes: Default::default(),
            control_held: false,
            workspace_needs_save: false,
            pan_cursor: None,
            workspace_center: [0.0; 2],
            tool: EditTool::Brush,
            shape_filled: false,
            gradient_kind: GradientKind::Linear,
            gradient_end_color: [255, 116, 196],
            gradient_preview_texture: None,
            gradient_preview_key: None,
            edit_pointer: None,
            active_vector_smoothing: false,
            edit_mapping: None,
            edit_points: Vec::new(),
            selected_vector_path: None,
            vector_drag_path: None,
            vector_drag_node: None,
            vector_drag_handle: None,
            vector_node_editor: None,
            vector_handle_editor: None,
            test_vector_node_editor_state: None,
            canvas_input_exclusions: Vec::new(),
            test_vector_node_rect_logged: false,
            pending_vector_style: None,
            selection_transform: None,
            test_selection_handles_logged: false,
            test_shape_preview_bounds_logged: None,
            test_selection_bounds_logged: false,
            transform_offset: [0.0; 2],
            transform_scale: 1.0,
            transform_angle: 0.0,
            placed_image: None,
            placement_drag: None,
            placement_drag_offset: [0.0; 2],
            pen_ui: std::collections::BTreeSet::new(),
            mouse_position: None,
            ui_drag: false,
            last_upload_us: 0,
            last_frame_us: 0,
            preferences_path,
            references_pinned: preferences.references_pinned,
            reference_pip_position: preferences.reference_pip_position,
            reference_pip_drag_origin: None,
            reference_pip_snap_pending: None,
            reference_pip_visible: false,
            reference_layout_was_pinned: false,
            workspace_save_pending: false,
            compact_reference_index: 0,
            brush_panel_width: preferences.brush_panel_width,
            show_controls: preferences.show_controls,
            inspector_tab: preferences.inspector_tab,
            references,
            welcome: true,
            new_from_welcome: false,
            picker_from_welcome: false,
        }
    }

    pub fn toolbar_has_keyboard_focus(&self) -> bool {
        self.context
            .memory(|memory| memory.focused())
            .is_some_and(|focused| self.toolbar_focus_ids.contains(&focused))
    }

    /// Return keyboard focus from the toolbar rail to the canvas when the
    /// artist interacts directly with the canvas surface, so single-key tool
    /// shortcuts resume working immediately after painting.
    pub fn clear_toolbar_focus(&self) {
        let focused = self.context.memory(|memory| memory.focused());
        if let Some(id) = focused.filter(|id| self.toolbar_focus_ids.contains(id)) {
            self.context.memory_mut(|memory| memory.surrender_focus(id));
        }
    }

    fn set_brush_preset(&mut self, brush: &mut Brush, kind: BrushKind) {
        if kind != BrushKind::Eraser {
            self.last_non_eraser_brush = kind;
        } else if brush.kind != BrushKind::Eraser {
            self.last_non_eraser_brush = brush.kind;
        }
        activate_brush_preset(brush, kind);
    }

    fn toolbar_entry_selected(
        entry: crate::studio_toolbar::ToolCatalogEntry,
        tool: EditTool,
        brush_kind: BrushKind,
    ) -> bool {
        match entry.activation {
            crate::studio_toolbar::ToolActivation::Brush => {
                tool == EditTool::Brush && brush_kind != BrushKind::Eraser
            }
            crate::studio_toolbar::ToolActivation::Eraser => {
                tool == EditTool::Brush && brush_kind == BrushKind::Eraser
            }
            crate::studio_toolbar::ToolActivation::Tool => tool == entry.tool,
        }
    }

    fn path_tool_should_show_inspector(compact_rail: bool, inspector_open: bool) -> bool {
        !compact_rail || inspector_open
    }

    fn select_toolbar_tool(
        &mut self,
        entry: crate::studio_toolbar::ToolCatalogEntry,
        session: &mut CanvasSession,
        compact_rail: bool,
    ) {
        let current_brush = session.live().project().brush.kind;
        let project = session.live_mut().project_mut();
        match entry.activation {
            crate::studio_toolbar::ToolActivation::Brush => {
                if current_brush == BrushKind::Eraser {
                    self.set_brush_preset(&mut project.brush, self.last_non_eraser_brush);
                }
            }
            crate::studio_toolbar::ToolActivation::Eraser => {
                self.set_brush_preset(&mut project.brush, BrushKind::Eraser);
            }
            crate::studio_toolbar::ToolActivation::Tool => {}
        }
        self.symmetry_origin_armed = false;
        self.tool = entry.tool;
        if self.tool == EditTool::VectorPath {
            if Self::path_tool_should_show_inspector(compact_rail, self.show_controls) {
                self.select_inspector_tab(crate::workspace::InspectorTab::Edit);
            } else {
                // Keep Create Path usable in a compact workspace. Opening the
                // full-sheet Inspector here would cover the rail, preventing
                // pointer scroll back to another direct tool. Remember the
                // relevant tab so it is ready when the artist opens the panel.
                self.inspector_tab = crate::workspace::InspectorTab::Edit;
                self.brush_flyout_open = false;
                self.layers_flyout_open = false;
                self.color_flyout_open = false;
                self.workspace_needs_save = true;
            }
        }
        if self.tool != EditTool::Brush {
            self.mask_editing_layer = None;
        }
        let editing_mask = self.mask_editing_layer == Some(project.state().selected);
        session.live_mut().set_stroke_mode(stroke_mode_for_tool(
            self.tool,
            self.color_mix_strength,
            editing_mask,
        ));
        if self.tool != EditTool::VectorPath {
            self.vector_node_editor = None;
            self.vector_handle_editor = None;
        }
        if matches!(
            self.tool,
            EditTool::ShapeLine
                | EditTool::ShapeRectangle
                | EditTool::ShapeEllipse
                | EditTool::QuickShape
                | EditTool::VectorPath
                | EditTool::Gradient
        ) {
            self.brush_flyout_open = false;
            self.color_flyout_open = false;
        }
        if self.test_path_dialog {
            crate::studio_log!("UI_TEST_ACTIVE_TOOL: {:?}", self.tool);
            crate::studio_log!("UI_TEST_TOOL_SELECTION: {}", entry.label);
        }
    }

    pub fn init_accesskit(
        &mut self,
        event_loop: &winit::event_loop::ActiveEventLoop,
        window: &Window,
        proxy: winit::event_loop::EventLoopProxy<
            impl From<egui_winit::accesskit_winit::Event> + Send + 'static,
        >,
    ) {
        self.input.init_accesskit(event_loop, window, proxy);
    }

    pub fn accesskit_action_request(&mut self, request: egui::accesskit::ActionRequest) {
        self.input.on_accesskit_action_request(request);
    }
    fn brush_preset_texture(
        &mut self,
        context: &egui::Context,
        kind: BrushKind,
    ) -> Option<egui::TextureId> {
        if let Some(preview) = self
            .brush_preset_previews
            .iter()
            .find(|preview| preview.kind == kind)
        {
            return Some(preview.texture.id());
        }
        if self.brush_preset_previews.len() >= 10 {
            return None;
        }
        let pixels = crate::brush_preview::render_preset_rgba(kind).ok()?;
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [
                crate::brush_preview::WIDTH as usize,
                crate::brush_preview::HEIGHT as usize,
            ],
            &pixels,
        );
        let texture = context.load_texture(
            format!("brush preset sample {kind:?}"),
            image,
            egui::TextureOptions::LINEAR,
        );
        let id = texture.id();
        self.brush_preset_previews
            .push(BrushPresetPreviewCache { kind, texture });
        Some(id)
    }

    fn compact_panel_layout_key(&self, context: &egui::Context) -> usize {
        if crate::studio_layout::compact_workspace_mode(context.content_rect()) {
            if self.brush_flyout_open || self.show_controls && !self.references_pinned {
                return 0;
            }
            usize::from(self.layers_flyout_open)
                + usize::from(self.references_pinned && !self.references.is_empty())
        } else {
            usize::from(self.layers_flyout_open)
                + usize::from(self.references_pinned && !self.references.is_empty())
        }
    }

    fn invalidate_document_thumbnail_cache(&mut self) {
        self.layer_thumbnail_document_epoch = self.layer_thumbnail_document_epoch.saturating_add(1);
        self.layer_thumbnail_cache.invalidate();
    }

    fn visible_workspace_obstacles(
        &self,
        context: &egui::Context,
        except: &str,
        include_references: bool,
    ) -> Vec<egui::Rect> {
        let compact = crate::studio_layout::compact_workspace_mode(context.content_rect());
        let layout_key = self.compact_panel_layout_key(context);
        let mut obstacles: Vec<_> = if include_references && self.references_pinned {
            egui::AreaState::load(
                context,
                egui::Id::new("studio-reference-picture-in-picture"),
            )
            .map(|state| vec![state.rect()])
            .unwrap_or_default()
        } else {
            Vec::new()
        };
        for (name, open) in [
            ("Layers", self.layers_flyout_open),
            ("Brush library", self.brush_flyout_open),
            ("Color controls", self.color_flyout_open),
            ("Workspace controls", self.show_controls),
        ] {
            if name != except
                && open
                && let Some(state) = egui::AreaState::load(
                    context,
                    if name == "Layers" {
                        compact_floating_panel_id(name, compact, layout_key)
                    } else {
                        egui::Id::new(name)
                    },
                )
            {
                obstacles.push(state.rect());
            }
        }
        if self.show_controls
            && except != "Workspace controls"
            && let Some(rect) = self.inspector_rect
        {
            obstacles.push(rect);
        }
        obstacles
    }
    fn reference_under_client(&self, client_px: [f64; 2]) -> bool {
        self.reference_index_under_client(client_px).is_some()
    }
    /// True when a point lies over an interactive floating surface. Winit
    /// mouse events over the document normally bypass egui so the stroke
    /// router can receive them; overlays must therefore be excluded before
    /// that decision or their controls become canvas clicks.
    fn floating_ui_under_client(&self, client_px: [f64; 2]) -> bool {
        let scale = self.context.pixels_per_point();
        let point = egui::pos2(
            (client_px[0] / f64::from(scale)) as f32,
            (client_px[1] / f64::from(scale)) as f32,
        );
        // Winit sends painting contacts through a separate input route. While
        // an egui popup is open, a contact anywhere is reserved for dismissing
        // or operating that popup; it must never fall through to the canvas.
        if egui::Popup::is_any_open(&self.context) {
            return true;
        }
        // The selected vector anchor editor is a menu popup hosted inside the
        // contextual toolbar. Its egui layer is not consistently reported as
        // Foreground on every backend, so track its realized bounds explicitly
        // to keep native canvas pointer routing from treating its controls as
        // artwork gestures.
        if self
            .canvas_input_exclusions
            .iter()
            .any(|rect| rect.contains(point))
        {
            return true;
        }
        // Menus and popovers are independent foreground Areas and can extend
        // beyond their owning floating window. The window bounds below alone
        // would route those clicks into the canvas, especially when a bounded
        // Layers scroll area makes its owner shorter than the action menu.
        if self
            .context
            .layer_id_at(point)
            .is_some_and(|layer| layer.order == egui::Order::Foreground)
        {
            return true;
        }
        if self.show_controls {
            let viewport = self.context.content_rect();
            let inspector_rect = self.inspector_rect.or_else(|| {
                crate::studio_layout::inspector_dock_width(
                    viewport,
                    self.inspector_width,
                    self.inspector_width_customized,
                )
                .map(|width| {
                    egui::Rect::from_min_max(
                        egui::pos2(viewport.right() - width, viewport.top()),
                        viewport.max,
                    )
                })
                .or_else(|| {
                    egui::AreaState::load(&self.context, egui::Id::new("studio-inspector-compact"))
                        .map(|state| state.rect())
                })
            });
            if inspector_rect.is_some_and(|rect| {
                crate::studio_layout::client_point_in_rect(rect, client_px, scale)
            }) {
                return true;
            }
        }
        let compact = crate::studio_layout::compact_workspace_mode(self.context.content_rect());
        let layout_key = self.compact_panel_layout_key(&self.context);
        let mut ids = vec![egui::Id::new("tool palette")];
        if self.references_pinned {
            ids.push(egui::Id::new("studio-reference-picture-in-picture"));
        }
        ids.extend(
            [
                (
                    "Layers",
                    self.layers_flyout_open && !(compact && self.brush_flyout_open),
                ),
                ("Brush library", self.brush_flyout_open),
                ("Color controls", self.color_flyout_open),
                ("Workspace controls", self.show_controls),
            ]
            .into_iter()
            .filter(|(_, open)| *open)
            .map(|(name, _)| {
                if name == "Layers" {
                    compact_floating_panel_id(name, compact, layout_key)
                } else {
                    egui::Id::new(name)
                }
            }),
        );
        if self.placed_image.is_some() {
            ids.push(egui::Id::new("Place image controls"));
        }
        if ids.into_iter().any(|id| {
            egui::AreaState::load(&self.context, id).is_some_and(|state| {
                crate::studio_layout::client_point_in_rect(state.rect(), client_px, scale)
            })
        }) {
            return true;
        }
        self.reference_pip_visible
            && egui::AreaState::load(
                &self.context,
                egui::Id::new("studio-reference-picture-in-picture"),
            )
            .is_some_and(|state| {
                crate::studio_layout::client_point_in_rect(state.rect(), client_px, scale)
            })
    }
    fn reference_index_under_client(&self, client_px: [f64; 2]) -> Option<usize> {
        if !self.reference_pip_visible || self.references.is_empty() {
            return None;
        }
        let active_reference = self
            .compact_reference_index
            .min(self.references.len().saturating_sub(1));
        let area = egui::AreaState::load(
            &self.context,
            egui::Id::new("studio-reference-picture-in-picture"),
        )
        .map(|state| state.rect());
        let visible = self
            .references
            .get(active_reference)
            .is_some_and(|reference| reference.viewport.is_some());
        crate::studio_layout::pinned_reference_hit(
            self.references_pinned,
            visible,
            area,
            client_px,
            self.context.pixels_per_point(),
        )
        .then_some(active_reference)
    }
    fn reference_viewport_under_client(&self, client_px: [f64; 2]) -> Option<usize> {
        let scale = f64::from(self.context.pixels_per_point());
        if !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let point = egui::pos2((client_px[0] / scale) as f32, (client_px[1] / scale) as f32);
        self.references
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, reference)| {
                reference
                    .viewport
                    .is_some_and(|rect| rect.contains(point))
                    .then_some(index)
            })
    }
    fn clear_touch_routes(&mut self) {
        self.touch_routes.clear();
        self.touches.clear();
        for reference in &mut self.references {
            reference.touches.clear();
        }
    }
    pub fn window_event(
        &mut self,
        window: &Window,
        event: &winit::event::WindowEvent,
        session: &mut CanvasSession,
    ) -> (bool, bool) {
        use winit::event::{ElementState, WindowEvent as E};
        if let E::ModifiersChanged(modifiers) = event {
            self.control_held = modifiers.state().control_key();
        }
        if let E::ThemeChanged(theme) = event {
            self.system_dark = *theme == winit::window::Theme::Dark;
            self.appearance_cache = None;
            window.request_redraw();
            return (true, true);
        }
        if session.mode() != crate::interaction::Mode::Live {
            self.symmetry_origin_armed = false;
            self.symmetry_origin_pointer = None;
        }
        if self.blocks_canvas() {
            self.symmetry_origin_armed = false;
            self.symmetry_origin_pointer = None;
            self.selection_transform = None;
        }
        // The deterministic path-entry dialog is only enabled by the Xvfb
        // workflow harness. Latch its submit key at the winit boundary: egui
        // text editing and platform shortcut handling can otherwise consume
        // Enter before the modal observes it.
        let test_dialog_enter = self.test_path_dialog
            && self.manual_file_dialog
            && matches!(
                event,
                E::KeyboardInput { event, .. }
                    if event.state == ElementState::Pressed
                        && (matches!(
                            event.physical_key,
                            winit::keyboard::PhysicalKey::Code(
                                winit::keyboard::KeyCode::Enter
                                    | winit::keyboard::KeyCode::NumpadEnter
                            )
                        )
                        || event.logical_key
                            == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter))
            );
        if test_dialog_enter {
            crate::studio_log!("TEST_PATH_DIALOG: Enter received at winit boundary");
            self.manual_file_submit = true;
            window.request_redraw();
            return (true, true);
        }
        if let E::CursorMoved { position, .. } = event {
            self.mouse_position = Some([position.x, position.y]);
        }
        if matches!(
            event,
            E::Focused(false)
                | E::CursorLeft { .. }
                | E::Resized(_)
                | E::ScaleFactorChanged { .. }
                | E::CloseRequested
        ) {
            self.symmetry_origin_armed = false;
            self.symmetry_origin_pointer = None;
            self.layer_drag_source = None;
            self.layer_drag_origin = None;
            self.layer_drag_moved = false;
            self.layer_drag_target = None;
            self.clear_touch_routes();
            self.pan_cursor = None;
            if self.selection_transform.take().is_some() {
                self.status = "Selection move cancelled · artwork unchanged".into();
            }
        }
        if matches!(event, E::Focused(false)) {
            self.placement_drag = None;
        }
        if egui::Popup::is_any_open(&self.context)
            && matches!(event, E::MouseInput { .. } | E::Touch(_))
        {
            // A popup owns the complete pointer/touch sequence. Forwarding
            // only Down/Started loses the matching release, so egui cannot
            // recognize outside-click dismissal; forwarding the terminal
            // events here also prevents them from reaching the canvas painter.
            let response = self.input.on_window_event(window, event);
            return (true, response.repaint);
        }
        if self.symmetry_origin_mouse_event(event, session) {
            window.request_redraw();
            return (true, true);
        }
        let layers_panel_visible = self.layers_flyout_open
            || self.show_controls
                && self.inspector_tab == crate::workspace::InspectorTab::Layers
                && !self.welcome
                && !self.new_dialog
                && !self.recovery_manager;
        if self.layer_drag_source.is_some() && !layers_panel_visible {
            self.layer_drag_source = None;
            self.layer_drag_origin = None;
            self.layer_drag_moved = false;
            self.layer_drag_target = None;
        }
        if layers_panel_visible
            && matches!(
                event,
                E::MouseInput {
                    state: ElementState::Pressed,
                    button: winit::event::MouseButton::Left,
                    ..
                }
            )
            && let Some(position) = self.mouse_position
            && let Some(point) = client_point_to_egui(position, self.context.pixels_per_point())
            && let Some((id, _)) = self
                .layer_drag_handles
                .iter()
                .find(|(_, rect)| rect.contains(point))
        {
            self.layer_drag_source = Some(*id);
            self.layer_drag_origin = Some(position);
            self.layer_drag_moved = false;
            self.layer_drag_target = None;
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_LAYER_DRAG_STARTED: {id}");
            }
            window.request_redraw();
            return (true, true);
        }
        if let Some(source) = self.layer_drag_source {
            if let E::CursorMoved { position, .. } = event {
                let origin = self.layer_drag_origin.unwrap_or([position.x, position.y]);
                let dx = position.x - origin[0];
                let dy = position.y - origin[1];
                self.layer_drag_moved |= dx.mul_add(dx, dy * dy) >= 36.0;
                let point =
                    client_point_to_egui([position.x, position.y], self.context.pixels_per_point());
                self.layer_drag_target = if self.layer_drag_moved {
                    point.and_then(|point| {
                        self.layer_drop_targets
                            .iter()
                            .find_map(|(id, rect)| rect.contains(point).then_some(*id))
                    })
                } else {
                    None
                };
                window.request_redraw();
                return (true, true);
            }
            if matches!(
                event,
                E::MouseInput {
                    state: ElementState::Released,
                    button: winit::event::MouseButton::Left,
                    ..
                }
            ) {
                if self.layer_drag_moved
                    && let Some(target) = self.layer_drag_target
                    && target != source
                    && let Some(target_index) = session
                        .live()
                        .project()
                        .state()
                        .layers
                        .iter()
                        .position(|layer| layer.id == target)
                {
                    self.pending_layer_move = Some((source, target_index));
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_LAYER_DRAG_DROP: {source} {target_index} {target}"
                        );
                    }
                }
                if !self.layer_drag_moved {
                    // A compact row uses its name target as the drag surface.
                    // Preserve its ordinary selection behavior when the
                    // pointer is released without crossing the drag threshold.
                    self.pending_layer_select = Some(source);
                }
                self.layer_drag_source = None;
                self.layer_drag_origin = None;
                self.layer_drag_moved = false;
                self.layer_drag_target = None;
                window.request_redraw();
                return (true, true);
            }
        }
        if let E::Touch(touch) = event {
            if session.live().active() {
                self.clear_touch_routes();
                return (false, false);
            }
            let p = [touch.location.x, touch.location.y];
            let phase = match touch.phase {
                winit::event::TouchPhase::Started => crate::navigation::TouchPhase::Start,
                winit::event::TouchPhase::Moved => crate::navigation::TouchPhase::Move,
                winit::event::TouchPhase::Ended => crate::navigation::TouchPhase::End,
                winit::event::TouchPhase::Cancelled => crate::navigation::TouchPhase::Cancel,
            };
            let routed = if phase == crate::navigation::TouchPhase::Start {
                let target = if let Some(index) = self.reference_viewport_under_client(p) {
                    Some(crate::navigation::TouchTarget::Reference(
                        self.references[index].layout.path.clone(),
                    ))
                } else if !self.blocks_canvas()
                    && session.mode() == crate::interaction::Mode::Live
                    && self
                        .mapping
                        .is_some_and(|mapping| mapping.contains_client(p))
                    && !self.reference_under_client(p)
                    && !self.floating_ui_under_client(p)
                {
                    Some(crate::navigation::TouchTarget::Canvas)
                } else {
                    None
                };
                match target {
                    Some(target) => Some(self.touch_routes.start(touch.id, target)),
                    None if self.touch_routes.active_target().is_some() => Some(
                        self.touch_routes
                            .start(touch.id, crate::navigation::TouchTarget::Suppressed),
                    ),
                    None => None,
                }
            } else {
                self.touch_routes.target(touch.id)
            };
            if let Some(target) = routed {
                let scale = f64::from(self.context.pixels_per_point());
                match target {
                    crate::navigation::TouchTarget::Canvas => {
                        if let Some(pinch) = self.touches.event(touch.id, phase, p) {
                            self.workspace_needs_save |= self.navigation.pinch(
                                self.workspace_center,
                                pinch.from,
                                pinch.to,
                                pinch.ratio,
                            );
                        }
                    }
                    crate::navigation::TouchTarget::Reference(path) => {
                        if let Some(reference) = self
                            .references
                            .iter_mut()
                            .find(|reference| reference.layout.path == path)
                        {
                            let point = [p[0] / scale, p[1] / scale];
                            if let Some(pinch) = reference.touches.event(touch.id, phase, point)
                                && let Some(viewport) = reference.viewport
                            {
                                let from = egui::pos2(pinch.from[0] as f32, pinch.from[1] as f32);
                                let to = egui::pos2(pinch.to[0] as f32, pinch.to[1] as f32);
                                self.workspace_needs_save |= reference_zoom_about(
                                    &mut reference.layout,
                                    viewport,
                                    from,
                                    to,
                                    pinch.ratio as f32,
                                );
                            }
                        }
                    }
                    crate::navigation::TouchTarget::Suppressed => {}
                }
                if matches!(
                    phase,
                    crate::navigation::TouchPhase::End | crate::navigation::TouchPhase::Cancel
                ) {
                    self.touch_routes.finish(touch.id);
                }
                return (true, true);
            }
        }
        if self.placed_image.is_some() && session.mode() == crate::interaction::Mode::Live {
            let placement_phase = match event {
                E::MouseInput {
                    state,
                    button: winit::event::MouseButton::Left,
                    ..
                } => Some(if *state == ElementState::Pressed {
                    paint_input::Phase::Down
                } else {
                    paint_input::Phase::Up
                }),
                E::CursorMoved { .. } if self.placement_drag == Some(0) => {
                    Some(paint_input::Phase::Move)
                }
                _ => None,
            };
            if let Some(phase) = placement_phase
                && let Some(position) = self.mouse_position
                && self.placement_pointer(session, 0, phase, position)
            {
                window.request_redraw();
                return (true, true);
            }
        }
        let canvas = self.mouse_position.is_some_and(|p| {
            self.mapping.is_some_and(|m| m.contains_client(p)) && !self.reference_under_client(p)
        }) && !self.blocks_canvas()
            && session.mode() == crate::interaction::Mode::Live;
        // Inspector reference previews are not floating reference Areas, so
        // their hit targets must be checked before the Area bounds used by
        // the canvas-overlay reference board. This keeps mouse-wheel zoom
        // routed to the image itself while the unified Inspector is open.
        let reference_under_pointer = self.mouse_position.and_then(|position| {
            self.reference_viewport_under_client(position)
                .or_else(|| self.reference_index_under_client(position))
        });
        match event {
            E::MouseWheel { delta, .. } if reference_under_pointer.is_some() => {
                let index = reference_under_pointer.unwrap();
                let scale = f64::from(self.context.pixels_per_point());
                let pointer_px = self.mouse_position.unwrap();
                let pointer = egui::pos2(
                    (pointer_px[0] / scale) as f32,
                    (pointer_px[1] / scale) as f32,
                );
                let pointer_over_reference_preview =
                    self.reference_viewport_under_client(pointer_px).is_some();
                let reference = &mut self.references[index];
                let Some(viewport) = reference.viewport else {
                    // The reference area state can outlive the visible panel
                    // for a frame when a modal or Home hides it. Forward the
                    // wheel event to egui so the visible modal can scroll;
                    // never unwrap the missing viewport or route it to art.
                    if self.test_path_dialog && !self.test_hidden_reference_wheel_logged {
                        self.test_hidden_reference_wheel_logged = true;
                        crate::studio_log!("UI_TEST_REFERENCE_WHEEL_IGNORED_HIDDEN");
                    }
                    if self.test_path_dialog && self.new_dialog {
                        crate::studio_log!(
                            "UI_TEST_NEW_DOCUMENT_WHEEL_FORWARDED: reference=hidden"
                        );
                    }
                    let response = self.input.on_window_event(window, event);
                    return (false, response.repaint);
                };
                let changed = match delta {
                    winit::event::MouseScrollDelta::PixelDelta(delta) if !self.control_held => {
                        reference_zoom_about(
                            &mut reference.layout,
                            viewport,
                            pointer,
                            egui::pos2(
                                pointer.x + delta.x as f32 / scale as f32,
                                pointer.y + delta.y as f32 / scale as f32,
                            ),
                            1.0,
                        )
                    }
                    winit::event::MouseScrollDelta::PixelDelta(delta) => reference_zoom_about(
                        &mut reference.layout,
                        viewport,
                        pointer,
                        pointer,
                        (delta.y / 120.0).clamp(-1.0, 1.0).exp() as f32,
                    ),
                    winit::event::MouseScrollDelta::LineDelta(_, y) => reference_zoom_about(
                        &mut reference.layout,
                        viewport,
                        pointer,
                        pointer,
                        (f64::from(*y).clamp(-8.0, 8.0) * 0.12).exp() as f32,
                    ),
                };
                self.workspace_needs_save |= changed;
                if self.test_path_dialog && pointer_over_reference_preview {
                    crate::studio_log!(
                        "UI_TEST_REFERENCE_WHEEL_ZOOM: index={index} changed={changed} zoom={:.3}",
                        reference.layout.view_zoom,
                    );
                }
                return (true, true);
            }
            E::PinchGesture { delta, .. }
                if reference_under_pointer.is_some() && delta.is_finite() =>
            {
                let index = reference_under_pointer.unwrap();
                let scale = f64::from(self.context.pixels_per_point());
                let pointer_px = self.mouse_position.unwrap();
                let pointer = egui::pos2(
                    (pointer_px[0] / scale) as f32,
                    (pointer_px[1] / scale) as f32,
                );
                let reference = &mut self.references[index];
                if let Some(viewport) = reference.viewport {
                    self.workspace_needs_save |= reference_zoom_about(
                        &mut reference.layout,
                        viewport,
                        pointer,
                        pointer,
                        delta.clamp(-2.0, 2.0).exp() as f32,
                    );
                }
                return (true, true);
            }
            E::PanGesture { delta, .. } if reference_under_pointer.is_some() => {
                let index = reference_under_pointer.unwrap();
                let scale = f64::from(self.context.pixels_per_point());
                let pointer_px = self.mouse_position.unwrap();
                let pointer = egui::pos2(
                    (pointer_px[0] / scale) as f32,
                    (pointer_px[1] / scale) as f32,
                );
                let reference = &mut self.references[index];
                if let Some(viewport) = reference.viewport {
                    self.workspace_needs_save |= reference_zoom_about(
                        &mut reference.layout,
                        viewport,
                        pointer,
                        egui::pos2(
                            pointer.x + delta.x / scale as f32,
                            pointer.y + delta.y / scale as f32,
                        ),
                        1.0,
                    );
                }
                return (true, true);
            }
            E::MouseWheel { delta, .. } if canvas => {
                let p = self.mouse_position.unwrap();
                let changed = match delta {
                    winit::event::MouseScrollDelta::PixelDelta(delta) if !self.control_held => {
                        self.navigation.pinch(
                            self.workspace_center,
                            p,
                            [p[0] + delta.x, p[1] + delta.y],
                            1.0,
                        )
                    }
                    winit::event::MouseScrollDelta::PixelDelta(delta) => self.navigation.pinch(
                        self.workspace_center,
                        p,
                        p,
                        (delta.y / 120.0).clamp(-1.0, 1.0).exp(),
                    ),
                    winit::event::MouseScrollDelta::LineDelta(_, y) => {
                        let lines = f64::from(*y);
                        self.navigation.pinch(
                            self.workspace_center,
                            p,
                            p,
                            (lines.clamp(-8.0, 8.0) * 0.12).exp(),
                        )
                    }
                };
                self.workspace_needs_save |= changed;
                return (true, true);
            }
            E::PinchGesture { delta, .. } if canvas && delta.is_finite() => {
                let p = self.mouse_position.unwrap();
                self.workspace_needs_save |= self.navigation.pinch(
                    self.workspace_center,
                    p,
                    p,
                    delta.clamp(-2.0, 2.0).exp(),
                );
                return (true, true);
            }
            E::PanGesture { delta, .. } if canvas => {
                let p = self.mouse_position.unwrap();
                self.workspace_needs_save |= self.navigation.pinch(
                    self.workspace_center,
                    p,
                    [p[0] + f64::from(delta.x), p[1] + f64::from(delta.y)],
                    1.0,
                );
                return (true, true);
            }
            E::MouseInput {
                state,
                button: winit::event::MouseButton::Middle,
                ..
            } if canvas || self.pan_cursor.is_some() => {
                if *state == ElementState::Released && self.pan_cursor.is_some() {
                    self.workspace_needs_save = true;
                }
                self.pan_cursor = if *state == ElementState::Pressed {
                    self.mouse_position
                } else {
                    None
                };
                return (true, true);
            }
            E::CursorMoved { .. } if self.pan_cursor.is_some() => {
                let from = self.pan_cursor.unwrap();
                let to = self.mouse_position.unwrap();
                self.workspace_needs_save |=
                    self.navigation.pinch(self.workspace_center, from, to, 1.0);
                self.pan_cursor = Some(to);
                return (true, true);
            }
            _ => {}
        }
        use paint_input::Phase;
        let phase = match event {
            E::MouseInput {
                state,
                button: winit::event::MouseButton::Left,
                ..
            } => Some(if *state == ElementState::Pressed {
                Phase::Down
            } else {
                Phase::Up
            }),
            E::CursorMoved { .. } => Some(Phase::Move),
            _ => None,
        };
        if matches!(
            event,
            E::Focused(false) | E::CursorLeft { .. } | E::Resized(_) | E::ScaleFactorChanged { .. }
        ) {
            self.edit_pointer = None;
            self.edit_mapping = None;
            self.edit_points.clear();
            self.vector_drag_path = None;
            self.vector_drag_node = None;
            self.vector_drag_handle = None;
        }
        if self.selected_vector_path.is_some_and(|path_id| {
            !session
                .live()
                .project()
                .state()
                .layers
                .iter()
                .any(|layer| layer.vector_paths.iter().any(|path| path.id == path_id))
        }) {
            self.selected_vector_path = None;
            self.vector_node_editor = None;
            self.vector_handle_editor = None;
        }
        if self
            .pending_vector_style
            .is_some_and(|(path_id, _, _)| self.selected_vector_path != Some(path_id))
        {
            self.pending_vector_style = None;
        }
        if let Some(phase) = phase
            && let Some(position) = self.mouse_position
            && self.editing_pointer(session, 0, phase, position)
        {
            return (true, true);
        }
        let on_canvas = !self.blocks_canvas()
            && self.mouse_position.is_some_and(|p| {
                self.mapping.is_some_and(|m| m.contains_client(p))
                    && !self.reference_under_client(p)
                    && !self.floating_ui_under_client(p)
            });
        match event {
            E::MouseInput {
                state: ElementState::Pressed,
                ..
            } if on_canvas && !self.ui_drag => return (false, false),
            E::MouseInput {
                state: ElementState::Pressed,
                ..
            } => {
                self.ui_drag = true;
                let r = self.input.on_window_event(window, event);
                return (true, r.repaint);
            }
            E::MouseInput {
                state: ElementState::Released,
                ..
            } => {
                let captured = self.ui_drag;
                self.ui_drag = false;
                if !captured {
                    return (false, false);
                }
                let r = self.input.on_window_event(window, event);
                return (true, r.repaint);
            }
            E::Focused(false) | E::CursorLeft { .. } => {
                self.ui_drag = false;
                self.mouse_position = None;
            }
            _ => {}
        }
        if self.test_path_dialog && self.new_dialog && matches!(event, E::MouseWheel { .. }) {
            crate::studio_log!("UI_TEST_NEW_DOCUMENT_WHEEL_FORWARDED: reference=none");
        }
        let r = self.input.on_window_event(window, event);
        (
            matches!(event, E::CursorMoved { .. }) && (self.ui_drag || self.blocks_canvas()),
            r.repaint,
        )
    }
    fn place_symmetry_origin_at(&mut self, client_px: [f64; 2], session: &CanvasSession) -> bool {
        if self.blocks_canvas()
            || self.reference_under_client(client_px)
            || self.floating_ui_under_client(client_px)
        {
            return false;
        }
        let Some(origin) = self
            .mapping
            .and_then(|mapping| symmetry_origin_from_client(mapping, client_px))
        else {
            return false;
        };
        if session.mode() != crate::interaction::Mode::Live {
            return false;
        }
        self.symmetry.center = origin;
        self.symmetry_origin_armed = false;
        self.workspace_needs_save = true;
        self.status = format!(
            "Symmetry origin set to {:.0}%, {:.0}%",
            origin[0] * 100.0,
            origin[1] * 100.0
        );
        if self.test_path_dialog {
            crate::studio_log!(
                "UI_TEST_SYMMETRY_ORIGIN_PLACED: {:.4} {:.4}",
                origin[0],
                origin[1]
            );
        }
        true
    }
    fn symmetry_origin_mouse_event(
        &mut self,
        event: &winit::event::WindowEvent,
        session: &CanvasSession,
    ) -> bool {
        use winit::event::{ElementState, MouseButton, WindowEvent as E};
        if matches!(
            self.symmetry_origin_pointer,
            Some(SymmetryOriginPointer::Pen(_))
        ) && let Some(client_px) = self.mouse_position
            && self
                .mapping
                .is_some_and(|mapping| mapping.contains_client(client_px))
            && !self.blocks_canvas()
            && !self.reference_under_client(client_px)
            && !self.floating_ui_under_client(client_px)
            && matches!(
                event,
                E::MouseInput {
                    button: MouseButton::Left,
                    ..
                }
            )
        {
            return true;
        }
        if self.symmetry_origin_pointer == Some(SymmetryOriginPointer::Mouse) {
            match event {
                E::CursorMoved { .. } => return true,
                E::MouseInput {
                    state: ElementState::Released,
                    button: MouseButton::Left,
                    ..
                } => {
                    self.symmetry_origin_pointer = None;
                    return true;
                }
                _ => {}
            }
        }
        if !self.symmetry_origin_armed
            || session.mode() != crate::interaction::Mode::Live
            || session.live().active()
            || !matches!(
                event,
                E::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                }
            )
        {
            return false;
        }
        let Some(client_px) = self.mouse_position else {
            return false;
        };
        if self.place_symmetry_origin_at(client_px, session) {
            self.symmetry_origin_pointer = Some(SymmetryOriginPointer::Mouse);
            true
        } else {
            false
        }
    }
    pub fn native_pen_ui(
        &mut self,
        s: &paint_input::PointerSample,
        _scale: f64,
        session: &mut CanvasSession,
    ) -> bool {
        let scale = f64::from(self.context.pixels_per_point());
        if self.placed_image.is_some()
            && session.mode() == crate::interaction::Mode::Live
            && self.placement_pointer(session, s.id, s.phase, s.position_px)
        {
            return true;
        }
        if self.symmetry_origin_pointer == Some(SymmetryOriginPointer::Mouse) {
            return true;
        }
        if let Some(SymmetryOriginPointer::Pen(pointer_id)) = self.symmetry_origin_pointer {
            if pointer_id != s.id {
                // Keep the short origin-placement gesture exclusive so a
                // second pen identity cannot start painting during it.
                return true;
            }
            if matches!(s.phase, paint_input::Phase::Up | paint_input::Phase::Cancel) {
                self.symmetry_origin_pointer = None;
            }
            return true;
        }
        if self.symmetry_origin_armed
            && s.phase == paint_input::Phase::Down
            && !session.live().active()
            && session.mode() == crate::interaction::Mode::Live
            && self.place_symmetry_origin_at(s.position_px, session)
        {
            self.symmetry_origin_pointer = Some(SymmetryOriginPointer::Pen(s.id));
            return true;
        }
        // Once a pen contact begins on the canvas, keep the native stream with
        // the painting processor while it crosses the paper boundary. Sending
        // these samples to egui would synthesize a Cancel and orphan the stroke.
        if session.live().active() {
            return false;
        }
        if self.editing_pointer(session, s.id, s.phase, s.position_px) {
            return true;
        }
        use paint_input::Phase;
        let outside = egui::Popup::is_any_open(&self.context)
            || self.blocks_canvas()
            || self.reference_under_client(s.position_px)
            || self.floating_ui_under_client(s.position_px)
            || !self
                .mapping
                .is_some_and(|m| m.contains_client(s.position_px));
        if s.phase == Phase::Down && outside && self.pen_ui.len() < 64 {
            self.pen_ui.insert(s.id);
        }
        let captured = self.pen_ui.contains(&s.id);
        if captured || outside {
            let pos = egui::pos2(
                (s.position_px[0] / scale) as f32,
                (s.position_px[1] / scale) as f32,
            );
            let events = &mut self.input.egui_input_mut().events;
            events.push(egui::Event::PointerMoved(pos));
            if matches!(s.phase, Phase::Down | Phase::Up | Phase::Cancel) {
                events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: s.phase == Phase::Down,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        if matches!(s.phase, Phase::Up | Phase::Cancel) {
            self.pen_ui.remove(&s.id);
        }
        captured || outside
    }

    fn placement_pointer(
        &mut self,
        session: &CanvasSession,
        id: u64,
        phase: paint_input::Phase,
        client: [f64; 2],
    ) -> bool {
        use paint_input::Phase;
        let captured = self.placement_drag == Some(id);
        if phase == Phase::Cancel {
            if captured {
                self.placement_drag = None;
                return true;
            }
            return false;
        }
        let Some(mapping) = self.mapping else {
            return false;
        };
        if !captured
            && (phase != Phase::Down
                || self.blocks_canvas()
                || self.reference_under_client(client)
                || self.floating_ui_under_client(client))
        {
            return false;
        }
        let Some(placement) = self.placed_image.as_mut() else {
            self.placement_drag = None;
            return false;
        };
        let Ok(document_point) = mapping.routing_viewport().to_document(client) else {
            if captured && phase == Phase::Up {
                self.placement_drag = None;
                return true;
            }
            return captured;
        };
        let point = document_point.0;
        let document = session.live().project().state();
        match phase {
            Phase::Down if !captured && mapping.contains_client(client) => {
                self.placement_drag = Some(id);
                if placement.contains_document_point(point) {
                    self.placement_drag_offset = [
                        placement.center[0] - point[0],
                        placement.center[1] - point[1],
                    ];
                } else {
                    placement.center = [
                        point[0].clamp(0.0, f64::from(document.width)),
                        point[1].clamp(0.0, f64::from(document.height)),
                    ];
                    self.placement_drag_offset = [0.0; 2];
                }
                true
            }
            Phase::Move if captured => {
                placement.center = [
                    (point[0] + self.placement_drag_offset[0])
                        .clamp(0.0, f64::from(document.width)),
                    (point[1] + self.placement_drag_offset[1])
                        .clamp(0.0, f64::from(document.height)),
                ];
                true
            }
            Phase::Up if captured => {
                self.placement_drag = None;
                true
            }
            _ => captured,
        }
    }
    /// Route the native WM_POINTER barrel bit only after the existing UI hit
    /// test has given panels and editing tools first refusal. The sample then
    /// uses CanvasSession's ordinary normalized lifecycle and stroke router.
    pub fn route_native_pen_barrel(
        &mut self,
        sample: &mut paint_input::PointerSample,
        session: &mut CanvasSession,
    ) -> bool {
        use paint_input::{Phase, Tool};
        if sample.tool != Tool::Pen || session.mode() != crate::interaction::Mode::Live {
            return false;
        }
        if sample.phase == Phase::Cancel {
            self.barrel_router.cancel_pointer(sample.id);
            return false;
        }
        if sample.buttons.eraser || sample.buttons.inverted {
            // Native inversion/eraser remains authoritative over the side
            // button assignment and keeps the existing WM_POINTER path intact.
            self.barrel_router.cancel_pointer(sample.id);
            return false;
        }

        let active = session.live().native_pointer_active(sample.id);
        let Some(mapping) = self.mapping else {
            return false;
        };
        if !mapping.contains_window_client(sample.position_px) {
            return false;
        }
        if self.blocks_canvas()
            || self.reference_under_client(sample.position_px)
            || self.floating_ui_under_client(sample.position_px)
        {
            return false;
        }
        if !active
            && (!mapping.contains_client(sample.position_px)
                || !matches!(
                    self.tool,
                    EditTool::Brush | EditTool::Smudge | EditTool::ColorMix
                ))
        {
            return false;
        }

        match session.pen_with_barrel(&mut self.barrel_router, self.barrel_action, *sample) {
            crate::barrel::BarrelEffect::None => {}
            crate::barrel::BarrelEffect::ColorPicked(_) => {
                self.context.request_repaint();
            }
            crate::barrel::BarrelEffect::ColorUnavailable => {
                self.status = "No visible color at the pen position".into();
                self.context.request_repaint();
            }
            crate::barrel::BarrelEffect::Pan(delta) => {
                let previous = self.navigation.pan;
                for (pan, change) in self.navigation.pan.iter_mut().zip(delta) {
                    *pan = (*pan + change).clamp(-32768.0, 32768.0);
                }
                self.workspace_needs_save |= self.navigation.pan != previous;
                self.context.request_repaint();
            }
        }
        true
    }
    pub fn cancel_native_barrel_pointer(&mut self, id: u64) {
        self.barrel_router.cancel_pointer(id);
        if self.placement_drag == Some(id) {
            self.placement_drag = None;
        }
        if self
            .selection_transform
            .as_ref()
            .is_some_and(|drag| drag.pointer_id == id)
        {
            self.selection_transform = None;
            self.status = "Selection transform cancelled · pointer capture lost".into();
        }
    }
    pub fn cancel_native_barrel_actions(&mut self) {
        self.barrel_router.cancel_all();
        self.placement_drag = None;
        if self.selection_transform.take().is_some() {
            self.status = "Selection transform cancelled · pointer capture lost".into();
        }
        self.symmetry_origin_armed = false;
        self.symmetry_origin_pointer = None;
    }
    fn editing_pointer(
        &mut self,
        session: &mut CanvasSession,
        id: u64,
        phase: paint_input::Phase,
        client: [f64; 2],
    ) -> bool {
        use paint_input::Phase;
        if let Some(drag) = self.selection_transform.as_ref() {
            if drag.pointer_id != id {
                // A selected-pixel transform owns the pointer until
                // commit/cancel; another pen identity cannot paint through it.
                return true;
            }
            if phase == Phase::Cancel {
                let kind = drag.kind;
                self.selection_transform = None;
                self.status = "Selection transform cancelled · artwork unchanged".into();
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_SELECTION_TRANSFORM_CANCELLED: pointer");
                    if kind == SelectionTransformKind::Move {
                        crate::studio_log!("UI_TEST_SELECTION_DRAG_CANCELLED: pointer");
                    }
                }
                return true;
            }
            if matches!(phase, Phase::Move | Phase::Up) {
                let Some(mapping) = self.mapping else {
                    self.selection_transform = None;
                    self.status = "Selection transform cancelled · artwork unchanged".into();
                    return true;
                };
                let Some(position) = mapping
                    .routing_viewport()
                    .to_document(client)
                    .ok()
                    .map(|point| point.0)
                else {
                    self.selection_transform = None;
                    self.status = "Selection transform cancelled · invalid pointer position".into();
                    return true;
                };
                let document = session.live().project().state();
                let snap_rotation = self.context.input(|input| input.modifiers.shift);
                let Some(drag) = self.selection_transform.as_mut() else {
                    return true;
                };
                let Some(transform) = selection_transform_matrix(
                    drag.kind,
                    &drag.selection,
                    drag.origin,
                    position,
                    [document.width, document.height],
                    snap_rotation,
                ) else {
                    // Keep the last valid preview if an extreme pointer move
                    // would put part of the result outside the document.
                    if phase == Phase::Up {
                        self.selection_transform = None;
                        self.status =
                            "Selection transform cancelled · result exceeds document bounds".into();
                    }
                    return true;
                };
                drag.transform = transform;
                if phase == Phase::Up {
                    let drag = self
                        .selection_transform
                        .take()
                        .expect("active selection transform");
                    self.test_selection_handles_logged = false;
                    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                    if drag
                        .transform
                        .iter()
                        .zip(identity)
                        .all(|(actual, expected)| (actual - expected).abs() < 0.0001)
                    {
                        self.status = "Selection transform unchanged".into();
                        if self.test_path_dialog {
                            crate::studio_log!("UI_TEST_SELECTION_TRANSFORM_COMMITTED: unchanged");
                        }
                    } else {
                        let result = session
                            .live_mut()
                            .project_mut()
                            .transform_selection(drag.transform);
                        self.status = match result {
                            Ok(()) => {
                                if self.test_path_dialog {
                                    crate::studio_log!(
                                        "UI_TEST_SELECTION_TRANSFORM_COMMITTED: {:?} {:?}",
                                        drag.kind,
                                        drag.transform
                                    );
                                    if drag.kind == SelectionTransformKind::Move {
                                        crate::studio_log!(
                                            "UI_TEST_SELECTION_DRAG_COMMITTED: {:.2} {:.2}",
                                            drag.transform[4],
                                            drag.transform[5]
                                        );
                                    }
                                }
                                "Selection transform committed · Ctrl+Z to undo".into()
                            }
                            Err(error) => error.to_string(),
                        };
                    }
                }
                return true;
            }
            return true;
        }
        if self.tool == EditTool::Fill {
            if phase != Phase::Down
                || session.mode() != crate::interaction::Mode::Live
                || self.blocks_canvas()
                || self
                    .mapping
                    .is_none_or(|mapping| !mapping.contains_client(client))
                || self.reference_under_client(client)
                || self.floating_ui_under_client(client)
            {
                return false;
            }
            session.mouse(MouseEvent::Interrupted, 0);
            let result = session.live_mut().project_mut().fill_selection(false);
            self.status = match result {
                Ok(()) => "Fill applied to the current selection · Ctrl+Z to undo".into(),
                Err(error) => error.to_string(),
            };
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_FILL_TOOL_APPLIED: {}", self.status);
            }
            return true;
        }
        let quick_shape_tool = self.tool == EditTool::QuickShape;
        let shape_tool = matches!(
            self.tool,
            EditTool::ShapeLine
                | EditTool::ShapeRectangle
                | EditTool::ShapeEllipse
                | EditTool::QuickShape
        );
        let gradient_tool = self.tool == EditTool::Gradient;
        let vector_tool = self.tool == EditTool::VectorPath;
        if matches!(
            self.tool,
            EditTool::Brush | EditTool::Smudge | EditTool::ColorMix
        ) || session.mode() != crate::interaction::Mode::Live
            || self.blocks_canvas()
        {
            return false;
        }
        let captured = self.edit_pointer == Some(id);
        let floating_ui = self.floating_ui_under_client(client);
        if vector_tool && self.test_path_dialog {
            crate::studio_log!(
                "UI_TEST_VECTOR_POINTER_SAMPLE: {phase:?} {id} {:.2} {:.2} captured={captured} floating={floating_ui}",
                client[0],
                client[1]
            );
        }
        if floating_ui && !captured {
            return false;
        }
        let selection_tool = matches!(
            self.tool,
            EditTool::Rectangle | EditTool::Ellipse | EditTool::Lasso
        );
        let selected = selection_tool
            .then(|| session.live().project().state().selection.as_ref())
            .flatten();
        let transform_handle = self.mapping.and_then(|mapping| {
            selected.and_then(|selection| {
                selection_transform_handle_at(
                    mapping,
                    selection,
                    client,
                    self.context.pixels_per_point(),
                )
            })
        });
        let handle_in_window = transform_handle.is_some()
            && self
                .mapping
                .is_some_and(|mapping| mapping.contains_window_client(client))
            && !self.reference_under_client(client)
            && !self.floating_ui_under_client(client);
        let on_canvas = self.mapping.is_some_and(|m| m.contains_client(client))
            && !self.reference_under_client(client)
            && !self.floating_ui_under_client(client);
        if !on_canvas && !captured && !handle_in_window {
            return false;
        }
        if phase == Phase::Cancel && !captured {
            return on_canvas || handle_in_window;
        }
        if phase == Phase::Cancel {
            self.edit_pointer = None;
            self.edit_mapping = None;
            self.edit_points.clear();
            self.active_vector_smoothing = false;
            self.vector_drag_path = None;
            self.vector_drag_node = None;
            self.vector_drag_handle = None;
            if self.test_path_dialog && gradient_tool {
                crate::studio_log!("UI_TEST_GRADIENT_CANCELLED: pointer");
            }
            return true;
        }
        let pointer_mapping = if captured {
            self.edit_mapping.or(self.mapping)
        } else {
            self.mapping
        };
        let Some(mut position) = pointer_mapping
            .and_then(|m| m.routing_viewport().to_document(client).ok())
            .map(|p| p.0)
        else {
            return true;
        };
        if (shape_tool || gradient_tool || vector_tool) && captured {
            let size = session.live().project().state();
            position[0] = position[0].clamp(0.0, f64::from(size.width));
            position[1] = position[1].clamp(0.0, f64::from(size.height));
        } else if !on_canvas && !captured && !handle_in_window {
            self.edit_pointer = None;
            self.edit_points.clear();
            return true;
        }
        match phase {
            Phase::Down if self.edit_pointer.is_none() => {
                self.edit_mapping = self.mapping;
                self.test_shape_preview_bounds_logged = None;
                session.mouse(MouseEvent::Interrupted, 0);
                if self.tool == EditTool::Eyedropper {
                    match session.live().project().eyedropper(position) {
                        Ok(c) => session.live_mut().project_mut().brush.color = c,
                        Err(e) => self.status = e.to_string(),
                    }
                } else if vector_tool {
                    let hit_tolerance = self
                        .mapping
                        .and_then(|mapping| {
                            let origin = mapping.document_to_client([0.0, 0.0]).ok()?;
                            let unit = mapping.document_to_client([1.0, 0.0]).ok()?;
                            let pixels_per_document =
                                (unit[0] - origin[0]).hypot(unit[1] - origin[1]);
                            (pixels_per_document.is_finite() && pixels_per_document > 0.0)
                                .then_some(8.0 / pixels_per_document)
                        })
                        .unwrap_or(8.0);
                    let hit = session
                        .live()
                        .project()
                        .hit_test_vector_path(position, hit_tolerance);
                    let nearest_handle = self
                        .vector_node_editor
                        .filter(|(path_id, _, _)| self.selected_vector_path == Some(*path_id))
                        .and_then(|(path_id, anchor_index, _)| {
                            session
                                .live()
                                .project()
                                .state()
                                .layers
                                .iter()
                                .find_map(|layer| {
                                    layer
                                        .vector_paths
                                        .iter()
                                        .find(|path| path.id == path_id)
                                        .and_then(|path| {
                                            [VectorHandle::Incoming, VectorHandle::Outgoing]
                                                .into_iter()
                                                .filter_map(|handle| {
                                                    let point =
                                                        path.control_handle(anchor_index, handle)?;
                                                    let distance = (point[0] - position[0])
                                                        .hypot(point[1] - position[1]);
                                                    Some((handle, point, distance))
                                                })
                                                .min_by(|left, right| left.2.total_cmp(&right.2))
                                                .map(|(handle, point, distance)| {
                                                    (path_id, anchor_index, handle, point, distance)
                                                })
                                        })
                                })
                        });
                    let selected_handle =
                        nearest_handle.filter(|(_, _, _, _, distance)| *distance <= hit_tolerance);
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_VECTOR_POINTER_HIT: editor={:?} selected={:?} nearest={:?} handle={:?} path={hit:?} tolerance={hit_tolerance:.4} document={:.2} {:.2}",
                            self.vector_node_editor,
                            self.selected_vector_path,
                            nearest_handle.map(|(path_id, anchor, handle, _, distance)| {
                                (path_id, anchor, handle, distance)
                            }),
                            selected_handle.map(|(path_id, anchor, handle, _, distance)| {
                                (path_id, anchor, handle, distance)
                            }),
                            position[0],
                            position[1]
                        );
                    }
                    if let Some((path_id, anchor_index, handle, point, _)) = selected_handle {
                        self.selected_vector_path = Some(path_id);
                        self.vector_handle_editor = Some((path_id, anchor_index, handle));
                        self.edit_pointer = Some(id);
                        self.vector_drag_handle = Some((path_id, anchor_index, handle));
                        self.edit_points = vec![point, point];
                        self.status = format!(
                            "Vector {handle:?} handle selected · drag to adjust · Esc cancels"
                        );
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_VECTOR_HANDLE_DRAG_STARTED: {path_id} {anchor_index} {handle:?}"
                            );
                        }
                    } else if let Some(path_id) = hit {
                        if self.selected_vector_path != Some(path_id) {
                            self.vector_node_editor = None;
                            self.vector_handle_editor = None;
                            self.test_vector_node_rect_logged = false;
                        }
                        self.selected_vector_path = Some(path_id);
                        self.edit_pointer = Some(id);
                        let selected_anchor = self
                            .vector_node_editor
                            .filter(|(selected_id, _, _)| *selected_id == path_id)
                            .and_then(|_| {
                                session
                                    .live()
                                    .project()
                                    .state()
                                    .layers
                                    .iter()
                                    .find_map(|layer| {
                                        layer
                                            .vector_paths
                                            .iter()
                                            .find(|path| path.id == path_id)
                                            .map(|path| {
                                                path.anchor_points()
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(index, anchor)| {
                                                        let distance = (anchor[0] - position[0])
                                                            .hypot(anchor[1] - position[1]);
                                                        (index, anchor, distance)
                                                    })
                                                    .min_by(|left, right| {
                                                        left.2.total_cmp(&right.2)
                                                    })
                                            })
                                    })
                                    .flatten()
                                    .filter(|(_, _, distance)| *distance <= hit_tolerance)
                            });
                        if let Some((anchor_index, anchor, _)) = selected_anchor {
                            self.vector_node_editor = Some((path_id, anchor_index, anchor));
                            self.test_vector_node_rect_logged = false;
                            self.vector_drag_node = Some((path_id, anchor_index));
                            self.edit_points = vec![anchor, anchor];
                            self.status = format!(
                                "Vector anchor {} selected · drag to move · Esc cancels",
                                anchor_index + 1
                            );
                        } else {
                            self.vector_drag_path = Some(path_id);
                            self.edit_points = vec![position, position];
                            self.status = format!(
                                "Vector path {path_id} selected · drag to move · Esc cancels"
                            );
                        }
                        if self.test_path_dialog {
                            crate::studio_log!("UI_TEST_VECTOR_PATH_SELECTED: {path_id}");
                            crate::studio_log!(
                                "UI_TEST_VECTOR_SELECTION_EDITOR: vector_editor={} handle_editor={}",
                                self.vector_node_editor.is_some(),
                                self.vector_handle_editor.is_some()
                            );
                            if let Some((_, anchor_index, anchor)) = self.vector_node_editor {
                                crate::studio_log!(
                                    "UI_TEST_VECTOR_NODE_SELECTED: {path_id} {anchor_index} {:.2} {:.2}",
                                    anchor[0],
                                    anchor[1]
                                );
                            }
                        }
                    } else {
                        self.selected_vector_path = None;
                        self.vector_drag_path = None;
                        self.vector_drag_node = None;
                        self.vector_drag_handle = None;
                        self.vector_node_editor = None;
                        self.vector_handle_editor = None;
                        self.edit_pointer = Some(id);
                        self.edit_points = vec![position];
                        self.active_vector_smoothing = self.smooth_vector_paths;
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_VECTOR_SMOOTHING_CAPTURED: {}",
                                self.active_vector_smoothing
                            );
                        }
                        self.status = "Drawing editable vector path · Esc cancels".into();
                    }
                } else if selection_tool
                    && !session.live().active()
                    && let Some(selection) = session.live().project().state().selection.clone()
                    && session.live().project().state().layers.iter().any(|layer| {
                        layer.id == session.live().project().state().selected
                            && layer.visible
                            && !layer.locked
                    })
                    && let Some(kind) = transform_handle.or_else(|| {
                        selection
                            .contains(position)
                            .then_some(SelectionTransformKind::Move)
                    })
                {
                    let origin = match kind {
                        SelectionTransformKind::Scale => {
                            [selection.bounds()[2], selection.bounds()[3]]
                        }
                        SelectionTransformKind::Move | SelectionTransformKind::Rotate => position,
                    };
                    self.selection_transform = Some(SelectionTransformDrag {
                        pointer_id: id,
                        selection,
                        kind,
                        origin,
                        transform: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                    });
                    self.status = match kind {
                        SelectionTransformKind::Move => {
                            "Drag to move selected pixels · Esc cancels".into()
                        }
                        SelectionTransformKind::Scale => {
                            "Drag the selection handle to scale · Esc cancels".into()
                        }
                        SelectionTransformKind::Rotate => {
                            "Drag the selection handle to rotate · Shift snaps 15° · Esc cancels"
                                .into()
                        }
                    };
                    if self.test_path_dialog {
                        crate::studio_log!("UI_TEST_SELECTION_TRANSFORM_STARTED: {id} {kind:?}");
                    }
                } else {
                    self.edit_pointer = Some(id);
                    self.edit_points = if quick_shape_tool {
                        vec![position]
                    } else {
                        vec![position, position]
                    };
                }
            }
            Phase::Move | Phase::Up if captured => {
                if vector_tool {
                    if let Some((path_id, anchor_index, handle)) = self.vector_drag_handle {
                        self.edit_points[1] = position;
                        if phase == Phase::Move && self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_VECTOR_HANDLE_PREVIEW: {path_id} {anchor_index} {handle:?} {:.2} {:.2}",
                                position[0],
                                position[1]
                            );
                        }
                        if phase == Phase::Up {
                            let result = session.live_mut().project_mut().move_vector_path_handle(
                                path_id,
                                anchor_index,
                                handle,
                                position,
                            );
                            let result_debug = format!("{result:?}");
                            self.edit_pointer = None;
                            self.vector_drag_handle = None;
                            self.edit_points.clear();
                            self.status = match result {
                                Ok(()) => {
                                    format!("Vector {handle:?} handle moved · Ctrl+Z to undo")
                                }
                                Err(error) => error.to_string(),
                            };
                            if self.test_path_dialog {
                                let actual =
                                    session.live().project().state().layers.iter().find_map(
                                        |layer| {
                                            layer.vector_paths.iter().find_map(|path| {
                                                (path.id == path_id)
                                                    .then(|| {
                                                        path.control_handle(anchor_index, handle)
                                                    })
                                                    .flatten()
                                            })
                                        },
                                    );
                                crate::studio_log!(
                                    "UI_TEST_VECTOR_HANDLE_MOVED: {path_id} {anchor_index} {handle:?} {:.2} {:.2} result={result_debug} actual={actual:?} revision={} saved_revision={} dirty={}",
                                    position[0],
                                    position[1],
                                    session.live().project().revision,
                                    session.live().project().saved_revision,
                                    session.live().project().dirty()
                                );
                            }
                        }
                    } else if let Some((path_id, anchor_index)) = self.vector_drag_node {
                        self.edit_points[1] = position;
                        if phase == Phase::Up {
                            let result = session.live_mut().project_mut().move_vector_path_anchor(
                                path_id,
                                anchor_index,
                                position,
                            );
                            self.edit_pointer = None;
                            self.vector_drag_node = None;
                            self.vector_drag_handle = None;
                            self.edit_points.clear();
                            self.status = match result {
                                Ok(()) => {
                                    self.vector_node_editor =
                                        Some((path_id, anchor_index, position));
                                    format!(
                                        "Vector anchor {} moved · Ctrl+Z to undo",
                                        anchor_index + 1
                                    )
                                }
                                Err(error) => error.to_string(),
                            };
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_VECTOR_NODE_MOVED: {path_id} {anchor_index} {:.2} {:.2}",
                                    position[0],
                                    position[1]
                                );
                            }
                        }
                    } else if let Some(path_id) = self.vector_drag_path {
                        self.edit_points[1] = position;
                        if phase == Phase::Up {
                            let start = self.edit_points[0];
                            let delta = [position[0] - start[0], position[1] - start[1]];
                            let result = session
                                .live_mut()
                                .project_mut()
                                .translate_vector_path(path_id, delta);
                            self.edit_pointer = None;
                            self.vector_drag_path = None;
                            self.edit_points.clear();
                            self.status = match result {
                                Ok(()) => format!("Vector path {path_id} moved · Ctrl+Z to undo"),
                                Err(error) => error.to_string(),
                            };
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_VECTOR_PATH_MOVED: {path_id} {:.2} {:.2}",
                                    delta[0],
                                    delta[1]
                                );
                            }
                        }
                    } else {
                        match append_lasso_point(&mut self.edit_points, position) {
                            LassoAppend::LimitReached => {
                                self.edit_pointer = None;
                                self.edit_points.clear();
                                self.active_vector_smoothing = false;
                                self.status = "Vector path cancelled: limit is 1024 points".into();
                                return true;
                            }
                            LassoAppend::Unchanged | LassoAppend::Added => {}
                        }
                        if phase == Phase::Up {
                            let points = std::mem::take(&mut self.edit_points);
                            let smooth = self.active_vector_smoothing;
                            self.active_vector_smoothing = false;
                            self.edit_pointer = None;
                            let project = session.live_mut().project_mut();
                            let result = if smooth {
                                project.add_smoothed_vector_path(&points)
                            } else {
                                project.add_vector_path(&points)
                            };
                            self.status = match result {
                                Ok(path_id) => {
                                    self.selected_vector_path = Some(path_id);
                                    self.vector_node_editor = None;
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_VECTOR_PATH_CREATED: {path_id} {} smooth={smooth}",
                                            points.len(),
                                        );
                                        if let (Some(start), Some(end)) =
                                            (points.first(), points.last())
                                        {
                                            crate::studio_log!(
                                                "UI_TEST_VECTOR_PATH_GEOMETRY: {path_id} {} {} {} {}",
                                                start[0],
                                                start[1],
                                                end[0],
                                                end[1]
                                            );
                                        }
                                    }
                                    "Editable vector path created · Ctrl+Z to undo".into()
                                }
                                Err(error) => error.to_string(),
                            };
                        }
                    }
                } else if quick_shape_tool {
                    match append_lasso_point(&mut self.edit_points, position) {
                        LassoAppend::LimitReached => {
                            self.edit_pointer = None;
                            self.edit_points.clear();
                            self.status = "QuickShape cancelled: simplify the gesture to 1024 points or fewer".into();
                            return true;
                        }
                        LassoAppend::Unchanged | LassoAppend::Added => {}
                    }
                    if phase == Phase::Up {
                        let recognized = recognize_quick_shape(&self.edit_points);
                        self.edit_pointer = None;
                        self.edit_points.clear();
                        self.status = if let Some(shape) = recognized {
                            match session.live_mut().project_mut().draw_shape(
                                shape.kind,
                                shape.start,
                                shape.end,
                                self.shape_filled && shape.kind != ShapeKind::Line,
                            ) {
                                Ok(()) => {
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_QUICKSHAPE_COMMITTED: {:?} {:.2} {:.2} {:.2} {:.2}",
                                            shape.kind,
                                            shape.start[0],
                                            shape.start[1],
                                            shape.end[0],
                                            shape.end[1]
                                        );
                                    }
                                    format!(
                                        "QuickShape {:?} committed · Ctrl+Z to undo",
                                        shape.kind
                                    )
                                }
                                Err(error) => error.to_string(),
                            }
                        } else {
                            if self.test_path_dialog {
                                crate::studio_log!("UI_TEST_QUICKSHAPE_REJECTED: true");
                            }
                            "QuickShape not recognized · draw a straight line or close a line, rectangle or ellipse".into()
                        };
                    }
                } else if shape_tool {
                    let start = self.edit_points[0];
                    let position = self.constrain_shape_endpoint(start, position);
                    self.edit_points[1] = position;
                    if phase == Phase::Up {
                        let kind = match self.tool {
                            EditTool::ShapeLine => ShapeKind::Line,
                            EditTool::ShapeRectangle => ShapeKind::Rectangle,
                            EditTool::ShapeEllipse => ShapeKind::Ellipse,
                            _ => unreachable!("shape tool checked"),
                        };
                        let result = session.live_mut().project_mut().draw_shape(
                            kind,
                            start,
                            position,
                            self.shape_filled && kind != ShapeKind::Line,
                        );
                        self.edit_pointer = None;
                        self.edit_points.clear();
                        self.status = match result {
                            Ok(()) => {
                                if self.test_path_dialog {
                                    crate::studio_log!(
                                        "UI_TEST_SHAPE_COMMITTED: {kind:?} {:.2} {:.2} {:.2} {:.2}",
                                        start[0],
                                        start[1],
                                        position[0],
                                        position[1]
                                    );
                                }
                                format!("{kind:?} committed · Ctrl+Z to undo")
                            }
                            Err(error) => error.to_string(),
                        };
                    }
                } else if gradient_tool {
                    let start = self.edit_points[0];
                    self.edit_points[1] = position;
                    if phase == Phase::Up {
                        let result = session.live_mut().project_mut().draw_gradient(
                            self.gradient_kind,
                            start,
                            position,
                            self.gradient_end_color,
                        );
                        self.edit_pointer = None;
                        self.edit_points.clear();
                        self.status = match result {
                            Ok(()) => {
                                if self.test_path_dialog {
                                    crate::studio_log!(
                                        "UI_TEST_GRADIENT_COMMITTED: {:?} {:.2} {:.2} {:.2} {:.2}",
                                        self.gradient_kind,
                                        start[0],
                                        start[1],
                                        position[0],
                                        position[1]
                                    );
                                }
                                format!(
                                    "{:?} gradient applied · Ctrl+Z to undo",
                                    self.gradient_kind
                                )
                            }
                            Err(error) => error.to_string(),
                        };
                    }
                } else if self.tool == EditTool::Lasso {
                    if append_lasso_point(&mut self.edit_points, position)
                        == LassoAppend::LimitReached
                    {
                        self.edit_pointer = None;
                        self.edit_points.clear();
                        self.status =
                            "Lasso cancelled: simplify the outline to 1024 points or fewer".into();
                        return true;
                    }
                } else {
                    self.edit_points[1] = position;
                }
                if phase == Phase::Up && !shape_tool && !gradient_tool && !vector_tool {
                    self.test_selection_handles_logged = false;
                    let kind = match self.tool {
                        EditTool::Rectangle => SelectionKind::Rectangle,
                        EditTool::Ellipse => SelectionKind::Ellipse,
                        _ => SelectionKind::Lasso,
                    };
                    let result = Selection::new(kind, std::mem::take(&mut self.edit_points))
                        .and_then(|s| session.live_mut().project_mut().set_selection(Some(s)));
                    self.edit_pointer = None;
                    self.status = match result {
                        Ok(()) => "Selection ready: brush, fill, delete or transform".into(),
                        Err(e) => e.to_string(),
                    };
                    if self.test_path_dialog {
                        self.test_selection_bounds_logged = false;
                        crate::studio_log!(
                            "UI_TEST_SELECTION_COMMITTED: {} {}",
                            session.live().project().state().selection.is_some(),
                            self.status
                        );
                    }
                }
            }
            _ => {}
        }
        if phase == Phase::Up && self.edit_pointer.is_none() {
            self.edit_mapping = None;
        }
        true
    }

    fn constrain_shape_endpoint(&self, start: [f64; 2], mut end: [f64; 2]) -> [f64; 2] {
        if !self.context.input(|input| input.modifiers.shift) {
            return end;
        }
        match self.tool {
            EditTool::ShapeLine => {
                let delta = [end[0] - start[0], end[1] - start[1]];
                let length = delta[0].hypot(delta[1]);
                let quantum = std::f64::consts::FRAC_PI_4;
                let angle = (delta[1].atan2(delta[0]) / quantum).round() * quantum;
                end = [
                    start[0] + length * angle.cos(),
                    start[1] + length * angle.sin(),
                ];
            }
            EditTool::ShapeRectangle | EditTool::ShapeEllipse => {
                let delta = [end[0] - start[0], end[1] - start[1]];
                let side = delta[0].abs().max(delta[1].abs());
                end = [
                    start[0] + if delta[0] < 0.0 { -side } else { side },
                    start[1] + if delta[1] < 0.0 { -side } else { side },
                ];
            }
            _ => {}
        }
        let mapping = self.mapping.expect("shape tools require a canvas mapping");
        let [width, height] = mapping.document_size();
        end[0] = end[0].clamp(0.0, width);
        end[1] = end[1].clamp(0.0, height);
        end
    }

    fn toggle_vector_anchor_editor(&mut self, path_id: u64, session: &CanvasSession) -> bool {
        let start = session
            .live()
            .project()
            .state()
            .layers
            .iter()
            .find_map(|layer| {
                layer
                    .vector_paths
                    .iter()
                    .find(|path| path.id == path_id)
                    .map(|path| path.start)
            });
        let Some(start) = start else {
            self.status = "Select a vector path before editing anchors".into();
            return false;
        };
        self.selected_vector_path = Some(path_id);
        let editing = self
            .vector_node_editor
            .is_some_and(|(editor_path, _, _)| editor_path == path_id);
        self.vector_node_editor = (!editing).then_some((path_id, 0, start));
        self.vector_handle_editor = None;
        self.test_vector_node_rect_logged = false;
        self.status = if editing {
            "Vector anchor editing closed".into()
        } else {
            "Vector anchors visible · select an anchor to edit its Bézier handles".into()
        };
        if self.test_path_dialog {
            crate::studio_log!("UI_TEST_VECTOR_NODE_EDITING: {} {}", path_id, !editing);
        }
        true
    }
    pub fn tool_shortcut(&mut self, key: char, session: &mut CanvasSession) {
        session.mouse(MouseEvent::Interrupted, 0);
        self.edit_pointer = None;
        self.edit_mapping = None;
        self.edit_points.clear();
        self.active_vector_smoothing = false;
        self.vector_drag_path = None;
        self.vector_drag_node = None;
        self.vector_drag_handle = None;
        self.selection_transform = None;
        if key == 'y' {
            self.symmetry_panel_open = !self.symmetry_panel_open;
            if !self.symmetry_panel_open {
                self.symmetry_origin_armed = false;
            }
            if self.test_path_dialog {
                crate::studio_log!(
                    "UI_TEST_SYMMETRY_PANEL_TOGGLED: {}",
                    self.symmetry_panel_open
                );
            }
            return;
        }
        if key == 'h' {
            if self.tool != EditTool::VectorPath {
                return;
            }
            if let Some(path_id) = self.selected_vector_path {
                let before = self
                    .vector_node_editor
                    .is_some_and(|(id, _, _)| id == path_id);
                let changed = self.toggle_vector_anchor_editor(path_id, session);
                if self.test_path_dialog && changed {
                    crate::studio_log!("UI_TEST_VECTOR_NODE_SHORTCUT: {} {}", path_id, !before);
                }
            } else {
                self.status = "Select a vector path before editing anchors".into();
            }
            return;
        }
        self.symmetry_origin_armed = false;
        if key == 'c' {
            self.select_inspector_tab(crate::workspace::InspectorTab::Color);
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_INSPECTOR_SHORTCUT: Color");
            }
            return;
        }
        if key == '0' {
            self.navigation = Default::default();
            self.workspace_needs_save = true;
            return;
        }
        self.tool = match key {
            's' => EditTool::Smudge,
            'x' => EditTool::ColorMix,
            'm' => EditTool::Rectangle,
            'e' => EditTool::Ellipse,
            'k' => EditTool::Lasso,
            'i' => EditTool::Eyedropper,
            'l' => EditTool::ShapeLine,
            'r' => EditTool::ShapeRectangle,
            'o' => EditTool::ShapeEllipse,
            'q' => EditTool::QuickShape,
            'g' => EditTool::Gradient,
            'v' => EditTool::VectorPath,
            _ => EditTool::Brush,
        };
        if self.tool == EditTool::Brush && session.live().project().brush.kind == BrushKind::Eraser
        {
            let project = session.live_mut().project_mut();
            self.set_brush_preset(&mut project.brush, self.last_non_eraser_brush);
        }
        if self.tool == EditTool::VectorPath {
            self.select_inspector_tab(crate::workspace::InspectorTab::Edit);
        }
        if self.tool != EditTool::VectorPath {
            self.vector_node_editor = None;
        }
        if self.tool != EditTool::Brush {
            self.mask_editing_layer = None;
        }
        let editing_mask =
            self.mask_editing_layer == Some(session.live().project().state().selected);
        let stroke_mode = stroke_mode_for_tool(self.tool, self.color_mix_strength, editing_mask);
        session.live_mut().set_stroke_mode(stroke_mode);
        if matches!(
            self.tool,
            EditTool::ShapeLine
                | EditTool::ShapeRectangle
                | EditTool::ShapeEllipse
                | EditTool::QuickShape
                | EditTool::VectorPath
                | EditTool::Gradient
        ) {
            self.brush_flyout_open = false;
            self.color_flyout_open = false;
        }
        if self.test_path_dialog {
            crate::studio_log!("UI_TEST_ACTIVE_TOOL: {:?}", self.tool);
        }
    }
    pub fn adjust_brush_size(&mut self, increase: bool, fine: bool, session: &mut CanvasSession) {
        let brush = &mut session.live_mut().project_mut().brush;
        brush.size = brush_size_after_shortcut(brush.size, increase, fine);
        self.status = format!("Brush size {:.1} px", brush.size);
        if self.test_path_dialog {
            crate::studio_log!("UI_TEST_BRUSH_SIZE: {:.3}", brush.size);
        }
    }
    fn remember(&mut self, path: &std::path::Path) {
        let result = self.recent.remember(path).and_then(|_| {
            self.recent_path
                .as_ref()
                .ok_or(paint_document::PaintError::Invalid)
                .and_then(|p| self.recent.save(p))
        });
        if let Err(e) = result {
            self.status = format!("Artwork file succeeded; recent-list update failed: {e}");
        }
        self.recent_cards = recent_project_cards(
            &self.recent,
            &self.context,
            self.thumbnail_directory.as_deref(),
        );
    }
    fn cache_home_thumbnail(&mut self, path: &std::path::Path, engine: &Engine) {
        if let Some(directory) = &self.thumbnail_directory
            && let Err(error) = crate::home_thumbnails::save(directory, path, engine)
        {
            self.status = format!("Artwork saved; Home preview was not cached: {error}");
        }
    }
    pub fn project_label(&self) -> String {
        self.store
            .as_ref()
            .and_then(|s| s.path.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into())
    }
    pub fn test_prompt_label(&self) -> Option<&'static str> {
        if !self.test_path_dialog {
            None
        } else if self.manual_file_dialog {
            Some("TEST FILE PICKER")
        } else if self.new_dialog {
            Some("TEST NEW DOCUMENT")
        } else {
            None
        }
    }
    pub fn blocks_canvas(&self) -> bool {
        self.welcome
            || self.new_dialog
            || self.picker.is_some()
            || self.manual_file_dialog
            || self.confirm.is_some()
            || self.close_requested
            || self.recovery_manager
            || self.cleanup.is_some()
    }
    fn select_inspector_tab(&mut self, tab: crate::workspace::InspectorTab) {
        self.show_controls = true;
        self.inspector_tab = tab;
        self.brush_flyout_open = false;
        self.layers_flyout_open = false;
        self.color_flyout_open = false;
        self.workspace_needs_save = true;
    }
    pub fn shortcut(&mut self, key: char, session: &mut CanvasSession) {
        session.mouse(MouseEvent::Interrupted, 0);
        self.symmetry_origin_armed = false;
        self.symmetry_origin_pointer = None;
        if key == 'b' {
            self.select_inspector_tab(crate::workspace::InspectorTab::Brush);
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_INSPECTOR_SHORTCUT: Brush");
            }
            return;
        }
        if key == 'l' {
            self.select_inspector_tab(crate::workspace::InspectorTab::Layers);
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_INSPECTOR_SHORTCUT: Layers");
            }
            return;
        }
        if key == 'i' {
            self.show_controls = !self.show_controls;
            if self.show_controls {
                self.brush_flyout_open = false;
                self.layers_flyout_open = false;
                self.color_flyout_open = false;
            }
            self.workspace_needs_save = true;
            return;
        }
        if key == 'g' {
            if self.recovery_manager {
                self.recovery_manager = false;
                if self.recovery_manager_from_home {
                    self.welcome = true;
                }
                self.recovery_manager_from_home = false;
            } else {
                self.recovery_files = paint_document::recovery::directory()
                    .map(|directory| paint_document::recovery::available(&directory))
                    .unwrap_or_default();
                self.recovery_preview = None;
                self.recovery_manager = true;
                self.recovery_manager_from_home = false;
            }
            return;
        }
        if key == 't' || key == 'u' {
            self.path = PathBuf::from(&self.path)
                .with_extension("rplbrush")
                .to_string_lossy()
                .into();
            self.picker = Some(if key == 't' {
                FileRequest::SaveBrush
            } else {
                FileRequest::LoadBrush
            });
            return;
        }
        if key == 'v' {
            if let Some(path) = self.recovery_files.first().cloned() {
                if session.live().project().dirty() {
                    self.confirm = Some(Action::Recover(path));
                } else if let Err(e) = self.execute(Action::Recover(path), session) {
                    self.status = e.to_string();
                }
            } else {
                self.status = "No inactive recovery checkpoints found".into();
            }
            return;
        }
        if key == 'o' || key == 'a' {
            self.picker = Some(if key == 'a' {
                FileRequest::ImportOra
            } else {
                FileRequest::OpenProject
            });
            return;
        }
        if key == 'n' {
            self.new_from_welcome = self.welcome;
            self.welcome = false;
            self.new_dialog = true;
            return;
        }
        if key == 'j' {
            if let Err(error) = self.execute(Action::Add, session) {
                self.status = error.to_string();
            }
            if self.test_path_dialog {
                crate::studio_log!(
                    "UI_TEST_LAYERS_ADDED: {}",
                    session.live().project().state().layers.len()
                );
            }
            self.select_inspector_tab(crate::workspace::InspectorTab::Layers);
            return;
        }
        if key == 'q' {
            self.path = PathBuf::from(&self.path)
                .with_extension("ora")
                .to_string_lossy()
                .into();
        }
        if key == 'r' {
            self.path = PathBuf::from(&self.path)
                .with_extension("svg")
                .to_string_lossy()
                .into();
        }
        if key == 'e' {
            self.path = PathBuf::from(&self.path)
                .with_extension("png")
                .to_string_lossy()
                .into();
        }
        let action = match key {
            'z' => Action::Undo,
            'y' => Action::Redo,
            's' => Action::Save,
            'e' => Action::Export,
            'q' => Action::ExportOra,
            'r' => Action::ExportSvg,
            'f' => Action::Fill(false),
            'd' => Action::Deselect,
            'x' => Action::Fill(true),
            _ => return,
        };
        if let Err(e) = self.execute(action, session) {
            self.status = e.to_string();
        }
    }

    /// Dismiss the top contextual panel before Escape can close the application.
    pub fn dismiss_flyout(&mut self) -> bool {
        if let Some(drag) = self.selection_transform.take() {
            self.status = "Selection transform cancelled · artwork unchanged".into();
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_SELECTION_TRANSFORM_CANCELLED: escape");
                if drag.kind == SelectionTransformKind::Move {
                    crate::studio_log!("UI_TEST_SELECTION_DRAG_CANCELLED: escape");
                }
            }
            return true;
        }
        if self.symmetry_origin_armed || self.symmetry_origin_pointer.is_some() {
            self.symmetry_origin_armed = false;
            self.symmetry_origin_pointer = None;
            self.status = "Symmetry origin placement cancelled".into();
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_SYMMETRY_ORIGIN_CANCELLED: escape");
            }
            return true;
        }
        if egui::Popup::is_any_open(&self.context) {
            egui::Popup::close_all(&self.context);
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_ESCAPE_DISMISSED: menu");
            }
            return true;
        }
        if self.recovery_manager {
            self.recovery_manager = false;
            self.recovery_manager_from_home = false;
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_ESCAPE_DISMISSED: recovery-manager");
            }
            return true;
        }
        if self.edit_pointer.take().is_some() {
            self.edit_mapping = None;
            self.edit_points.clear();
            self.active_vector_smoothing = false;
            self.vector_drag_path = None;
            self.vector_drag_node = None;
            self.vector_drag_handle = None;
            self.status = if self.tool == EditTool::Gradient {
                "Gradient preview cancelled".into()
            } else if self.tool == EditTool::VectorPath {
                "Vector path preview cancelled".into()
            } else {
                "Shape preview cancelled".into()
            };
            if self.test_path_dialog {
                if self.tool == EditTool::Gradient {
                    crate::studio_log!("UI_TEST_GRADIENT_CANCELLED: escape");
                } else if self.tool == EditTool::VectorPath {
                    crate::studio_log!("UI_TEST_VECTOR_PATH_CANCELLED: escape");
                } else {
                    crate::studio_log!("UI_TEST_SHAPE_CANCELLED");
                }
            }
            return true;
        }
        let dismissed = if self.brush_flyout_open {
            self.brush_flyout_open = false;
            "brush"
        } else if self.color_flyout_open {
            self.color_flyout_open = false;
            "color"
        } else if self.layers_flyout_open {
            self.layers_flyout_open = false;
            "layers"
        } else if self.show_controls {
            self.show_controls = false;
            "workspace controls"
        } else {
            "none"
        };
        if dismissed != "none" {
            self.workspace_needs_save = true;
        }
        if self.test_path_dialog {
            crate::studio_log!("UI_TEST_ESCAPE_DISMISSED: {dismissed}");
        }
        dismissed != "none"
    }
    pub fn preserve(&self, session: &CanvasSession) -> Result<(), Failure> {
        if session.live().project().dirty() {
            if let Some(r) = &self.recovery {
                r.flush(session.live().project().state().clone())?;
            } else {
                return Err(
                    "Cannot preserve unsaved artwork: recovery unavailable; save the project first"
                        .into(),
                );
            }
        }
        Ok(())
    }
    pub fn requires_close_save(&self, session: &CanvasSession) -> bool {
        !self.welcome && (session.live().project().dirty() || self.store.is_none())
    }
    /// Persist artwork before normal close. A conflict/failure leaves the window
    /// open so the user can retry, choose Save As, or cancel.
    pub fn save_for_close(&mut self, session: &mut CanvasSession) -> Result<(), Failure> {
        let revision = session.live().project().revision;
        let kind = if self.store.is_some() {
            "named-project"
        } else {
            "untitled-draft"
        };
        crate::studio_log!("CLOSE_SAVE_STARTED: kind={kind} revision={revision}");
        if self.store.is_some() {
            self.execute(Action::Save, session)?;
        } else {
            let directory = crate::drafts::directory().map_err(|error| {
                std::io::Error::other(format!("Could not locate local draft storage: {error}"))
            })?;
            let (store, path) = {
                let project = session.live_mut().project_mut();
                project.sync_brush_settings();
                let state = project.state().clone();
                let (store, path) = crate::drafts::create_in(&state, &self.new_name, &directory)
                    .map_err(|error| {
                        std::io::Error::other(crate::drafts::close_save_error(&directory, &error))
                    })?;
                project.saved_revision = project.revision;
                (store, path)
            };
            self.path = path.to_string_lossy().into_owned();
            self.status = format!(
                "Draft saved locally: {}",
                crate::drafts::display_name(&path)
            );
            self.store = Some(store);
            self.drafts = crate::drafts::list();
            self.drafts_page = 0;
        }
        self.close_ready = true;
        self.close_requested = false;
        self.close_save_error = None;
        crate::studio_log!("CLOSE_SAVE_COMPLETE: kind={kind} revision={revision}");
        Ok(())
    }
    pub fn mark_close_save_failed(&mut self, error: impl std::fmt::Display) {
        let error = error.to_string();
        crate::studio_log!("CLOSE_SAVE_FAILED: {error}");
        self.status = format!("Automatic save failed: {error}");
        self.close_save_error = Some(error);
        self.close_requested = true;
    }
    pub fn needs_autosave(&self, session: &CanvasSession) -> bool {
        self.autosave_deadline(session)
            .is_some_and(|deadline| Instant::now() >= deadline)
    }
    pub fn autosave_deadline(&self, session: &CanvasSession) -> Option<Instant> {
        let project = session.live().project();
        (self.recovery.is_some()
            && !session.live().active()
            && project.dirty()
            && self.last_submitted != project.revision)
            .then(|| self.autosave_schedule.deadline())
            .flatten()
    }
    pub fn recovery_save_pending(&self) -> bool {
        self.recovery_saving
    }
    fn persist_workspace(&self) -> Result<(), String> {
        let Some(path) = &self.preferences_path else {
            return Err("Workspace preference directory is unavailable".into());
        };
        let mut preferences = crate::workspace::WorkspacePreferences {
            dark_theme: self.appearance_mode.is_dark(self.system_dark),
            appearance_mode: Some(self.appearance_mode),
            accent_scheme: self.accent_scheme,
            custom_accent_rgb: self.custom_accent_rgb,
            brush_panel_width: self.brush_panel_width,
            show_controls: self.show_controls,
            references_pinned: self.references_pinned,
            reference_pip_position: self.reference_pip_position,
            references: self
                .references
                .iter()
                .map(|reference| reference.layout.clone())
                .collect(),
            new_document: crate::workspace::NewDocumentPreferences {
                width: self.new_width,
                height: self.new_height,
                dpi: self.new_dpi,
                unit: self.new_unit,
                background: self.new_background,
                transparent: self.new_transparent,
            },
            recent_document_sizes: self.recent_document_sizes.clone(),
            recent_brush_colors: self.recent_brush_colors.clone(),
            saved_color_swatches: self.saved_color_swatches.clone(),
            favorite_brushes: self.favorite_brushes.clone(),
            color_mix_strength: self.color_mix_strength,
            smooth_vector_paths: self.smooth_vector_paths,
            symmetry: self.symmetry,
            barrel_action: self.barrel_action,
            canvas_zoom: self.navigation.zoom,
            canvas_pan: self.navigation.pan,
            inspector_tab: self.inspector_tab,
            high_contrast: self.high_contrast,
            reduced_motion: self.reduced_motion,
            ui_scale: self.ui_scale,
            palette_dock: self.palette_dock,
            // Keep legacy workspace state intact; the compact grouped rail no
            // longer uses this preference to choose a presentation mode.
            palette_collapsed: self.palette_collapsed,
            handedness: self.handedness,
            palette_position: self.palette_position,
            layers_flyout_position: self.layers_flyout_position,
            layers_flyout_size: self.layers_flyout_size,
            brush_flyout_position: self.brush_flyout_position,
            color_flyout_position: self.color_flyout_position,
            workspace_controls_position: self.workspace_controls_position,
            workspace_controls_size: self.workspace_controls_size,
            inspector_width: self.inspector_width,
            inspector_width_customized: self.inspector_width_customized,
            compact_inspector_position: self.compact_inspector_position,
            compact_inspector_size: self.compact_inspector_size,
            ..Default::default()
        };
        if self.test_path_dialog {
            crate::studio_log!(
                "UI_TEST_WORKSPACE_SAVE: references={}",
                preferences.references.len()
            );
        }
        if !preferences.validate() {
            return Err("Workspace preferences failed validation".into());
        }
        let bytes = serde_json::to_vec_pretty(&preferences).map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temporary = path.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&temporary, bytes).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&temporary, path).map_err(|e| e.to_string())
    }
    fn widgets(
        &mut self,
        ctx: &egui::Context,
        session: &mut CanvasSession,
        actions: &mut Vec<Action>,
        central: &mut egui::Rect,
        approved: &mut bool,
    ) {
        let mut workspace_changed = self.workspace_needs_save
            && self.touch_routes.active_target().is_none()
            && self.pan_cursor.is_none();
        if workspace_changed {
            self.workspace_needs_save = false;
        }
        // At very narrow logical viewports the 150% tool rail is taller than
        // the canvas-only strip and is anchored against the full window edge.
        // Reserve its width in the application chrome so the rail cannot sit
        // over the menu actions or brush controls in that constrained mode.
        let compact_toolbar_chrome_gutter = {
            let viewport = ctx.content_rect();
            if viewport.width() < 500.0 && viewport.height() < 400.0 {
                // The compact 150% rail ends at 76.5 points; 78 points leaves
                // a small clear gap while preserving enough room for every
                // application-menu target on a 640-point physical window.
                78.0
            } else {
                0.0
            }
        };
        if !self.welcome {
            egui::TopBottomPanel::top("document tools").show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if compact_toolbar_chrome_gutter > 0.0 {
                        ui.add_space(compact_toolbar_chrome_gutter);
                        crate::ui_tokens::brand_wordmark(ui, 12.0);
                        ui.spacing_mut().item_spacing.x = 0.0;
                    } else {
                        crate::ui_tokens::brand_wordmark(ui, 18.0);
                    }
                    ui.separator();
                    egui::MenuBar::new().ui(ui, |ui| {
                        let file_menu = ui.menu_button("File", |ui| {
                            let max_height = (ctx.content_rect().height() - 72.0).max(140.0);
                            egui::ScrollArea::vertical()
                                .id_salt("studio-file-menu-scroll")
                                .max_height(max_height)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                            if ui.button("New document…     Ctrl+N").clicked() {
                                self.new_from_welcome = false;
                                self.new_dialog = true;
                                ui.close();
                            }
                            if crate::studio_icons::menu_button(
                                ui,
                                crate::studio_icons::Icon::Open,
                                "Open project…     Ctrl+O",
                            )
                            .clicked()
                            {
                                self.picker_from_welcome = false;
                                self.picker = Some(FileRequest::OpenProject);
                                ui.close();
                            }
                            ui.separator();
                            if crate::studio_icons::menu_button(
                                ui,
                                crate::studio_icons::Icon::Save,
                                "Save     Ctrl+S",
                            )
                            .clicked()
                            {
                                actions.push(Action::Save);
                                ui.close();
                            }
                            if ui.button("Save As…").clicked() {
                                self.picker = Some(FileRequest::SaveProjectAs);
                                ui.close();
                            }
                            ui.menu_button("Import", |ui| {
                                if ui.button("Place image (PNG/JPEG)…").clicked() {
                                    self.picker = Some(FileRequest::PlaceImage);
                                    ui.close();
                                }
                                if ui.button("OpenRaster project…").clicked() {
                                    self.picker = Some(FileRequest::ImportOra);
                                    ui.close();
                                }
                                if ui.button("Reference images…").clicked() {
                                    self.picker = Some(FileRequest::AddReferences);
                                    ui.close();
                                }
                            });
                            ui.menu_button("Export", |ui| {
                                if ui.button("PNG image…     Ctrl+E").clicked() {
                                    self.path = PathBuf::from(&self.path)
                                        .with_extension("png")
                                        .to_string_lossy()
                                        .into();
                                    self.picker = Some(FileRequest::ExportPng);
                                    ui.close();
                                }
                                if ui.button("OpenRaster project…     Ctrl+Shift+E").clicked() {
                                    self.path = PathBuf::from(&self.path)
                                        .with_extension("ora")
                                        .to_string_lossy()
                                        .into();
                                    self.picker = Some(FileRequest::ExportOra);
                                    ui.close();
                                }
                                if ui.button("SVG vector paths only…").clicked() {
                                    self.path = PathBuf::from(&self.path)
                                        .with_extension("svg")
                                        .to_string_lossy()
                                        .into();
                                    self.picker = Some(FileRequest::ExportSvg);
                                    ui.close();
                                }
                            });
                            ui.separator();
                            if ui.button("Load brush preset…     Ctrl+Alt+B").clicked() {
                                self.path = PathBuf::from(&self.path)
                                    .with_extension("rplbrush")
                                    .to_string_lossy()
                                    .into();
                                self.picker = Some(FileRequest::LoadBrush);
                                ui.close();
                            }
                            if ui.button("Save brush preset…     Ctrl+Shift+B").clicked() {
                                self.path = PathBuf::from(&self.path)
                                    .with_extension("rplbrush")
                                    .to_string_lossy()
                                    .into();
                                self.picker = Some(FileRequest::SaveBrush);
                                ui.close();
                            }
                            if !self.recent.paths.is_empty() {
                                ui.menu_button("Recent projects", |ui| {
                                    for path in self.recent.paths.clone().into_iter().take(8) {
                                        let label =
                                            path.file_name().unwrap_or_default().to_string_lossy();
                                        if ui
                                            .button(label)
                                            .on_hover_text(path.display().to_string())
                                            .clicked()
                                        {
                                            actions.push(Action::Recent(path));
                                            ui.close();
                                        }
                                    }
                                });
                            }
                            let recovery = ui.button("Recovery manager…");
                            if self.test_path_dialog {
                                let rect = recovery.rect;
                                if recovery.has_focus() {
                                    crate::studio_log!(
                                        "UI_TEST_RECOVERY_MENU_ITEM_FOCUSED: {:.1} {:.1} {:.1} {:.1}",
                                        rect.left(), rect.top(), rect.width(), rect.height()
                                    );
                                }
                                let marker = [
                                    (rect.left() * 100.0).round() as i32,
                                    (rect.top() * 100.0).round() as i32,
                                    (rect.width() * 100.0).round() as i32,
                                    (rect.height() * 100.0).round() as i32,
                                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                                ];
                                if self.test_file_menu_bottom_rect != Some(marker) {
                                    self.test_file_menu_bottom_rect = Some(marker);
                                    let visible = rect.intersect(ui.clip_rect()).height();
                                    crate::studio_log!(
                                        "UI_TEST_FILE_MENU_BOTTOM_RECT: {:.1} {:.1} {:.1} {:.1} visible={:.1} scale={:.2}",
                                        rect.left(), rect.top(), rect.width(), rect.height(),
                                        visible, ctx.pixels_per_point()
                                    );
                                }
                            }
                            if recovery.clicked() {
                                self.recovery_files = paint_document::recovery::directory()
                                    .map(|directory| {
                                        paint_document::recovery::available(&directory)
                                    })
                                    .unwrap_or_default();
                                self.recovery_preview = None;
                                self.recovery_manager = true;
                                self.recovery_manager_from_home = false;
                                ui.close();
                            }
                                });
                        });
                        if self.test_path_dialog {
                            let rect = file_menu.response.rect;
                            crate::studio_log!(
                                "UI_TEST_FILE_MENU_LABEL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                rect.left(), rect.top(), rect.width(), rect.height(),
                                ctx.pixels_per_point()
                            );
                        }
                        ui.menu_button("Edit", |ui| {
                            if crate::studio_icons::menu_button_enabled(
                                ui,
                                crate::studio_icons::Icon::Undo,
                                "Undo     Ctrl+Z",
                                session.live().project().undo_count() > 0,
                            )
                            .clicked()
                            {
                                actions.push(Action::Undo);
                                ui.close();
                            }
                            if crate::studio_icons::menu_button_enabled(
                                ui,
                                crate::studio_icons::Icon::Redo,
                                "Redo     Ctrl+Y",
                                session.live().project().redo_count() > 0,
                            )
                            .clicked()
                            {
                                actions.push(Action::Redo);
                                ui.close();
                            }
                            ui.separator();
                            if crate::studio_icons::menu_button(
                                ui,
                                crate::studio_icons::Icon::Deselect,
                                "Deselect     Ctrl+D",
                            )
                            .clicked()
                            {
                                actions.push(Action::Deselect);
                                ui.close();
                            }
                            if crate::studio_icons::menu_button(
                                ui,
                                crate::studio_icons::Icon::Fill,
                                "Fill selection     Ctrl+F",
                            )
                            .clicked()
                            {
                                actions.push(Action::Fill(false));
                                ui.close();
                            }
                            if crate::studio_icons::menu_button(
                                ui,
                                crate::studio_icons::Icon::Eraser,
                                "Erase selection     Ctrl+X",
                            )
                            .clicked()
                            {
                                actions.push(Action::Fill(true));
                                ui.close();
                            }
                        });
                        ui.menu_button("Image", |ui| {
                            if ui.button("Crop to selection").clicked() {
                                actions.push(Action::Crop);
                                ui.close();
                            }
                        });
                        ui.menu_button("Layer", |ui| {
                            if ui.button("New layer").clicked() {
                                actions.push(Action::Add);
                                ui.close();
                            }
                            if ui.button("Duplicate selected layer").clicked() {
                                actions.push(Action::Duplicate);
                                ui.close();
                            }
                            if ui.button("Delete selected layer").clicked() {
                                actions.push(Action::Delete);
                                ui.close();
                            }
                            if ui.button("Clear selected layer").clicked() {
                                actions.push(Action::Clear);
                                ui.close();
                            }
                        });
                        let view_menu = ui.menu_button("View", |ui| {
                            ui.label("Appearance");
                            for (mode, label) in [
                                (crate::workspace::AppearanceMode::Dark, "Dark"),
                                (crate::workspace::AppearanceMode::Light, "Light"),
                                (
                                    crate::workspace::AppearanceMode::FollowSystem,
                                    "Follow System",
                                ),
                            ] {
                                workspace_changed |= ui
                                    .selectable_value(&mut self.appearance_mode, mode, label)
                                    .changed();
                            }
                            ui.separator();
                            ui.label("Windows S Pen barrel button");
                            for (action, label) in [
                                (crate::barrel::BarrelAction::Eraser, "Hold for Eraser"),
                                (crate::barrel::BarrelAction::Eyedropper, "Hold for Eyedropper"),
                                (crate::barrel::BarrelAction::Pan, "Hold to Pan"),
                                (crate::barrel::BarrelAction::Disabled, "Disabled"),
                            ] {
                                workspace_changed |= ui
                                    .selectable_value(&mut self.barrel_action, action, label)
                                    .changed();
                            }
                            ui.separator();
                            ui.label("Accent color");
                            egui::ComboBox::from_id_salt("studio accent scheme")
                                .selected_text(match self.accent_scheme {
                                    crate::workspace::AccentScheme::Violet => "Violet",
                                    crate::workspace::AccentScheme::Blue => "Blue",
                                    crate::workspace::AccentScheme::Teal => "Teal",
                                    crate::workspace::AccentScheme::Coral => "Coral",
                                    crate::workspace::AccentScheme::Green => "Green",
                                    crate::workspace::AccentScheme::Neutral => "Neutral",
                                    crate::workspace::AccentScheme::Custom => "Custom",
                                })
                                .show_ui(ui, |ui| {
                                    for (scheme, label) in [
                                        (crate::workspace::AccentScheme::Violet, "Violet"),
                                        (crate::workspace::AccentScheme::Blue, "Blue"),
                                        (crate::workspace::AccentScheme::Teal, "Teal"),
                                        (crate::workspace::AccentScheme::Coral, "Coral"),
                                        (crate::workspace::AccentScheme::Green, "Green"),
                                        (crate::workspace::AccentScheme::Neutral, "Neutral"),
                                        (crate::workspace::AccentScheme::Custom, "Custom HEX…"),
                                    ] {
                                        workspace_changed |= ui
                                            .selectable_value(
                                                &mut self.accent_scheme,
                                                scheme,
                                                label,
                                            )
                                            .changed();
                                    }
                                });
                            if self.accent_scheme == crate::workspace::AccentScheme::Custom
                                && self.custom_accent_rgb.is_none()
                            {
                                self.custom_accent_rgb = Some([0xA7, 0x8B, 0xFA]);
                                workspace_changed = true;
                            }
                            if self.accent_scheme == crate::workspace::AccentScheme::Custom {
                                ui.horizontal(|ui| {
                                    ui.label("HEX");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.custom_accent_hex)
                                            .char_limit(7)
                                            .desired_width(88.0),
                                    );
                                    let preview = crate::color_controls::parse_hex_rgb(
                                        &self.custom_accent_hex,
                                    )
                                    .or(self.custom_accent_rgb)
                                    .unwrap_or([0xA7, 0x8B, 0xFA]);
                                    let (preview_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(24.0, 24.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().rect_filled(
                                        preview_rect.shrink(2.0),
                                        4.0,
                                        egui::Color32::from_rgb(preview[0], preview[1], preview[2]),
                                    );
                                    ui.painter().rect_stroke(
                                        preview_rect.shrink(2.0),
                                        4.0,
                                        ui.visuals().widgets.noninteractive.bg_stroke,
                                        egui::StrokeKind::Inside,
                                    );
                                    if ui.button("Apply").clicked() {
                                        if let Some(color) = crate::color_controls::parse_hex_rgb(
                                            &self.custom_accent_hex,
                                        ) {
                                            self.custom_accent_rgb = Some(color);
                                            workspace_changed = true;
                                            self.status = "Studio accent updated".into();
                                        } else {
                                            self.status =
                                                "Enter a six-digit accent such as #C55CFF".into();
                                        }
                                    }
                                });
                            }
                            ui.separator();
                            workspace_changed |= ui
                                .checkbox(&mut self.high_contrast, "High contrast controls")
                                .changed();
                            workspace_changed |= ui
                                .checkbox(&mut self.reduced_motion, "Reduce interface motion")
                                .changed();
                            ui.label("Interface size");
                            let mut scale_slider_response = None;
                            ui.horizontal(|ui| {
                                let slider = ui.add_sized(
                                    [152.0, 44.0],
                                    egui::Slider::new(&mut self.ui_scale, 0.8..=1.6)
                                        .show_value(false),
                                );
                                ui.label(format!("{:.0}%", self.ui_scale * 100.0));
                                scale_slider_response = Some(slider);
                            });
                            if let Some(slider) = scale_slider_response {
                                workspace_changed |= slider.changed();
                                if self.test_path_dialog {
                                    let rect = slider.rect;
                                    let marker = [
                                        (rect.left() * 100.0).round() as i32,
                                        (rect.top() * 100.0).round() as i32,
                                        (rect.width() * 100.0).round() as i32,
                                        (rect.height() * 100.0).round() as i32,
                                        (ctx.pixels_per_point() * 1000.0).round() as i32,
                                    ];
                                    if self.test_ui_scale_slider_rect_logged != Some(marker) {
                                        self.test_ui_scale_slider_rect_logged = Some(marker);
                                        crate::studio_log!(
                                            "UI_TEST_UI_SCALE_SLIDER_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            rect.left(), rect.top(), rect.width(), rect.height(),
                                            ctx.pixels_per_point()
                                        );
                                    }
                                    crate::studio_log!("UI_TEST_UI_SCALE: {:.3}", self.ui_scale);
                                }
                            }
                            if ui.button("Reset appearance").clicked() {
                                self.appearance_mode = crate::workspace::AppearanceMode::Dark;
                                self.accent_scheme = crate::workspace::AccentScheme::Violet;
                                self.custom_accent_rgb = None;
                                self.custom_accent_hex = "#C55CFF".into();
                                self.high_contrast = false;
                                self.reduced_motion = false;
                                self.ui_scale = 1.0;
                                workspace_changed = true;
                                ui.close();
                            }
                            ui.separator();
                            ui.label("0  Fit canvas");
                            ui.label("F11  Full screen");
                        });
                        if self.test_path_dialog {
                            let rect = view_menu.response.rect;
                            let marker = [
                                (rect.left() * 100.0).round() as i32,
                                (rect.top() * 100.0).round() as i32,
                                (rect.width() * 100.0).round() as i32,
                                (rect.height() * 100.0).round() as i32,
                                (ctx.pixels_per_point() * 1000.0).round() as i32,
                            ];
                            if self.test_view_menu_rect_logged != Some(marker) {
                                self.test_view_menu_rect_logged = Some(marker);
                                crate::studio_log!(
                                    "UI_TEST_VIEW_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    rect.left(), rect.top(), rect.width(), rect.height(),
                                    ctx.pixels_per_point()
                                );
                            }
                        }
                        ui.menu_button("Window", |ui| {
                            if ui
                                .checkbox(&mut self.show_controls, "Inspector · F6")
                                .changed()
                            {
                                if self.show_controls {
                                    self.brush_flyout_open = false;
                                    self.layers_flyout_open = false;
                                    self.color_flyout_open = false;
                                }
                                workspace_changed = true;
                            }
                            if ui.button("Brush · Ctrl+B").clicked() {
                                self.select_inspector_tab(crate::workspace::InspectorTab::Brush);
                                workspace_changed = true;
                                ui.close();
                            }
                            if ui.button("Layers · Ctrl+L").clicked() {
                                self.select_inspector_tab(crate::workspace::InspectorTab::Layers);
                                workspace_changed = true;
                                ui.close();
                            }
                            if ui.button("Reset workspace layout").clicked() {
                                self.show_controls = true;
                                self.brush_panel_width = 260.0;
                                self.inspector_tab = crate::workspace::InspectorTab::Layers;
                                self.palette_dock = match self.handedness {
                                    crate::workspace::Handedness::Right => {
                                        crate::workspace::PaletteDock::Left
                                    }
                                    crate::workspace::Handedness::Left => {
                                        crate::workspace::PaletteDock::Right
                                    }
                                };
                                self.palette_position = [72.0, 64.0];
                                self.navigation = Default::default();
                                for (index, reference) in self.references.iter_mut().enumerate() {
                                    reference.layout.position =
                                        [40.0 + index as f32 * 28.0, 80.0 + index as f32 * 24.0];
                                    reference.layout.size = [360.0, 300.0];
                                    reference.layout.view_zoom = 1.0;
                                    reference.layout.view_pan = [0.0, 0.0];
                                    reference.layout.position_locked = false;
                                }
                                workspace_changed = true;
                                ui.close();
                            }
                            ui.separator();
                            ui.label("Tool palette");
                            for (dock, label) in [
                                (crate::workspace::PaletteDock::Left, "Dock left"),
                                (crate::workspace::PaletteDock::Right, "Dock right"),
                                (crate::workspace::PaletteDock::Top, "Dock top"),
                                (crate::workspace::PaletteDock::Bottom, "Dock bottom"),
                                (crate::workspace::PaletteDock::Floating, "Float palette"),
                            ] {
                                if ui
                                    .selectable_value(&mut self.palette_dock, dock, label)
                                    .changed()
                                {
                                    workspace_changed = true;
                                }
                            }
                            ui.label("Handedness");
                            for (hand, label) in [
                                (crate::workspace::Handedness::Right, "Right handed"),
                                (crate::workspace::Handedness::Left, "Left handed"),
                            ] {
                                if ui
                                    .selectable_value(&mut self.handedness, hand, label)
                                    .changed()
                                {
                                    if matches!(
                                        self.palette_dock,
                                        crate::workspace::PaletteDock::Left
                                            | crate::workspace::PaletteDock::Right
                                    ) {
                                        self.palette_dock =
                                            if hand == crate::workspace::Handedness::Right {
                                                crate::workspace::PaletteDock::Left
                                            } else {
                                                crate::workspace::PaletteDock::Right
                                            };
                                    }
                                    workspace_changed = true;
                                }
                            }
                            ui.separator();
                            let can_add = self.references.len() < crate::workspace::MAX_REFERENCES;
                            if ui
                                .add_enabled(can_add, egui::Button::new("Add reference images…"))
                                .clicked()
                            {
                                self.picker = Some(FileRequest::AddReferences);
                                ui.close();
                            }
                            ui.label(format!(
                                "Reference board: {} / {}",
                                self.references.len(),
                                crate::workspace::MAX_REFERENCES
                            ));
                            ui.label("Brush Ctrl+B · Color C · Layers Ctrl+L");
                        });
                        let help_menu = ui.menu_button("Help", |ui| {
                            ui.label("BitchPixel — painting without permission");
                            ui.separator();
                            ui.label("Brush size [ / ] · fine adjustment: Shift+[ / Shift+]");
                            ui.label("B Brush · G Gradient · C Color · M / E selection");
                            ui.label("Y Drawing symmetry and guides");
                            ui.label("K Lasso · I Eyedropper · S Smudge · X Color Mixer · L Line · R Rectangle · O Ellipse");
                            ui.label("V Editable vector path · drag an existing path to move it");
                            ui.label("Shift constrains line angles and shape proportions");
                            ui.label("Ctrl+N New · Ctrl+O Open · Ctrl+S Save");
                            ui.label("Ctrl+L Layers Inspector · F6 workspace");
                            ui.label("Ctrl+Shift+N New layer");
                            ui.label("Ctrl+Shift+M Artwork recovery manager");
                            ui.label("Ctrl+Z / Ctrl+Y Undo / Redo · Esc Close");
                        });
                        if self.test_path_dialog {
                            let rect = help_menu.response.rect;
                            crate::studio_log!(
                                "UI_TEST_HELP_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                rect.left(), rect.top(), rect.width(), rect.height(),
                                ctx.pixels_per_point()
                            );
                        }
                    });
                });
            });

            let contextual_options = egui::TopBottomPanel::top("contextual tool options")
                .resizable(false)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(ui.visuals().panel_fill)
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                            if compact_toolbar_chrome_gutter > 0.0 {
                                ui.add_space(compact_toolbar_chrome_gutter);
                            }
                            let can_undo = session.live().project().undo_count() > 0;
                            let can_redo = session.live().project().redo_count() > 0;
                            if self.test_path_dialog
                                && self.test_toolbar_history_state != Some((can_undo, can_redo))
                            {
                                self.test_toolbar_history_state = Some((can_undo, can_redo));
                                crate::studio_log!(
                                    "UI_TEST_HISTORY_ACTIONS: undo={} redo={}",
                                    can_undo,
                                    can_redo
                                );
                            }
                            let undo = crate::studio_icons::action_button(
                                ui,
                                crate::studio_icons::Icon::Undo,
                                "Undo",
                                Some("Ctrl+Z"),
                                false,
                                can_undo,
                                [44.0, 44.0],
                            );
                            if undo.clicked() {
                                actions.push(Action::Undo);
                            }
                            if self.test_path_dialog {
                                let rect = undo.rect;
                                let marker = [
                                    (rect.left() * 100.0).round() as i32,
                                    (rect.top() * 100.0).round() as i32,
                                    (rect.width() * 100.0).round() as i32,
                                    (rect.height() * 100.0).round() as i32,
                                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                                ];
                                if self.test_toolbar_undo_rect != Some(marker) {
                                    self.test_toolbar_undo_rect = Some(marker);
                                    crate::studio_log!(
                                        "UI_TEST_UNDO_RECT: {:.1} {:.1} {:.1} {:.1} {:.2} enabled={}",
                                        rect.left(), rect.top(), rect.width(), rect.height(),
                                        ctx.pixels_per_point(), can_undo
                                    );
                                }
                            }
                            let redo = crate::studio_icons::action_button(
                                ui,
                                crate::studio_icons::Icon::Redo,
                                "Redo",
                                Some("Ctrl+Y"),
                                false,
                                can_redo,
                                [44.0, 44.0],
                            );
                            if redo.clicked() {
                                actions.push(Action::Redo);
                            }
                            if self.test_path_dialog {
                                let rect = redo.rect;
                                let marker = [
                                    (rect.left() * 100.0).round() as i32,
                                    (rect.top() * 100.0).round() as i32,
                                    (rect.width() * 100.0).round() as i32,
                                    (rect.height() * 100.0).round() as i32,
                                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                                ];
                                if self.test_toolbar_redo_rect != Some(marker) {
                                    self.test_toolbar_redo_rect = Some(marker);
                                    crate::studio_log!(
                                        "UI_TEST_REDO_RECT: {:.1} {:.1} {:.1} {:.1} {:.2} enabled={}",
                                        rect.left(), rect.top(), rect.width(), rect.height(),
                                        ctx.pixels_per_point(), can_redo
                                    );
                                }
                            }
                            ui.separator();
                            // A contextual toolbar can contain many actions
                            // (notably vector editing). Keep the chrome
                            // single-row and bounded to the current window,
                            // but let mouse, touch and keyboard navigation
                            // reach every option on narrower screens.
                            egui::ScrollArea::horizontal()
                                .id_salt("studio-contextual-options-scroll")
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let selected_layer = session.live().project().state().selected;
                                if self.mask_editing_layer == Some(selected_layer) {
                                    let foreground = ui.visuals().strong_text_color();
                                    let contrast = crate::appearance::contrast_ratio(
                                        foreground,
                                        ui.visuals().panel_fill,
                                    );
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_MASK_STATUS_CONTRAST: {} {:.2}",
                                            if ui.visuals().dark_mode { "dark" } else { "light" },
                                            contrast,
                                        );
                                    }
                                    ui.colored_label(
                                        foreground,
                                        "MASK · black hides, white reveals",
                                    );
                                }
                                if self.tool == EditTool::Brush
                                    && self.show_controls
                                    && self.inspector_tab == crate::workspace::InspectorTab::Brush
                                {
                                    ui.strong("Brush");
                                    ui.weak("Presets and dynamics are in the Inspector · F6");
                                } else if self.tool == EditTool::Brush {
                                    let project = session.live_mut().project_mut();
                                    let preset_picker = ui.menu_button(
                                        brush_display_name(project.brush.kind),
                                        |ui| {
                                        for kind in [
                                            BrushKind::Round,
                                            BrushKind::Ink,
                                            BrushKind::Pencil,
                                            BrushKind::Marker,
                                            BrushKind::Airbrush,
                                            BrushKind::Soft,
                                            BrushKind::Textured,
                                            BrushKind::Calligraphy,
                                            BrushKind::Eraser,
                                            BrushKind::Wash,
                                        ] {
                                            let preset = ui.selectable_label(
                                                project.brush.kind == kind,
                                                brush_display_name(kind),
                                            );
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_QUICK_PRESET_RECT: {kind:?} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    preset.rect.left(),
                                                    preset.rect.top(),
                                                    preset.rect.width(),
                                                    preset.rect.height(),
                                                    ui.ctx().pixels_per_point(),
                                                );
                                            }
                                            if preset.clicked() {
                                                self.set_brush_preset(&mut project.brush, kind);
                                                if self.test_path_dialog {
                                                    crate::studio_log!("UI_TEST_QUICK_BRUSH_SELECTED: {kind:?}");
                                                }
                                                ui.close();
                                            }
                                        }
                                    },
                                    );
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_QUICK_BRUSH_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            preset_picker.response.rect.left(),
                                            preset_picker.response.rect.top(),
                                            preset_picker.response.rect.width(),
                                            preset_picker.response.rect.height(),
                                            ctx.pixels_per_point(),
                                        );
                                    }
                                    ui.add_sized(
                                        [176.0, 34.0],
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .text("Size"),
                                    );
                                    ui.add_sized(
                                        [148.0, 34.0],
                                        egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                            .text("Opacity"),
                                    );
                                    let color = project.brush.color;
                                    if color_swatch(
                                        ui,
                                        color,
                                        "Current brush color · open color controls",
                                        false,
                                        34.0,
                                    ) {
                                        self.select_inspector_tab(crate::workspace::InspectorTab::Color);
                                        workspace_changed = true;
                                    }
                                } else if self.tool == EditTool::Smudge {
                                    let project = session.live_mut().project_mut();
                                    let control_width = if ui.available_width() < 800.0 {
                                        112.0
                                    } else {
                                        148.0
                                    };
                                    ui.strong("Smudge").on_hover_text(
                                        "Smears pixels on the active unlocked layer; the current selection clips the stroke.",
                                    );
                                    ui.add_sized(
                                        [control_width, 34.0],
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .text("Size"),
                                    );
                                    ui.add_sized(
                                        [control_width, 34.0],
                                        egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                            .text("Strength"),
                                    );
                                    ui.add_sized(
                                        [control_width, 34.0],
                                        egui::Slider::new(&mut project.brush.flow, 0.0..=1.0)
                                            .text("Pickup"),
                                    );
                                    ui.menu_button("Dynamics", |ui| {
                                        ui.checkbox(
                                            &mut project.brush.pressure_size,
                                            "Pressure size",
                                        );
                                        ui.checkbox(
                                            &mut project.brush.pressure_opacity,
                                            "Pressure strength",
                                        );
                                    });
                                } else if self.tool == EditTool::ColorMix {
                                    ui.strong("Color Mixer").on_hover_text(
                                        "Blends the active paint color into the selected layer. Opacity and Paint loading control how much pigment is deposited; Strength controls how far its color moves toward your chosen color.",
                                    );
                                    let project = session.live_mut().project_mut();
                                    let control_width = if ui.available_width() < 800.0 {
                                        92.0
                                    } else {
                                        126.0
                                    };
                                    let flow_width = if ui.available_width() < 800.0 {
                                        100.0
                                    } else {
                                        140.0
                                    };
                                    ui.add_sized(
                                        [control_width, 34.0],
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .text("Size"),
                                    );
                                    ui.add_sized(
                                        [control_width, 34.0],
                                        egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                            .text("Opacity"),
                                    );
                                    ui.add_sized(
                                        [flow_width, 34.0],
                                        egui::Slider::new(&mut project.brush.flow, 0.0..=1.0)
                                            .text("Paint loading"),
                                    );
                                    if ui
                                        .add_sized(
                                            [flow_width, 34.0],
                                            egui::Slider::new(
                                                &mut self.color_mix_strength,
                                                0.0..=1.0,
                                            )
                                            .text("Mix strength"),
                                        )
                                        .changed()
                                    {
                                        workspace_changed = true;
                                    }
                                    ui.menu_button("Dynamics", |ui| {
                                        ui.checkbox(
                                            &mut project.brush.pressure_size,
                                            "Pressure size",
                                        );
                                        ui.checkbox(
                                            &mut project.brush.pressure_opacity,
                                            "Pressure opacity",
                                        );
                                    });
                                } else if matches!(
                                    self.tool,
                                    EditTool::ShapeLine
                                        | EditTool::ShapeRectangle
                                        | EditTool::ShapeEllipse
                                ) {
                                    let kind = match self.tool {
                                        EditTool::ShapeLine => ShapeKind::Line,
                                        EditTool::ShapeRectangle => ShapeKind::Rectangle,
                                        EditTool::ShapeEllipse => ShapeKind::Ellipse,
                                        _ => unreachable!("shape tool checked"),
                                    };
                                    ui.strong(match kind {
                                        ShapeKind::Line => "Line tool",
                                        ShapeKind::Rectangle => "Rectangle tool",
                                        ShapeKind::Ellipse => "Ellipse tool",
                                    });
                                    let project = session.live_mut().project_mut();
                                    ui.add_sized(
                                        [176.0, 34.0],
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .text("Stroke width"),
                                    );
                                    if kind != ShapeKind::Line {
                                        ui.checkbox(&mut self.shape_filled, "Fill shape");
                                    }
                                    let color = project.brush.color;
                                    if color_swatch(
                                        ui,
                                        color,
                                        "Current shape color · open color controls",
                                        false,
                                        32.0,
                                    ) {
                                        self.select_inspector_tab(crate::workspace::InspectorTab::Color);
                                        workspace_changed = true;
                                    }
                                    ui.label("Shift constrains angle or proportions");
                                } else if self.tool == EditTool::QuickShape {
                                    ui.strong("QuickShape");
                                    let project = session.live_mut().project_mut();
                                    ui.add_sized(
                                        [176.0, 34.0],
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .text("Stroke width"),
                                    );
                                    ui.checkbox(&mut self.shape_filled, "Fill closed shapes");
                                    let color = project.brush.color;
                                    if color_swatch(
                                        ui,
                                        color,
                                        "QuickShape color · open color controls",
                                        false,
                                        32.0,
                                    ) {
                                        self.select_inspector_tab(crate::workspace::InspectorTab::Color);
                                        workspace_changed = true;
                                    }
                                    ui.label("Q · draw a straight line or close a loop");
                                } else if self.tool == EditTool::VectorPath {
                                    ui.strong("Vector Path");
                                    let smoothing = ui
                                        .checkbox(&mut self.smooth_vector_paths, "Smooth new paths")
                                        .on_hover_text(
                                            "Create connected editable cubic Bézier segments through new freehand path samples",
                                        );
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_VECTOR_SMOOTHING_RECT: {:.1} {:.1} {:.1} {:.1} {:.2} {}",
                                            smoothing.rect.left(),
                                            smoothing.rect.top(),
                                            smoothing.rect.width(),
                                            smoothing.rect.height(),
                                            ui.ctx().pixels_per_point(),
                                            self.smooth_vector_paths
                                        );
                                    }
                                    if smoothing.changed() {
                                        workspace_changed = true;
                                    }
                                    let project = session.live_mut().project_mut();
                                    let selected_path = self.selected_vector_path.and_then(|id| {
                                        project.state().layers.iter().find_map(|layer| {
                                            (!layer.locked && layer.visible)
                                                .then(|| layer.vector_paths.iter().find(|path| path.id == id))
                                                .flatten()
                                                .cloned()
                                        })
                                    });
                                    if let Some(path) = selected_path {
                                        let is_closed = matches!(
                                            path.segments.last(),
                                            Some(paint_document::vector::VectorSegment::Close)
                                        );
                                        let close_label = if is_closed { "Open path" } else { "Close path" };
                                        let close_path = ui
                                            .add_enabled(
                                                is_closed || path.anchor_points().len() >= 3,
                                                egui::Button::new(close_label),
                                            )
                                            .on_hover_text(if is_closed {
                                                "Reopen this path; the existing fill is removed in the same undoable edit"
                                            } else {
                                                "Add a straight closing edge from the final anchor to the first"
                                            });
                                        close_path.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                ui.is_enabled(),
                                                close_label,
                                            )
                                        });
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_VECTOR_CLOSE_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                is_closed,
                                                close_path.rect.left(),
                                                close_path.rect.top(),
                                                close_path.rect.width(),
                                                close_path.rect.height(),
                                                ui.ctx().pixels_per_point()
                                            );
                                        }
                                        if close_path.clicked() {
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_VECTOR_PATH_CLOSE_CLICKED: {}",
                                                    path.id
                                                );
                                            }
                                            actions.push(Action::SetVectorPathClosed(path.id, !is_closed));
                                        }
                                        if is_closed {
                                            let current_fill = [
                                                project.brush.color[0],
                                                project.brush.color[1],
                                                project.brush.color[2],
                                                (project.brush.opacity * 255.0).round().clamp(0.0, 255.0) as u8,
                                            ];
                                            let fill_label = if path.fill.is_some() {
                                                "Update fill"
                                            } else {
                                                "Fill path"
                                            };
                                            let fill_path = ui
                                                .button(fill_label)
                                                .on_hover_text("Fill this closed vector path using the current Color and opacity");
                                            fill_path.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    fill_label,
                                                )
                                            });
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_VECTOR_FILL_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    path.fill.is_some(),
                                                    fill_path.rect.left(),
                                                    fill_path.rect.top(),
                                                    fill_path.rect.width(),
                                                    fill_path.rect.height(),
                                                    ui.ctx().pixels_per_point()
                                                );
                                            }
                                            if fill_path.clicked() {
                                                if self.test_path_dialog {
                                                    crate::studio_log!(
                                                        "UI_TEST_VECTOR_PATH_FILL_CLICKED: {}",
                                                        path.id
                                                    );
                                                }
                                                actions.push(Action::SetVectorPathFill(path.id, Some(current_fill)));
                                            }
                                            if path.fill.is_some() {
                                                let remove_fill = ui.button("Remove fill");
                                                remove_fill.widget_info(|| {
                                                    egui::WidgetInfo::labeled(
                                                        egui::WidgetType::Button,
                                                        ui.is_enabled(),
                                                        "Remove vector path fill",
                                                    )
                                                });
                                                if remove_fill.clicked() {
                                                    actions.push(Action::SetVectorPathFill(path.id, None));
                                                }
                                            }
                                        }
                                        let path_actions = ui.menu_button("Path actions", |ui| {
                                            for (label, accessible, action_name, scale, rotation) in [
                                                ("Scale −10%", "Scale selected vector path down ten percent", "scale_down", 0.9, 0.0),
                                                ("Scale +10%", "Scale selected vector path up ten percent", "scale_up", 1.1, 0.0),
                                                ("Rotate −15°", "Rotate selected vector path counterclockwise fifteen degrees", "rotate_left", 1.0, -15.0),
                                                ("Rotate +15°", "Rotate selected vector path clockwise fifteen degrees", "rotate_right", 1.0, 15.0),
                                            ] {
                                                let response = ui.button(label).on_hover_text(accessible);
                                                response.widget_info(|| {
                                                    egui::WidgetInfo::labeled(
                                                        egui::WidgetType::Button,
                                                        ui.is_enabled(),
                                                        accessible,
                                                    )
                                                });
                                                if self.test_path_dialog {
                                                    crate::studio_log!(
                                                        "UI_TEST_VECTOR_ACTION_RECT: {action_name} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                        response.rect.left(),
                                                        response.rect.top(),
                                                        response.rect.width(),
                                                        response.rect.height(),
                                                        ui.ctx().pixels_per_point(),
                                                    );
                                                    let pointer = ui.ctx().input(|input| {
                                                        (
                                                            input.pointer.hover_pos(),
                                                            input.pointer.primary_down(),
                                                            input.pointer.button_pressed(
                                                                egui::PointerButton::Primary,
                                                            ),
                                                            input.pointer.button_released(
                                                                egui::PointerButton::Primary,
                                                            ),
                                                        )
                                                    });
                                                    if response.hovered() || response.clicked() {
                                                        crate::studio_log!(
                                                            "UI_TEST_VECTOR_ACTION_POINTER: {action_name} hovered={} clicked={} down={} pressed={} released={} pos={:?} rect={:?}",
                                                            response.hovered(),
                                                            response.clicked(),
                                                            pointer.1,
                                                            pointer.2,
                                                            pointer.3,
                                                            pointer.0,
                                                            response.rect,
                                                        );
                                                    }
                                                }
                                                if response.clicked() {
                                                    if self.test_path_dialog {
                                                        crate::studio_log!(
                                                            "UI_TEST_VECTOR_ACTION_CLICKED: {action_name} {}",
                                                            path.id,
                                                        );
                                                    }
                                                    actions.push(Action::TransformVectorPath(
                                                        path.id,
                                                        scale,
                                                        rotation,
                                                    ));
                                                    ui.close();
                                                }
                                            }
                                            ui.separator();
                                            let duplicate = ui
                                                .button("Duplicate")
                                                .on_hover_text("Create a separate editable vector copy in this layer");
                                            duplicate.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    "Duplicate selected vector path",
                                                )
                                            });
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_VECTOR_ACTION_RECT: duplicate {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    duplicate.rect.left(),
                                                    duplicate.rect.top(),
                                                    duplicate.rect.width(),
                                                    duplicate.rect.height(),
                                                    ui.ctx().pixels_per_point(),
                                                );
                                            }
                                            if duplicate.clicked() {
                                                actions.push(Action::DuplicateVectorPath(path.id));
                                                ui.close();
                                            }
                                            let delete_path = ui
                                                .button("Delete path")
                                                .on_hover_text("Delete this editable vector object; Undo restores it");
                                            delete_path.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    "Delete selected vector path",
                                                )
                                            });
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_VECTOR_DELETE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    delete_path.rect.left(),
                                                    delete_path.rect.top(),
                                                    delete_path.rect.width(),
                                                    delete_path.rect.height(),
                                                    ui.ctx().pixels_per_point()
                                                );
                                            }
                                            if delete_path.clicked() {
                                                actions.push(Action::DeleteVectorPath(path.id));
                                                ui.close();
                                            }
                                        });
                                        path_actions.response.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                ui.is_enabled(),
                                                "Path actions: transform, duplicate or delete selected vector path",
                                            )
                                        });
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_VECTOR_ACTIONS_MENU_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                path_actions.response.rect.left(),
                                                path_actions.response.rect.top(),
                                                path_actions.response.rect.width(),
                                                path_actions.response.rect.height(),
                                                ui.ctx().pixels_per_point(),
                                            );
                                        }
                                        let edit_path = ui
                                            .button("Edit path")
                                            .on_hover_text("Open the selected path's full controls in Inspector → Edit");
                                        edit_path.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                ui.is_enabled(),
                                                "Edit selected path in Inspector",
                                            )
                                        });
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_VECTOR_INSPECTOR_NAV_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                edit_path.rect.left(),
                                                edit_path.rect.top(),
                                                edit_path.rect.width(),
                                                edit_path.rect.height(),
                                                ui.ctx().pixels_per_point()
                                            );
                                        }
                                        if edit_path.clicked() {
                                            self.show_controls = true;
                                            self.inspector_tab = crate::workspace::InspectorTab::Edit;
                                            workspace_changed = true;
                                        }
                                        ui.label(format!("Path · {}", path.id));
                                    } else {
                                        ui.add_sized(
                                            [156.0, 34.0],
                                            egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                                .text("Stroke width"),
                                        );
                                        ui.add_sized(
                                            [142.0, 34.0],
                                            egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                                .text("Opacity"),
                                        );
                                        let color = project.brush.color;
                                        if color_swatch(
                                            ui,
                                            color,
                                            "New path color · open color controls",
                                            false,
                                            32.0,
                                        ) {
                                            self.select_inspector_tab(crate::workspace::InspectorTab::Color);
                                            workspace_changed = true;
                                        }
                                    }
                                    ui.weak("V · drag to draw; drag a path to move · Esc cancels");
                                } else if self.tool == EditTool::Gradient {
                                    ui.strong("Gradient");
                                    let linear = ui.selectable_value(
                                        &mut self.gradient_kind,
                                        GradientKind::Linear,
                                        "Linear",
                                    );
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_GRADIENT_LINEAR_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            linear.rect.left(),
                                            linear.rect.top(),
                                            linear.rect.width(),
                                            linear.rect.height(),
                                            ui.ctx().pixels_per_point()
                                        );
                                    }
                                    let radial = ui.selectable_value(
                                        &mut self.gradient_kind,
                                        GradientKind::Radial,
                                        "Radial",
                                    );
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_GRADIENT_RADIAL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            radial.rect.left(),
                                            radial.rect.top(),
                                            radial.rect.width(),
                                            radial.rect.height(),
                                            ui.ctx().pixels_per_point()
                                        );
                                        crate::studio_log!("UI_TEST_GRADIENT_MODE: {:?}", self.gradient_kind);
                                    }
                                    let project = session.live_mut().project_mut();
                                    let start_color = project.brush.color;
                                    if color_swatch(
                                        ui,
                                        start_color,
                                        "Gradient start · current brush color",
                                        false,
                                        30.0,
                                    ) {
                                        self.select_inspector_tab(
                                            crate::workspace::InspectorTab::Color,
                                        );
                                        self.brush_flyout_open = false;
                                    }
                                    ui.label("Start");
                                    let end_color = ui
                                        .color_edit_button_srgb(&mut self.gradient_end_color)
                                        .on_hover_text("Gradient end color · RGB/HSV picker");
                                    end_color.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::ColorButton,
                                            ui.is_enabled(),
                                            "Gradient end color",
                                        )
                                    });
                                    ui.label("End");
                                    if ui.button("Swap").clicked() {
                                        std::mem::swap(
                                            &mut project.brush.color,
                                            &mut self.gradient_end_color,
                                        );
                                    }
                                    ui.add_sized(
                                        [150.0, 30.0],
                                        egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                            .text("Opacity"),
                                    );
                                    ui.weak("Drag · Esc cancels");
                                } else if self.tool == EditTool::Fill {
                                    ui.strong("Fill");
                                    ui.weak("Click the canvas to fill the selection or current layer");
                                    let color = session.live().project().brush.color;
                                    let swatch = crate::studio_icons::color_swatch(
                                        ui,
                                        egui::Color32::from_rgb(color[0], color[1], color[2]),
                                        "Fill color · open Color controls",
                                    );
                                    if swatch.clicked() {
                                        self.select_inspector_tab(crate::workspace::InspectorTab::Color);
                                        workspace_changed = true;
                                    }
                                } else {
                                    let has_selection =
                                        session.live().project().state().selection.is_some();
                                    ui.strong(match self.tool {
                                        EditTool::Rectangle => "Rectangle selection",
                                        EditTool::Ellipse => "Ellipse selection",
                                        EditTool::Lasso => "Freehand selection",
                                        EditTool::Eyedropper => "Eyedropper",
                                        EditTool::Fill => "Fill",
                                        EditTool::Brush => "Brush",
                                        EditTool::Smudge => "Smudge",
                                        EditTool::ColorMix => "Color Mixer",
                                        EditTool::ShapeLine
                                        | EditTool::ShapeRectangle
                                        | EditTool::ShapeEllipse
                                        | EditTool::QuickShape
                                        | EditTool::VectorPath
                                        | EditTool::Gradient => unreachable!("handled above"),
                                    });
                                    if has_selection
                                        && matches!(
                                            self.tool,
                                            EditTool::Rectangle
                                                | EditTool::Ellipse
                                                | EditTool::Lasso
                                        )
                                    {
                                        ui.weak("Drag inside to move · corners scale · top handle rotates");
                                    }
                                    if ui
                                        .add_enabled(has_selection, egui::Button::new("Fill"))
                                        .clicked()
                                    {
                                        actions.push(Action::Fill(false));
                                    }
                                    if ui
                                        .add_enabled(has_selection, egui::Button::new("Erase"))
                                        .clicked()
                                    {
                                        actions.push(Action::Fill(true));
                                    }
                                    if ui
                                        .add_enabled(has_selection, egui::Button::new("Transform…"))
                                        .clicked()
                                    {
                                        self.show_controls = true;
                                        self.inspector_tab = crate::workspace::InspectorTab::Edit;
                                        workspace_changed = true;
                                    }
                                }
                                ui.separator();
                                let symmetry_button = crate::studio_icons::button(
                                    ui,
                                    crate::studio_icons::Icon::Symmetry,
                                    "Symmetry guide",
                                    Some("Y"),
                                    self.symmetry_panel_open,
                                    [44.0, 44.0],
                                );
                                if symmetry_button.clicked() {
                                    self.symmetry_panel_open = !self.symmetry_panel_open;
                                    if !self.symmetry_panel_open {
                                        self.symmetry_origin_armed = false;
                                    }
                                }
                                let brush_kind = session.live().project().brush.kind;
                                let current_tool = if self.tool == EditTool::Brush
                                    && brush_kind == BrushKind::Eraser
                                {
                                    "Eraser"
                                } else {
                                    match self.tool {
                                        EditTool::Brush => "Brush",
                                        EditTool::Smudge => "Smudge",
                                        EditTool::ColorMix => "Color mixer",
                                        EditTool::Fill => "Fill",
                                        EditTool::Rectangle => "Rectangle selection",
                                        EditTool::Ellipse => "Ellipse selection",
                                        EditTool::Lasso => "Lasso selection",
                                        EditTool::Eyedropper => "Eyedropper",
                                        EditTool::ShapeLine => "Line",
                                        EditTool::ShapeRectangle => "Rectangle",
                                        EditTool::ShapeEllipse => "Ellipse",
                                        EditTool::QuickShape => "QuickShape",
                                        EditTool::VectorPath => "Create path",
                                        EditTool::Gradient => "Gradient",
                                    }
                                };
                                ui.separator();
                                ui.strong(current_tool);
                                ui.weak("Active tool");
                            });
                                });
                            });
                        });
                });

            let old_tool = self.tool;
            let screen = ctx.content_rect();
            let mut palette_viewport = screen;
            palette_viewport.min.y = (contextual_options.response.rect.bottom() + 8.0)
                .min(palette_viewport.bottom() - 1.0);
            let lower_guard = if screen.height() < 400.0 { 42.0 } else { 72.0 };
            palette_viewport.max.y =
                (palette_viewport.bottom() - lower_guard).max(palette_viewport.min.y + 190.0);
            if self.show_controls && screen.width() >= 880.0 {
                palette_viewport.max.x = (palette_viewport.max.x - self.inspector_width)
                    .max(palette_viewport.min.x + 160.0);
            }
            let floating_position = egui::pos2(self.palette_position[0], self.palette_position[1]);
            let effective_palette_dock = crate::studio_layout::effective_palette_dock(
                self.palette_dock,
                screen,
                self.palette_dragging,
            );
            let dock_position = if self.palette_dragging {
                floating_position
            } else {
                crate::studio_layout::palette_anchor(
                    palette_viewport,
                    effective_palette_dock,
                    floating_position,
                )
            };
            let palette_area_height = (palette_viewport.height() - 6.0).max(180.0);
            let compact_rail = palette_viewport.height() < 520.0 || screen.width() < 760.0;
            let toolbar_layout_key = [
                (screen.width() * 100.0).round() as i32,
                (screen.height() * 100.0).round() as i32,
                (ctx.pixels_per_point() * 1000.0).round() as i32,
            ];
            let toolbar_layout_changed = self.toolbar_last_layout_key != Some(toolbar_layout_key);
            // Avoid forcing an Area sizing pass here. egui hides an Area during
            // that pass, so the entire tool rail disappeared for a frame after
            // every resize and workspace transition that changed its geometry.
            let palette_area_id = egui::Id::new("tool palette");
            let palette_area_initialized = egui::AreaState::load(ctx, palette_area_id).is_some();
            let area = egui::Area::new(palette_area_id)
                .movable(false)
                .constrain_to(screen.shrink(4.0))
                .order(egui::Order::Foreground)
                .default_size(egui::vec2(72.0, palette_area_height))
                .current_pos(dock_position);
            let mut palette_grip_drag_started = false;
            let mut palette_grip_dragged = false;
            let mut palette_grip_drag_stopped = false;
            let mut palette_toolbar_pointer_clicked = false;
            let palette_response = area.show(ctx, |ui| {
                show_area_contents_with_size(
                    ui,
                    egui::vec2(72.0, palette_area_height),
                    |palette_ui| {
                        let palette_frame = if compact_rail {
                            crate::ui_tokens::compact_tool_palette_frame(palette_ui.visuals())
                        } else {
                            crate::ui_tokens::tool_palette_frame(palette_ui.visuals())
                        };
                        palette_frame
                            .show(palette_ui, |ui| {
                    ui.set_width(56.0);
                    let toolbar_root = egui::Id::new("bitchpixel-tools-toolbar-region");
                    ctx.accesskit_node_builder(toolbar_root, |node| {
                        node.set_role(egui::accesskit::Role::Toolbar);
                        node.set_label("Painting tools and workspace shortcuts");
                    });
                    self.toolbar_focus_ids.clear();
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .id_salt("direct-tool-rail")
                            .accessibility_parent(toolbar_root),
                        |ui| {
                            ui.set_width(56.0);
                            if compact_rail {
                                ui.spacing_mut().item_spacing.y = 1.0;
                            } else {
                                ui.add_space(4.0);
                            }
                            let grip = crate::studio_icons::palette_drag_handle(ui);
                            palette_grip_drag_started = grip.drag_started();
                            palette_grip_dragged = grip.dragged();
                            palette_grip_drag_stopped = grip.drag_stopped();
                            if self.test_path_dialog {
                                let rect = grip.rect;
                                let marker = [
                                    (rect.left() * 100.0).round() as i32,
                                    (rect.top() * 100.0).round() as i32,
                                    (rect.width() * 100.0).round() as i32,
                                    (rect.height() * 100.0).round() as i32,
                                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                                ];
                                if self.test_palette_grip_rect_logged != Some(marker) {
                                    self.test_palette_grip_rect_logged = Some(marker);
                                    crate::studio_log!(
                                        "UI_TEST_PALETTE_GRIP_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        rect.left(), rect.top(), rect.width(), rect.height(),
                                        ctx.pixels_per_point(),
                                    );
                                }
                            }

                            let mut rail_focus =
                                Vec::with_capacity(2 + crate::studio_toolbar::TOOL_CATALOG.len());
                            let mut rail_clicked =
                                Vec::with_capacity(2 + crate::studio_toolbar::TOOL_CATALOG.len());
                            let mut rail_tool_responses =
                                Vec::with_capacity(crate::studio_toolbar::TOOL_CATALOG.len());
                            let references_selected = self.show_controls
                                && self.inspector_tab == crate::workspace::InspectorTab::References;
                            let references = crate::studio_icons::action_button(
                                ui,
                                crate::studio_icons::Icon::Reference,
                                "References",
                                None,
                                references_selected,
                                true,
                                [44.0, 44.0],
                            );
                            rail_focus.push(references.id);
                            let references_clicked = references.clicked();
                            rail_clicked.push(references_clicked);
                            if references_clicked {
                                palette_toolbar_pointer_clicked |=
                                    references.clicked_by(egui::PointerButton::Primary);
                                ui.memory_mut(|memory| memory.request_focus(references.id));
                                self.select_inspector_tab(
                                    crate::workspace::InspectorTab::References,
                                );
                            }
                            if self.test_path_dialog {
                                let rect = references.rect;
                                let marker = [
                                    (rect.left() * 100.0).round() as i32,
                                    (rect.top() * 100.0).round() as i32,
                                    (rect.width() * 100.0).round() as i32,
                                    (rect.height() * 100.0).round() as i32,
                                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                                ];
                                if self.test_toolbar_reference_rect != Some(marker) {
                                    self.test_toolbar_reference_rect = Some(marker);
                                    crate::studio_log!(
                                        "UI_TEST_TOOLBAR_REFERENCES_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        rect.left(), rect.top(), rect.width(), rect.height(),
                                        ctx.pixels_per_point()
                                    );
                                }
                            }
                            let library_selected = self.brush_flyout_open
                                || self.show_controls
                                    && self.inspector_tab == crate::workspace::InspectorTab::Brush;
                            let library = crate::studio_icons::action_button(
                                ui,
                                crate::studio_icons::Icon::Brush,
                                "Brush Library",
                                None,
                                library_selected,
                                true,
                                [44.0, 44.0],
                            );
                            rail_focus.push(library.id);
                            let library_clicked = library.clicked();
                            rail_clicked.push(library_clicked);
                            if library_clicked {
                                palette_toolbar_pointer_clicked |=
                                    library.clicked_by(egui::PointerButton::Primary);
                                ui.memory_mut(|memory| memory.request_focus(library.id));
                                let open = !self.brush_flyout_open;
                                self.select_inspector_tab(crate::workspace::InspectorTab::Brush);
                                self.show_controls = false;
                                self.brush_flyout_open = open;
                            }
                            if self.test_path_dialog {
                                let rect = library.rect;
                                let marker = [
                                    (rect.left() * 100.0).round() as i32,
                                    (rect.top() * 100.0).round() as i32,
                                    (rect.width() * 100.0).round() as i32,
                                    (rect.height() * 100.0).round() as i32,
                                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                                ];
                                if self.test_toolbar_library_rect != Some(marker) {
                                    self.test_toolbar_library_rect = Some(marker);
                                    crate::studio_log!(
                                        "UI_TEST_TOOLBAR_BRUSH_LIBRARY_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        rect.left(), rect.top(), rect.width(), rect.height(),
                                        ctx.pixels_per_point()
                                    );
                                }
                            }

                            if !compact_rail {
                                ui.add_space(3.0);
                            }
                            let project_brush = session.live().project().brush.kind;
                            let reserved_palette_height = if compact_rail { 140.0 } else { 152.0 };
                            let tool_viewport_height =
                                (palette_area_height - reserved_palette_height).max(44.0);
                            let tool_output = egui::ScrollArea::vertical()
                                .id_salt("direct-tool-catalog-scroll")
                                .max_height(tool_viewport_height)
                                .auto_shrink([false, false])
                                .show(ui, |tool_ui| {
                                    for entry in crate::studio_toolbar::TOOL_CATALOG {
                                        let selected = Self::toolbar_entry_selected(
                                            entry,
                                            self.tool,
                                            project_brush,
                                        );
                                        let response = crate::studio_icons::button(
                                            tool_ui,
                                            entry.icon,
                                            entry.label,
                                            entry.shortcut,
                                            selected,
                                            [44.0, 44.0],
                                        );
                                        rail_focus.push(response.id);
                                        let response_clicked = response.clicked();
                                        rail_clicked.push(response_clicked);
                                        if self.test_path_dialog
                                            && response.hovered()
                                            && response.is_pointer_button_down_on()
                                        {
                                            let rect = response.rect;
                                            crate::studio_log!(
                                                "UI_TEST_TOOL_POINTER_DOWN: {} rect={:.1},{:.1},{:.1},{:.1} scale={:.2}",
                                                entry.label,
                                                rect.left(),
                                                rect.top(),
                                                rect.width(),
                                                rect.height(),
                                                ctx.pixels_per_point()
                                            );
                                        }
                                        if response_clicked {
                                            // A button's `clicked` state also covers keyboard
                                            // activation. Only a primary-pointer click should
                                            // suppress focus-driven scrolling; Tab/Enter must
                                            // still bring the newly focused tool into view.
                                            palette_toolbar_pointer_clicked |= response
                                                .clicked_by(egui::PointerButton::Primary);
                                            // Continue keyboard navigation from the
                                            // tool the artist just selected by pointer.
                                            tool_ui.memory_mut(|memory| {
                                                memory.request_focus(response.id)
                                            });
                                            self.select_toolbar_tool(entry, session, compact_rail);
                                        }
                                        if toolbar_layout_changed
                                            && selected
                                            && !palette_toolbar_pointer_clicked
                                        {
                                            // Keep the active direct tool reachable when a
                                            // resize or interface-scale change moves the rail
                                            // viewport. This is a one-frame layout correction;
                                            // pointer scrolling is otherwise left alone.
                                            response.scroll_to_me(Some(egui::Align::Center));
                                        }
                                        if self.test_path_dialog {
                                            let rect = response.rect;
                                            let marker = [
                                                (rect.left() * 100.0).round() as i32,
                                                (rect.top() * 100.0).round() as i32,
                                                (rect.width() * 100.0).round() as i32,
                                                (rect.height() * 100.0).round() as i32,
                                                (ctx.pixels_per_point() * 1000.0).round() as i32,
                                            ];
                                            if let Some((_, previous)) = self
                                                .test_toolbar_direct_rects
                                                .iter_mut()
                                                .find(|(label, _)| *label == entry.label)
                                            {
                                                if *previous != marker {
                                                    *previous = marker;
                                                    crate::studio_log!(
                                                        "UI_TEST_TOOL_DIRECT_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                        entry.label,
                                                        rect.left(), rect.top(), rect.width(),
                                                        rect.height(), ctx.pixels_per_point()
                                                    );
                                                }
                                            } else {
                                                self.test_toolbar_direct_rects
                                                    .push((entry.label, marker));
                                                crate::studio_log!(
                                                    "UI_TEST_TOOL_DIRECT_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    entry.label,
                                                    rect.left(), rect.top(), rect.width(),
                                                    rect.height(), ctx.pixels_per_point()
                                                );
                                            }
                                        }
                                        if entry.activation
                                            == crate::studio_toolbar::ToolActivation::Brush
                                            && self.test_path_dialog
                                            && !self.welcome
                                            && !self.new_dialog
                                            && !self.manual_file_dialog
                                        {
                                            let rect = response.rect;
                                            let marker = [
                                                (rect.left() * 100.0).round() as i32,
                                                (rect.top() * 100.0).round() as i32,
                                                (rect.width() * 100.0).round() as i32,
                                                (rect.height() * 100.0).round() as i32,
                                                (ctx.pixels_per_point() * 1000.0).round() as i32,
                                            ];
                                            if self.test_brush_rect_logged != Some(marker) {
                                                self.test_brush_rect_logged = Some(marker);
                                                crate::studio_log!(
                                                    "UI_TEST_BRUSH_RECT: {:.2} {:.2} {:.2} {:.2} {:.2}",
                                                    rect.left(), rect.top(), rect.width(),
                                                    rect.height(), ctx.pixels_per_point()
                                                );
                                            }
                                            if response.hovered() || response.clicked() {
                                                crate::studio_log!(
                                                    "UI_TEST_BRUSH_POINTER: {} {} {:.2} {:.2} {:.2} {:.2} {:.2}",
                                                    response.hovered(), response.clicked(),
                                                    rect.left(), rect.top(), rect.width(),
                                                    rect.height(), ctx.pixels_per_point()
                                                );
                                            }
                                        }
                                        rail_tool_responses.push(response);
                                    }
                                    // Leave enough trailing scroll room for the final
                                    // direct tool to become fully visible when keyboard
                                    // focus scrolls it into the viewport.
                                    tool_ui.add_space(16.0);

                                    // ScrollArea consumes response scroll targets while
                                    // its contents are being shown. Request focus scrolling
                                    // here, inside this closure, so keyboard focus changes
                                    // are applied to this rail instead of being left for an
                                    // outer UI pass to consume.
                                    let focused = tool_ui.memory(|memory| memory.focused());
                                    if focused != self.toolbar_last_focused_id {
                                        if !palette_toolbar_pointer_clicked
                                            && let Some(index) = focused.and_then(|focused| {
                                                rail_focus.iter().position(|id| *id == focused)
                                            })
                                            && index >= 2
                                            && let Some(response) =
                                                rail_tool_responses.get(index - 2)
                                        {
                                            response.scroll_to_me(Some(egui::Align::Center));
                                            ctx.request_repaint();
                                        }
                                        self.toolbar_last_focused_id = focused;
                                    }
                                });
                            let scroll_offset = tool_output.state.offset.y;
                            let rect = tool_output.inner_rect;
                            let scroll_marker = [
                                (scroll_offset * 100.0).round() as i32,
                                (rect.left() * 100.0).round() as i32,
                                (rect.top() * 100.0).round() as i32,
                                (rect.width() * 100.0).round() as i32,
                                (rect.height() * 100.0).round() as i32,
                                (ctx.pixels_per_point() * 1000.0).round() as i32,
                            ];
                            if self.test_path_dialog
                                && self.test_toolbar_scroll_state_logged != Some(scroll_marker)
                            {
                                self.test_toolbar_scroll_state_logged = Some(scroll_marker);
                                crate::studio_log!(
                                    "UI_TEST_DIRECT_TOOL_RAIL: catalog={} offset={:.1} viewport={:.1},{:.1},{:.1},{:.1} scale={:.2}",
                                    crate::studio_toolbar::TOOL_CATALOG.len(),
                                    scroll_offset,
                                    rect.left(), rect.top(), rect.width(), rect.height(),
                                    ctx.pixels_per_point()
                                );
                            }

                            if !egui::Popup::is_any_open(ctx) {
                                let navigation = ui.input(|input| {
                                    (
                                        input.key_pressed(egui::Key::ArrowUp),
                                        input.key_pressed(egui::Key::ArrowDown),
                                        input.key_pressed(egui::Key::Home),
                                        input.key_pressed(egui::Key::End),
                                        input.key_pressed(egui::Key::PageUp),
                                        input.key_pressed(egui::Key::PageDown),
                                        input.key_pressed(egui::Key::Enter)
                                            || input.key_pressed(egui::Key::Space),
                                    )
                                });
                                let focused = rail_focus.iter().position(|id| {
                                    ui.memory(|memory| memory.focused() == Some(*id))
                                });
                                if let Some(index) = focused {
                                    let activate_key = navigation.6;
                                    // Eguis button response handles the activation when
                                    // it reports a click. If it only reports focus, map
                                    // Enter/Space to the focused rail action here.
                                    if activate_key && !rail_clicked[index] {
                                        match index {
                                            0 => self.select_inspector_tab(
                                                crate::workspace::InspectorTab::References,
                                            ),
                                            1 => {
                                                let open = !self.brush_flyout_open;
                                                self.select_inspector_tab(
                                                    crate::workspace::InspectorTab::Brush,
                                                );
                                                self.show_controls = false;
                                                self.brush_flyout_open = open;
                                            }
                                            tool_index => {
                                                if let Some(entry) =
                                                    crate::studio_toolbar::TOOL_CATALOG
                                                        .get(tool_index - 2)
                                                {
                                                    self.select_toolbar_tool(
                                                        *entry,
                                                        session,
                                                        compact_rail,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    let destination = if navigation.0 {
                                        crate::studio_toolbar::adjacent_focus(
                                            index,
                                            rail_focus.len(),
                                            false,
                                        )
                                    } else if navigation.1 {
                                        crate::studio_toolbar::adjacent_focus(
                                            index,
                                            rail_focus.len(),
                                            true,
                                        )
                                    } else if navigation.2 {
                                        Some(0)
                                    } else if navigation.3 {
                                        Some(rail_focus.len() - 1)
                                    } else if navigation.4 {
                                        Some(index.saturating_sub(5))
                                    } else if navigation.5 {
                                        Some((index + 5).min(rail_focus.len() - 1))
                                    } else {
                                        None
                                    };
                                    if let Some(target) =
                                        destination.and_then(|index| rail_focus.get(index))
                                    {
                                        ui.memory_mut(|memory| memory.request_focus(*target));
                                        ctx.request_repaint();
                                    }
                                }
                            }
                            self.toolbar_focus_ids = rail_focus;
                            if self.test_path_dialog
                                && !self.test_direct_toolbar_logged
                                && let Some(rect) = egui::AreaState::load(
                                    ctx,
                                    egui::Id::new("tool palette"),
                                )
                                .map(|state| state.rect())
                            {
                                self.test_direct_toolbar_logged = true;
                                crate::studio_log!(
                                    "UI_TEST_DIRECT_TOOLBAR: controls={} direct={} references=true brush_library=true rect={:.1},{:.1},{:.1},{:.1} scale={:.2}",
                                    crate::studio_toolbar::TOOL_CATALOG.len() + 2,
                                    crate::studio_toolbar::TOOL_CATALOG.len(),
                                    rect.left(), rect.top(), rect.width(), rect.height(),
                                    ctx.pixels_per_point()
                                );
                            }
                        },
                    );
                            });
                    },
                );
            });
            let rect = palette_response.response.rect;
            self.toolbar_last_layout_key = Some(toolbar_layout_key);
            self.palette_rect = Some(rect);
            if self.test_path_dialog && palette_area_initialized {
                let marker = [
                    (screen.width() * 100.0).round() as i32,
                    (screen.height() * 100.0).round() as i32,
                    (rect.left() * 100.0).round() as i32,
                    (rect.top() * 100.0).round() as i32,
                    (rect.width() * 100.0).round() as i32,
                    (rect.height() * 100.0).round() as i32,
                    (ctx.pixels_per_point() * 1000.0).round() as i32,
                ];
                if self.test_direct_toolbar_visible != Some(marker) {
                    self.test_direct_toolbar_visible = Some(marker);
                    crate::studio_log!(
                        "UI_TEST_DIRECT_TOOLBAR_VISIBLE: controls={} direct={} screen={:.1}x{:.1} rect={:.1},{:.1},{:.1},{:.1} scale={:.2}",
                        crate::studio_toolbar::TOOL_CATALOG.len() + 2,
                        crate::studio_toolbar::TOOL_CATALOG.len(),
                        screen.width(),
                        screen.height(),
                        rect.left(),
                        rect.top(),
                        rect.width(),
                        rect.height(),
                        ctx.pixels_per_point()
                    );
                }
            }
            let compact_workspace = crate::studio_layout::compact_workspace_mode(screen);
            let active_compact_reference = self
                .compact_reference_index
                .min(self.references.len().saturating_sub(1));
            let compact_companions_visible = !(compact_workspace
                && (self.brush_flyout_open || self.show_controls && !self.references_pinned));
            let compact_layout_key = if compact_companions_visible {
                usize::from(self.layers_flyout_open) + usize::from(!self.references.is_empty())
            } else {
                0
            };
            let mut compact_panel_sizes =
                Vec::with_capacity(self.references.len() + usize::from(self.layers_flyout_open));
            if self.layers_flyout_open && compact_companions_visible {
                compact_panel_sizes.push(egui::vec2(
                    self.layers_flyout_size[0],
                    self.layers_flyout_size[1],
                ));
            }
            compact_panel_sizes.extend(self.references.iter().enumerate().filter_map(
                |(index, reference)| {
                    ((!compact_workspace || index == active_compact_reference)
                        && compact_companions_visible)
                        .then_some(egui::vec2(
                            reference.layout.size[0],
                            reference.layout.size[1],
                        ))
                },
            ));
            let compact_companion_panels = crate::studio_layout::compact_workspace_panel_rects(
                screen,
                rect,
                &compact_panel_sizes,
            );
            if self.test_path_dialog && compact_workspace {
                crate::studio_log!(
                    "UI_TEST_COMPACT_PLAN: viewport={:.1}x{:.1} palette={:.1},{:.1},{:.1},{:.1} panels={:?}",
                    screen.width(),
                    screen.height(),
                    rect.left(),
                    rect.top(),
                    rect.width(),
                    rect.height(),
                    compact_companion_panels,
                );
            }
            if self.test_path_dialog
                && compact_workspace
                && (self.brush_flyout_open || self.show_controls)
            {
                crate::studio_log!(
                    "UI_TEST_COMPACT_BRUSH_FOCUS: layers_hidden={} references_hidden={}",
                    self.layers_flyout_open,
                    self.references.len(),
                );
            }
            if self.test_path_dialog {
                let scale = ctx.pixels_per_point();
                let marker = [
                    (rect.left() * 100.0).round() as i32,
                    (rect.top() * 100.0).round() as i32,
                    (rect.width() * 100.0).round() as i32,
                    (rect.height() * 100.0).round() as i32,
                    (scale * 1000.0).round() as i32,
                ];
                if self.test_palette_rect_logged != Some(marker) {
                    self.test_palette_rect_logged = Some(marker);
                    crate::studio_log!(
                        "UI_TEST_PALETTE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        rect.left(),
                        rect.top(),
                        rect.width(),
                        rect.height(),
                        scale
                    );
                    crate::studio_log!(
                        "UI_TEST_PALETTE_CHROME_CLEARANCE: {:.1} {:.1}",
                        rect.top(),
                        contextual_options.response.rect.bottom(),
                    );
                }
            }
            if self.test_path_dialog
                && self.palette_dock == crate::workspace::PaletteDock::Top
                && !self.test_palette_clearance_logged
            {
                self.test_palette_clearance_logged = true;
                crate::studio_log!(
                    "UI_TEST_TOP_PALETTE_CLEARANCE: {:.1} {:.1}",
                    rect.top(),
                    contextual_options.response.rect.bottom(),
                );
            }
            let pointer = ctx.input(|input| input.pointer.interact_pos());
            let mut palette_position_updated = false;
            if palette_grip_drag_started {
                self.palette_dragging = true;
                if let Some(pointer) = pointer {
                    self.palette_drag_offset = [pointer.x - rect.left(), pointer.y - rect.top()];
                }
            }
            if (palette_grip_dragged || palette_grip_drag_stopped)
                && let Some(pointer) = pointer
            {
                let clamped = clamp_reference_position(
                    [
                        pointer.x - self.palette_drag_offset[0],
                        pointer.y - self.palette_drag_offset[1],
                    ],
                    [rect.width(), rect.height()],
                    palette_viewport,
                );
                self.palette_position = [clamped.x, clamped.y];
                palette_position_updated = true;
            }
            if palette_grip_drag_stopped {
                let position = if palette_position_updated {
                    egui::pos2(self.palette_position[0], self.palette_position[1])
                } else {
                    rect.min
                };
                let dragged_rect = egui::Rect::from_min_size(position, rect.size());
                self.palette_dock =
                    crate::studio_layout::snap_palette(palette_viewport, dragged_rect);
                self.palette_dragging = false;
                workspace_changed = true;
            }
            if !palette_position_updated {
                let clamped = clamp_reference_position(
                    [rect.min.x, rect.min.y],
                    [rect.width(), rect.height()],
                    palette_viewport,
                );
                self.palette_position = [clamped.x, clamped.y];
            }
            if old_tool != self.tool {
                session.mouse(MouseEvent::Interrupted, 0);
                self.edit_pointer = None;
                self.edit_mapping = None;
                self.edit_points.clear();
                self.vector_drag_path = None;
                self.vector_drag_node = None;
                self.vector_drag_handle = None;
                if self.tool != EditTool::VectorPath {
                    self.vector_node_editor = None;
                    self.vector_handle_editor = None;
                }
            }

            egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
                let project = session.live().project();
                let save_status = if self.recovery_saving {
                    "Saving recovery"
                } else if project.dirty() && self.recovery.is_some() {
                    "Unsaved changes · recovery available"
                } else if project.dirty() {
                    "Unsaved changes"
                } else if self.store.is_some() {
                    "Saved"
                } else {
                    "Untitled document"
                };
                if compact_workspace {
                    ui.horizontal(|ui| {
                        if compact_toolbar_chrome_gutter > 0.0 {
                            ui.add_space(compact_toolbar_chrome_gutter);
                            ui.strong(match save_status {
                                "Unsaved changes · recovery available" => {
                                    "Unsaved · recovery ready"
                                }
                                "Unsaved changes" => "Unsaved",
                                status => status,
                            });
                        } else {
                            ui.strong(save_status);
                        }
                        ui.separator();
                        if let Some(error) = session.live().document_error() {
                            ui.colored_label(egui::Color32::LIGHT_RED, error);
                        } else {
                            ui.small(format!(
                                "{} × {} px · {} dpi",
                                project.state().width,
                                project.state().height,
                                project.state().dpi
                            ));
                        }
                    })
                    .response
                    .on_hover_text(&self.status);
                } else {
                    ui.horizontal(|ui| {
                        ui.strong(save_status);
                        ui.separator();
                        if let Some(error) = session.live().document_error() {
                            ui.colored_label(egui::Color32::LIGHT_RED, error);
                        } else {
                            ui.label(&self.status);
                        }
                    });
                    ui.small(format!(
                        "{} × {} px · {} dpi",
                        session.live().project().state().width,
                        session.live().project().state().height,
                        session.live().project().state().dpi
                    ));
                }
            });

            self.inspector_rect = None;
            if self.show_controls && !self.welcome && !self.new_dialog && !self.recovery_manager {
                let mut controls_open = true;
                let mut close_inspector_requested = false;
                let mut remove_reference = None;
                let mut selected_reference = None;
                let dock_width = crate::studio_layout::inspector_dock_width(
                    screen,
                    self.inspector_width,
                    self.inspector_width_customized,
                );
                let inspector_default_width = self.inspector_width;
                let desktop_dock = dock_width.is_some();
                let inspector_viewport = crate::studio_layout::inspector_safe_viewport(
                    screen,
                    contextual_options.response.rect.bottom() + 8.0,
                    96.0,
                );
                let compact_drawer_width = if desktop_dock {
                    None
                } else {
                    crate::studio_layout::inspector_drawer_width(
                        inspector_viewport,
                        palette_response.response.rect.width(),
                        self.compact_inspector_size[0],
                    )
                };
                let full_sheet = !desktop_dock
                    && (crate::studio_layout::inspector_uses_full_sheet(inspector_viewport)
                        || compact_drawer_width.is_none());
                let mut compact_size = crate::studio_layout::inspector_compact_size(
                    inspector_viewport,
                    egui::vec2(
                        self.compact_inspector_size[0],
                        self.compact_inspector_size[1],
                    ),
                );
                if let Some(width) = compact_drawer_width {
                    compact_size.x = width;
                }
                let inspector_panel_width = dock_width.unwrap_or(compact_size.x);
                let saved_drawer_width_was_adapted = compact_drawer_width
                    .is_some_and(|width| width + 0.5 < self.compact_inspector_size[0]);
                // When the drawer is temporarily narrowed to protect the
                // canvas, place it at the far edge. Reusing a previously
                // saved roomy-window x coordinate can waste the canvas strip
                // even though the compact panel fits at the edge.
                let compact_rect = crate::studio_layout::compact_inspector_rect(
                    inspector_viewport,
                    palette_response.response.rect,
                    compact_size,
                    egui::pos2(
                        self.compact_inspector_position[0],
                        self.compact_inspector_position[1],
                    ),
                    saved_drawer_width_was_adapted,
                );
                let compact_size = compact_rect.size();
                let compact_pos = compact_rect.min;
                let panel_frame = crate::ui_tokens::floating_panel_frame(&ctx.style().visuals);
                // `Frame::total_margin` includes both inner padding and the
                // border. The Inspector content width must account for all
                // of it: otherwise egui sees a child two points wider than
                // the saved panel width and expands the SidePanel on every
                // frame.
                let frame_inset = panel_frame.total_margin().sum().x;
                let draw_contents = |ui: &mut egui::Ui| {
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_INSPECTOR_INNER_BEFORE: max={:?} avail={:.1} min={:?}",
                            ui.max_rect(),
                            ui.available_width(),
                            ui.min_rect()
                        );
                    }
                    // Horizontal-wrapped brush presets and the tab row can
                    // otherwise report an unbounded desired width through the
                    // vertical ScrollArea. Clamp the panel's content viewport
                    // to the outer dock/overlay width so the side panel cannot
                    // reserve or hit-test beyond the actual window edge.
                    let content_width = (inspector_panel_width - frame_inset).max(180.0);
                    ui.set_max_width(content_width);
                    ui.set_width(content_width);
                    // The selected section tab names compact drawers. Keep a
                    // separate title only for the roomy dock and full sheet;
                    // otherwise the fixed close action shares the tab row.
                    if desktop_dock || full_sheet {
                        ui.horizontal(|ui| {
                            ui.heading("Inspector");
                            let close_width = if full_sheet { 76.0 } else { 44.0 };
                            ui.add_space((ui.available_width() - close_width).max(0.0));
                            let close = if full_sheet {
                                ui.add_sized([close_width, 44.0], egui::Button::new("Canvas"))
                            } else {
                                ui.add_sized([close_width, 44.0], egui::Button::new("×"))
                                    .on_hover_text("Close Inspector")
                            };
                            close.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    if full_sheet {
                                        "Return to canvas"
                                    } else {
                                        "Close Inspector"
                                    },
                                )
                            });
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_INSPECTOR_CLOSE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    close.rect.left(),
                                    close.rect.top(),
                                    close.rect.width(),
                                    close.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                            if close.clicked() {
                                close_inspector_requested = true;
                            }
                        });
                        if full_sheet {
                            ui.small("Return to the canvas without changing the active tool");
                        }
                    }
                    // Keep one ordered, horizontally scrolling navigation
                    // strip in every Inspector layout. Compact drawers reserve
                    // a fixed close action beside the strip so it never scrolls
                    // out of reach.
                    let tab_items = [
                        (crate::workspace::InspectorTab::Layers, "Layers", "Layers"),
                        (crate::workspace::InspectorTab::Brush, "Brush", "Brush"),
                        (crate::workspace::InspectorTab::Edit, "Edit", "Edit"),
                        (crate::workspace::InspectorTab::Color, "Color", "Color"),
                        (
                            crate::workspace::InspectorTab::References,
                            "References",
                            "References",
                        ),
                    ];
                    let compact_drawer = !desktop_dock && !full_sheet;
                    if compact_drawer {
                        ui.horizontal(|ui| {
                            let tab_strip_width = (content_width
                                - 44.0
                                - ui.spacing().item_spacing.x)
                                .max(1.0);
                            let tab_scroll = egui::ScrollArea::horizontal()
                                .id_salt("studio-inspector-tabs-compact")
                                .max_height(44.0)
                                .max_width(tab_strip_width)
                                .scroll_source(egui::containers::scroll_area::ScrollSource::ALL)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        for &(tab, label, visible_label) in &tab_items {
                                            let (response, changed) =
                                                inspector_tab_button_named(
                                                    ui,
                                                    &mut self.inspector_tab,
                                                    tab,
                                                    label,
                                                    visible_label,
                                                    visible_label.len() as f32 * 7.0 + 20.0,
                                                );
                                            workspace_changed |= changed;
                                            if changed || response.gained_focus() {
                                                response.scroll_to_me(Some(egui::Align::Center));
                                            }
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_INSPECTOR_TAB_RECT: {label} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    response.rect.left(),
                                                    response.rect.top(),
                                                    response.rect.width(),
                                                    response.rect.height(),
                                                    ui.ctx().pixels_per_point(),
                                                );
                                            }
                                        }
                                    });
                                });
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_INSPECTOR_TAB_SCROLL: {:.1} {:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
                                    tab_scroll.inner_rect.left(),
                                    tab_scroll.inner_rect.top(),
                                    tab_scroll.inner_rect.width(),
                                    tab_scroll.inner_rect.height(),
                                    tab_scroll.state.offset.x,
                                    tab_scroll.content_size.x,
                                    ctx.pixels_per_point(),
                                );
                            }
                            let close = ui
                                .add_sized([44.0, 44.0], egui::Button::new("×"))
                                .on_hover_text("Close Inspector");
                            close.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    "Close Inspector",
                                )
                            });
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_INSPECTOR_COMPACT_CLOSE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    close.rect.left(),
                                    close.rect.top(),
                                    close.rect.width(),
                                    close.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                            if close.clicked() {
                                close_inspector_requested = true;
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            egui::ScrollArea::horizontal()
                                .id_salt("studio-inspector-tabs")
                                .max_height(44.0)
                                .max_width(content_width.max(1.0))
                                .scroll_source(egui::containers::scroll_area::ScrollSource::ALL)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if desktop_dock {
                                            ui.spacing_mut().item_spacing.x = 1.0;
                                        }
                                        for &(tab, label, visible_label) in &tab_items {
                                            let (response, changed) =
                                                inspector_tab_button_named(
                                                    ui,
                                                    &mut self.inspector_tab,
                                                    tab,
                                                    label,
                                                    visible_label,
                                                    visible_label.len() as f32 * 7.0 + 20.0,
                                                );
                                            workspace_changed |= changed;
                                            if changed || response.gained_focus() {
                                                response.scroll_to_me(Some(egui::Align::Center));
                                            }
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_INSPECTOR_TAB_RECT: {label} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    response.rect.left(),
                                                    response.rect.top(),
                                                    response.rect.width(),
                                                    response.rect.height(),
                                                    ui.ctx().pixels_per_point(),
                                                );
                                            }
                                        }
                                    });
                                });
                        });
                    }
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_INSPECTOR_AFTER_TABS: max={:?} avail={:.1} min={:?}",
                            ui.max_rect(),
                            ui.available_width(),
                            ui.min_rect()
                        );
                    }
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_WORKSPACE_CONTROLS_ACTIVE: {:?}",
                            self.inspector_tab
                        );
                    }
                    if desktop_dock {
                        ui.separator();
                    } else {
                        // The selected tab already provides a strong section
                        // boundary. Avoid spending a second row on chrome in
                        // a compact drawer so one complete preset remains
                        // visible above the fold.
                        ui.add_space(2.0);
                    }
                    let inspector_content_height = ui.available_height().max(1.0);
                    let pointer_hover_position = ctx.input(|input| input.pointer.hover_pos());
                    let pointer_over_reference_preview = self.inspector_tab
                        == crate::workspace::InspectorTab::References
                        && pointer_hover_position.is_some_and(|pointer| {
                            self.references.iter().any(|reference| {
                                reference
                                    .viewport
                                    .is_some_and(|viewport| viewport.contains(pointer))
                            })
                        });
                    let mut inspector_scroll_source =
                        egui::containers::scroll_area::ScrollSource::ALL;
                    // A wheel gesture over a reference image zooms that image;
                    // elsewhere the same wheel still scrolls Inspector content.
                    inspector_scroll_source.mouse_wheel = !pointer_over_reference_preview;
                    ui.scope(|ui| {
                        // A floating scrollbar stays visible on hover while
                        // avoiding a wide reserved gutter that was inflating
                        // the right dock beyond its canvas budget.
                        let scroll = &mut ui.spacing_mut().scroll;
                        scroll.floating = true;
                        scroll.floating_width = 8.0;
                        scroll.floating_allocated_width = 0.0;
                        // Preserve each tool's own scroll position. Sharing a
                        // single scroll state made the Color controls inherit
                        // the Layers mask editor's deep scroll offset.
                        let selected_tab = self.inspector_tab;
                        let inspector_test_mode = self.test_path_dialog;
                        let tab_scroll = egui::ScrollArea::vertical()
                            .id_salt(("studio-inspector-content", selected_tab))
                            .scroll_source(inspector_scroll_source)
                            .max_height(inspector_content_height)
                            .max_width(content_width)
                            .auto_shrink([false, false]);
                        let mut draw_tab = |ui: &mut egui::Ui| {
                            ui.set_max_width(content_width);
                            // Keep the ScrollArea's inner width. For vertical
                            // scrolling egui reserves a scrollbar gutter in
                            // the outer viewport; forcing the child back to
                            // the full outer width makes the SidePanel expand
                            // beyond its saved viewport budget.
                            if self.test_path_dialog {
                                crate::studio_log!("UI_TEST_INSPECTOR_SCROLL_CONTENT: max={:?} clip={:?} avail={:.1} min={:?}", ui.max_rect(), ui.clip_rect(), ui.available_width(), ui.min_rect());
                            }
                            match selected_tab {
                            crate::workspace::InspectorTab::Layers => {
                                let mut drag_ui = LayerDragUi {
                                    handles: &mut self.layer_drag_handles,
                                    drop_targets: &mut self.layer_drop_targets,
                                    source: self.layer_drag_source,
                                    target: self.layer_drag_target,
                                };
                                let mut thumbnail_context = LayerThumbnailContext {
                                    cache: &mut self.layer_thumbnail_cache,
                                    document_epoch: self.layer_thumbnail_document_epoch,
                                };
                                layer_flyout_contents(
                                    ui,
                                    session.live_mut().project_mut(),
                                    &mut thumbnail_context,
                                    actions,
                                    LayerFlyoutOptions {
                                        test_mode: self.test_path_dialog,
                                        compact: !desktop_dock,
                                        inspector_mode: true,
                                        editing_mask: self.mask_editing_layer,
                                        selected_mask_target: self.mask_target_layer,
                                        selected_vector_path: self.selected_vector_path,
                                    },
                                    &mut drag_ui,
                                );
                            }
                            crate::workspace::InspectorTab::Brush => {
                                let project = session.live_mut().project_mut();
                                let mut fully_visible_preset_cards = 0usize;
                                if desktop_dock {
                                    crate::ui_tokens::section_heading(
                                        ui,
                                        "Brush",
                                        Some(brush_display_name(project.brush.kind)),
                                    );
                                } else if content_width >= 250.0 {
                                    ui.horizontal(|ui| {
                                        ui.strong(brush_display_name(project.brush.kind));
                                        ui.weak("Brush library");
                                    });
                                }
                                // On a compact drawer, put a real preset before
                                // the preview so a brush can be switched
                                // without scrolling. Roomy layouts keep the
                                // current-brush preview at the top.
                                if content_width >= 250.0 {
                                    show_active_brush_preview(
                                        ui,
                                        &project.brush,
                                        &mut self.brush_preview,
                                        self.test_path_dialog,
                                        &mut self.test_brush_preview_logged,
                                        &mut self.status,
                                    );
                                }
                                if self.test_path_dialog {
                                    crate::studio_log!("UI_TEST_INSPECTOR_BEFORE_PRESETS: max={:?} avail={:.1} min={:?}", ui.max_rect(), ui.available_width(), ui.min_rect());
                                }
                                if content_width < 250.0 {
                                    // A 640×480 drawer has room for a useful
                                    // preset only if search and category do
                                    // not consume separate rows. Keep the
                                    // favorite toggle touch-sized and retain
                                    // a full-width search field beside it.
                                    ui.horizontal(|ui| {
                                        let favorite_toggle = ui
                                            .add_sized(
                                                [36.0, 32.0],
                                                egui::Button::new("★")
                                                    .selected(self.favorites_only),
                                            )
                                            .on_hover_text(if self.favorites_only {
                                                "Show all brush presets"
                                            } else {
                                                "Show favorite brush presets"
                                            });
                                        favorite_toggle.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                true,
                                                if self.favorites_only {
                                                    "Show all brush presets"
                                                } else {
                                                    "Show favorite brush presets"
                                                },
                                            )
                                        });
                                        if favorite_toggle.clicked() {
                                            self.favorites_only = !self.favorites_only;
                                        }
                                        ui.add_sized(
                                            [ui.available_width(), 32.0],
                                            egui::TextEdit::singleline(&mut self.brush_search)
                                                .hint_text("Search brushes"),
                                        );
                                    });
                                } else {
                                    ui.horizontal(|ui| {
                                        if ui.selectable_label(!self.favorites_only, "All").clicked() {
                                            self.favorites_only = false;
                                        }
                                        if ui.selectable_label(self.favorites_only, "★ Favorites").clicked() {
                                            self.favorites_only = true;
                                        }
                                    });
                                    ui.add_sized(
                                        [ui.available_width(), 32.0],
                                        egui::TextEdit::singleline(&mut self.brush_search)
                                            .hint_text("Search brushes"),
                                    );
                                }
                                let query = self.brush_search.trim().to_lowercase();
                                let kinds = [
                                    BrushKind::Round,
                                    BrushKind::Ink,
                                    BrushKind::Pencil,
                                    BrushKind::Marker,
                                    BrushKind::Airbrush,
                                    BrushKind::Soft,
                                    BrushKind::Textured,
                                    BrushKind::Calligraphy,
                                    BrushKind::Eraser,
                                    BrushKind::Wash,
                                ];
                                let visible: Vec<_> = kinds
                                    .into_iter()
                                    .filter(|kind| {
                                        (!self.favorites_only || self.favorite_brushes.contains(kind))
                                            && (query.is_empty()
                                                || brush_display_name(*kind).to_lowercase().contains(&query))
                                    })
                                    .collect();
                                if visible.is_empty() {
                                    ui.weak(if self.favorites_only {
                                        "No favorites yet. Add a brush with its star."
                                    } else {
                                        "No brushes match this search."
                                    });
                                }
                                // Fixed-width columns keep a vertical Inspector
                                // from growing sideways when its preset gallery
                                // has more cards than fit in the current view.
                                // At compact widths, a single full-width card
                                // remains an easy touch target.
                                let preset_columns = usize::from(content_width >= 320.0) + 1;
                                ui.columns(preset_columns, |columns| {
                                    for (index, kind) in visible.into_iter().enumerate() {
                                        let column = &mut columns[index % preset_columns];
                                        column.vertical(|ui| {
                                            let preview = self.brush_preset_texture(ui.ctx(), kind);
                                            let width = ui.available_width().clamp(120.0, 220.0);
                                            let (activated, preset_rect) = brush_preset_card_with_preview(
                                                ui,
                                                kind,
                                                project.brush.kind == kind,
                                                project.brush.color,
                                                width,
                                                64.0,
                                                preview,
                                            );
                                            if self.test_path_dialog {
                                                let ppp = ui.ctx().pixels_per_point();
                                                let marker = [
                                                    (preset_rect.left() * 100.0).round() as i32,
                                                    (preset_rect.top() * 100.0).round() as i32,
                                                    (preset_rect.width() * 100.0).round() as i32,
                                                    (preset_rect.height() * 100.0).round() as i32,
                                                    (ppp * 1000.0).round() as i32,
                                                ];
                                                let changed = if let Some((_, previous)) = self
                                                    .test_inspector_brush_rects
                                                    .iter_mut()
                                                    .find(|(previous_kind, _)| *previous_kind == kind)
                                                {
                                                    let changed = *previous != marker;
                                                    *previous = marker;
                                                    changed
                                                } else {
                                                    self.test_inspector_brush_rects
                                                        .push((kind, marker));
                                                    true
                                                };
                                                if changed {
                                                crate::studio_log!(
                                                    "UI_TEST_INSPECTOR_BRUSH_PRESET_RECT: {:?} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    kind,
                                                    preset_rect.left(),
                                                    preset_rect.top(),
                                                    preset_rect.width(),
                                                    preset_rect.height(),
                                                    ppp,
                                                );
                                                }
                                            }
                                            if ui.clip_rect().contains_rect(preset_rect) {
                                                fully_visible_preset_cards += 1;
                                            }
                                            if activated {
                                                self.set_brush_preset(&mut project.brush, kind);
                                                if self.test_path_dialog {
                                                    crate::studio_log!(
                                                        "UI_TEST_INSPECTOR_BRUSH_SELECTED: {:?}",
                                                        project.brush.kind
                                                    );
                                                }
                                            }
                                            let favorite = self.favorite_brushes.contains(&kind);
                                            if ui
                                                .small_button(if favorite { "★ Favorite" } else { "☆ Favorite" })
                                                .on_hover_text(if favorite {
                                                    "Remove from favorites"
                                                } else {
                                                    "Add to favorites"
                                                })
                                                .clicked()
                                            {
                                                if favorite {
                                                    self.favorite_brushes.retain(|item| *item != kind);
                                                } else if self.favorite_brushes.len()
                                                    < crate::workspace::MAX_FAVORITE_BRUSHES
                                                {
                                                    self.favorite_brushes.push(kind);
                                                } else {
                                                    self.status = format!(
                                                        "Favorites are limited to {} brushes",
                                                        crate::workspace::MAX_FAVORITE_BRUSHES
                                                    );
                                                }
                                                workspace_changed = true;
                                            }
                                        });
                                    }
                                });
                                if content_width < 250.0 {
                                    show_active_brush_preview(
                                        ui,
                                        &project.brush,
                                        &mut self.brush_preview,
                                        self.test_path_dialog,
                                        &mut self.test_brush_preview_logged,
                                        &mut self.status,
                                    );
                                }
                                if self.test_path_dialog {
                                    crate::studio_log!("UI_TEST_INSPECTOR_AFTER_PRESETS: max={:?} clip={:?} avail={:.1} min={:?}", ui.max_rect(), ui.clip_rect(), ui.available_width(), ui.min_rect());
                                }
                                if self.test_path_dialog {
                                    crate::studio_log!("UI_TEST_BRUSH_PANEL_VISIBLE");
                                    crate::studio_log!("UI_TEST_BRUSH_PRESET_PREVIEWS: {}", self.brush_preset_previews.len());
                                    let visible_state =
                                        (desktop_dock, fully_visible_preset_cards);
                                    if self.test_inspector_brush_visible_cards
                                        != Some(visible_state)
                                    {
                                        self.test_inspector_brush_visible_cards =
                                            Some(visible_state);
                                        crate::studio_log!(
                                            "UI_TEST_INSPECTOR_BRUSH_VISIBLE_CARDS: {fully_visible_preset_cards} mode={}",
                                            if desktop_dock { "dock" } else { "overlay" }
                                        );
                                    }
                                }
                                if content_width < 250.0 {
                                    ui.label("Size");
                                    ui.add_sized(
                                        [content_width, 24.0],
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .show_value(true),
                                    );
                                    ui.label("Opacity");
                                    ui.add_sized(
                                        [content_width, 24.0],
                                        egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                            .show_value(true),
                                    );
                                    ui.label("Flow");
                                    ui.add_sized(
                                        [content_width, 24.0],
                                        egui::Slider::new(&mut project.brush.flow, 0.01..=1.0)
                                            .show_value(true),
                                    );
                                } else {
                                    ui.add(
                                        egui::Slider::new(&mut project.brush.size, 1.0..=256.0)
                                            .text("Size"),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut project.brush.opacity, 0.0..=1.0)
                                            .text("Opacity"),
                                    );
                                    ui.add(
                                        egui::Slider::new(&mut project.brush.flow, 0.01..=1.0)
                                            .text("Flow"),
                                    );
                                }
                                ui.horizontal(|ui| {
                                    let _ = color_swatch(ui, project.brush.color, "Current brush color", true, 30.0);
                                    if ui.button("Color controls").clicked() {
                                        self.inspector_tab = crate::workspace::InspectorTab::Color;
                                        workspace_changed = true;
                                    }
                                });
                                ui.collapsing("Brush dynamics", |ui| {
                                    ui.add(egui::Slider::new(&mut project.brush.hardness, 0.0..=1.0).text("Hardness"));
                                    ui.add(egui::Slider::new(&mut project.brush.spacing, 0.02..=1.0).text("Spacing"));
                                    ui.add(egui::Slider::new(&mut project.brush.smoothing, 0.0..=1.0).text("Stabilization"));
                                    ui.checkbox(&mut project.brush.pressure_size, "Pressure controls size");
                                    ui.checkbox(&mut project.brush.pressure_opacity, "Pressure controls opacity");
                                    ui.checkbox(&mut project.brush.tilt, "Use pen tilt when available");
                                    ui.add(egui::Slider::new(&mut project.brush.angle, -std::f64::consts::PI..=std::f64::consts::PI).text("Pattern angle"));
                                });
                                if self.test_path_dialog {
                                    let rect = ui.min_rect();
                                    crate::studio_log!("UI_TEST_BRUSH_WINDOW_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}", rect.left(), rect.top(), rect.width(), rect.height(), ui.ctx().pixels_per_point());
                                }
                            }
                            crate::workspace::InspectorTab::Edit => {
                                let project = session.live_mut().project_mut();
                                crate::ui_tokens::section_heading(ui, "Selected vector", None);
                                let selected_path = self.selected_vector_path.and_then(|path_id| {
                                    project.state().layers.iter().find_map(|layer| {
                                        (layer.visible && !layer.locked)
                                            .then(|| {
                                                layer
                                                    .vector_paths
                                                    .iter()
                                                    .find(|path| path.id == path_id)
                                            })
                                            .flatten()
                                            .cloned()
                                    })
                                });
                                if let Some(path) = selected_path {
                                    vector_path_inspector_contents(
                                        ui,
                                        &path,
                                        [
                                            f64::from(project.state().width),
                                            f64::from(project.state().height),
                                        ],
                                        project.brush.color,
                                        VectorPathInspectorState {
                                            node_editor: &mut self.vector_node_editor,
                                            handle_editor: &mut self.vector_handle_editor,
                                            pending_style: &mut self.pending_vector_style,
                                            canvas_input_exclusions: &mut self
                                                .canvas_input_exclusions,
                                        },
                                        actions,
                                        self.test_path_dialog,
                                    );
                                } else {
                                    let selected_layer = project.state().selected;
                                    let vector_paths = project
                                        .state()
                                        .layers
                                        .iter()
                                        .find(|layer| layer.id == selected_layer)
                                        .map(|layer| layer.vector_paths.clone())
                                        .unwrap_or_default();
                                    if vector_paths.is_empty() {
                                        ui.label("Select or draw an editable path on the canvas.");
                                    } else {
                                        ui.label("Choose a path from the active layer:");
                                        for path in vector_paths {
                                            let label = format!("Path {} · {} anchors", path.id, path.anchor_points().len());
                                            let select = ui.add_sized(
                                                [ui.available_width(), 44.0],
                                                egui::Button::new(label),
                                            );
                                            select.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    format!("Select vector path {}", path.id),
                                                )
                                            });
                                            if select.clicked() {
                                                actions.push(Action::SelectVectorPath(path.id));
                                            }
                                        }
                                    }
                                }
                                ui.separator();
                                crate::ui_tokens::section_heading(ui, "Canvas and selection", None);
                                let mut transparent = project.state().background.is_none();
                                if ui.checkbox(&mut transparent, "Transparent background").changed()
                                    && let Err(error) = project.edit(|state| {
                                        state.background = if transparent { None } else { Some([255; 3]) };
                                        Ok(())
                                    })
                                {
                                    self.status = error.to_string();
                                }
                                ui.collapsing("Edit selected pixels", |ui| {
                                    ui.label("Selected layer only; edits are clipped to the canvas.");
                                    ui.label("Drag the selection to move it; use its handles to scale or rotate. Shift snaps rotation to 15°. Escape cancels.");
                                    ui.horizontal(|ui| {
                                        ui.label("Move X/Y");
                                        ui.add(egui::DragValue::new(&mut self.transform_offset[0]).range(-4096.0..=4096.0));
                                        ui.add(egui::DragValue::new(&mut self.transform_offset[1]).range(-4096.0..=4096.0));
                                    });
                                    ui.add(egui::Slider::new(&mut self.transform_scale, 0.1..=4.0).text("Scale"));
                                    ui.add(egui::Slider::new(&mut self.transform_angle, -180.0..=180.0).text("Rotation"));
                                    let bounds = project.state().selection.as_ref().map(Selection::bounds).unwrap_or([0.0, 0.0, project.state().width as f64, project.state().height as f64]);
                                    let cx = (bounds[0] + bounds[2]) / 2.0;
                                    let cy = (bounds[1] + bounds[3]) / 2.0;
                                    if ui.button("Apply transform").clicked() {
                                        let angle = self.transform_angle.to_radians();
                                        let (sin, cos) = angle.sin_cos();
                                        let c = cos * self.transform_scale;
                                        let b = sin * self.transform_scale;
                                        actions.push(Action::Transform([c, b, -b, c, cx - c * cx + b * cy + self.transform_offset[0], cy - b * cx - c * cy + self.transform_offset[1]]));
                                    }
                                    ui.horizontal(|ui| {
                                        if ui.button("Flip H").clicked() { actions.push(Action::Transform([-1.0, 0.0, 0.0, 1.0, 2.0 * cx, 0.0])); }
                                        if ui.button("Flip V").clicked() { actions.push(Action::Transform([1.0, 0.0, 0.0, -1.0, 0.0, 2.0 * cy])); }
                                    });
                                    if ui.add_enabled(project.state().selection.is_some(), egui::Button::new("Crop to selection")).clicked() { actions.push(Action::Crop); }
                                });
                            }
                            crate::workspace::InspectorTab::Color => {
                                let project = session.live_mut().project_mut();
                                crate::ui_tokens::section_heading(ui, "Color", Some("sRGB"));
                                egui::Frame::new()
                                    .fill(ui.visuals().widgets.inactive.bg_fill)
                                    .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
                                    .corner_radius(12.0)
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            let color = egui::Color32::from_rgb(
                                                project.brush.color[0],
                                                project.brush.color[1],
                                                project.brush.color[2],
                                            );
                                            let (sample_rect, sample) = ui.allocate_exact_size(
                                                egui::vec2(44.0, 44.0),
                                                egui::Sense::hover(),
                                            );
                                            ui.painter().rect_filled(sample_rect, 8.0, color);
                                            ui.painter().rect_stroke(
                                                sample_rect,
                                                8.0,
                                                ui.visuals().widgets.noninteractive.bg_stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                            sample.widget_info(|| egui::WidgetInfo::labeled(
                                                egui::WidgetType::Label,
                                                true,
                                                format!(
                                                    "Current paint color {}",
                                                    crate::color_controls::format_hex_rgb(project.brush.color)
                                                ),
                                            ));
                                            ui.vertical(|ui| {
                                                ui.strong("Current paint");
                                                ui.label(crate::color_controls::format_hex_rgb(
                                                    project.brush.color,
                                                ));
                                            });
                                            ui.color_edit_button_srgb(&mut project.brush.color);
                                        });
                                    });
                                // Keep favorite colors before the larger HSV
                                // controls so the common choices stay visible.
                                saved_color_palette_contents(
                                    ui,
                                    &mut project.brush.color,
                                    &mut self.saved_color_swatches,
                                    self.test_path_dialog,
                                    &mut self.test_color_palette_logged,
                                    &mut workspace_changed,
                                    &mut self.status,
                                );
                                ui.label("Recent colors");
                                ui.horizontal_wrapped(|ui| {
                                    for color in self.recent_brush_colors.clone() {
                                        if color_swatch(ui, color, &format!("Use recent color {}", crate::color_controls::format_hex_rgb(color)), project.brush.color == color, 36.0) { project.brush.color = color; }
                                    }
                                });
                                let mut hsv = crate::color_controls::rgb_to_hsv(project.brush.color);
                                if hsv[1] > 0.01 && hsv[2] > 0.01 { self.color_hue = hsv[0]; }
                                let mut selected_hue = None;
                                let mut selected_sv = None;
                                let mut wheel_rect = None;
                                if ui.available_width() >= 300.0 {
                                    ui.horizontal(|ui| {
                                        let (selected, wheel) = hue_selection_wheel(
                                            ui,
                                            self.color_hue,
                                            hsv[1],
                                            hsv[2],
                                        );
                                        selected_hue = selected;
                                        wheel_rect = Some(wheel.rect);
                                        selected_sv = saturation_value_field(
                                            ui,
                                            self.color_hue,
                                            hsv[1],
                                            hsv[2],
                                        );
                                    });
                                } else {
                                    let (selected, wheel) = hue_selection_wheel(
                                        ui,
                                        self.color_hue,
                                        hsv[1],
                                        hsv[2],
                                    );
                                    selected_hue = selected;
                                    wheel_rect = Some(wheel.rect);
                                    selected_sv = saturation_value_field(
                                        ui,
                                        self.color_hue,
                                        hsv[1],
                                        hsv[2],
                                    );
                                }
                                if self.test_path_dialog && let Some(rect) = wheel_rect {
                                    crate::studio_log!("UI_TEST_INSPECTOR_COLOR_WHEEL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}", rect.left(), rect.top(), rect.width(), rect.height(), ui.ctx().pixels_per_point());
                                }
                                if let Some(hue) = selected_hue { self.color_hue = hue; }
                                if let Some([saturation, value]) = selected_sv { hsv[1] = saturation; hsv[2] = value; }
                                project.brush.color = crate::color_controls::hsv_to_rgb([self.color_hue, hsv[1], hsv[2]]);
                                let slider_width = ui.available_width();
                                ui.add_sized([slider_width, 44.0], egui::Slider::new(&mut hsv[1], 0.0..=1.0).text("Saturation"));
                                let slider_width = ui.available_width();
                                ui.add_sized([slider_width, 44.0], egui::Slider::new(&mut hsv[2], 0.0..=1.0).text("Brightness"));
                                project.brush.color = crate::color_controls::hsv_to_rgb([self.color_hue, hsv[1], hsv[2]]);
                                let current_hex = crate::color_controls::format_hex_rgb(project.brush.color);
                                if self.hex_color_for != Some(project.brush.color) {
                                    self.hex_color.clone_from(&current_hex);
                                    self.hex_color_for = Some(project.brush.color);
                                }
                                ui.horizontal(|ui| {
                                    ui.label("HEX");
                                    let response = ui.add_sized([100.0, 44.0], egui::TextEdit::singleline(&mut self.hex_color).char_limit(7).desired_width(100.0).hint_text("#RRGGBB"));
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_COLOR_HEX_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                            response.rect.left(),
                                            response.rect.top(),
                                            response.rect.width(),
                                            response.rect.height(),
                                            ui.ctx().pixels_per_point()
                                        );
                                    }
                                    if ui.add_sized([76.0, 44.0], egui::Button::new("Apply")).clicked() || (response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter))) {
                                        if let Some(color) = crate::color_controls::parse_hex_rgb(&self.hex_color) { project.brush.color = color; self.hex_color_for = Some(color); }
                                        else { self.status = "Enter a six-digit color such as #C55CFF".into(); }
                                    }
                                });
                                ui.horizontal(|ui| {
                                    let eyedropper = crate::studio_icons::action_button(
                                        ui,
                                        crate::studio_icons::Icon::Eyedropper,
                                        "Eyedropper",
                                        Some("I"),
                                        self.tool == EditTool::Eyedropper,
                                        true,
                                        [44.0, 44.0],
                                    );
                                    if eyedropper.clicked() {
                                        self.tool = EditTool::Eyedropper;
                                        close_inspector_requested = true;
                                    }
                                });
                            }
                            crate::workspace::InspectorTab::References => {
                                let compact_reference_view =
                                    content_width.min(ui.available_width()) < 250.0;
                                if self.test_path_dialog {
                                    crate::studio_log!(
                                        "UI_TEST_REFERENCE_COMPACT_MODE: preferred={content_width:.1} actual={:.1} compact={compact_reference_view}",
                                        ui.available_width(),
                                    );
                                }
                                if self.references.is_empty() {
                                    crate::ui_tokens::section_heading(
                                        ui,
                                        "References",
                                        Some(&format!(
                                            "0/{}",
                                            crate::workspace::MAX_REFERENCES
                                        )),
                                    );
                                    if ui
                                        .add_enabled(
                                            self.references.len()
                                                < crate::workspace::MAX_REFERENCES,
                                            egui::Button::new("＋ Add images"),
                                        )
                                        .clicked()
                                    {
                                        self.picker = Some(FileRequest::AddReferences);
                                    }
                                    ui.weak("Add images to keep visual guides beside the canvas.");
                                } else {
                                    let active = self
                                        .compact_reference_index
                                        .min(self.references.len() - 1);
                                    let reference_count = self.references.len();
                                    if !compact_reference_view {
                                        crate::ui_tokens::section_heading(
                                            ui,
                                            "References",
                                            Some(&format!(
                                                "{}/{}",
                                                self.references.len(),
                                                crate::workspace::MAX_REFERENCES
                                            )),
                                        );
                                    }
                                    {
                                        let active_reference = &mut self.references[active];
                                        let active_name = active_reference
                                            .layout
                                            .path
                                            .file_name()
                                            .and_then(|name| name.to_str())
                                            .unwrap_or("Reference image")
                                            .to_owned();
                                        let preview_size = egui::vec2(
                                            ui.available_width().min(280.0),
                                            if compact_reference_view { 112.0 } else { 136.0 },
                                        );
                                        let (preview_rect, preview) = ui.allocate_exact_size(
                                            preview_size,
                                            egui::Sense::drag(),
                                        );
                                        active_reference.viewport = Some(preview_rect);
                                        ui.painter().rect_filled(
                                            preview_rect,
                                            4.0,
                                            ui.visuals().extreme_bg_color,
                                        );
                                        if let Some(image_rect) = reference_image_rect(
                                            preview_rect,
                                            active_reference.texture.size_vec2(),
                                            active_reference.layout.view_zoom,
                                            active_reference.layout.view_pan,
                                        ) {
                                            ui.painter().with_clip_rect(preview_rect).image(
                                                active_reference.texture.id(),
                                                image_rect,
                                                egui::Rect::from_min_max(
                                                    egui::Pos2::ZERO,
                                                    egui::pos2(1.0, 1.0),
                                                ),
                                                egui::Color32::WHITE,
                                            );
                                        }
                                        if preview.dragged() {
                                            let delta = preview.drag_delta();
                                            active_reference.layout.view_pan[0] = (active_reference
                                                .layout
                                                .view_pan[0]
                                                + delta.x)
                                                .clamp(-10000.0, 10000.0);
                                            active_reference.layout.view_pan[1] = (active_reference
                                                .layout
                                                .view_pan[1]
                                                + delta.y)
                                                .clamp(-10000.0, 10000.0);
                                            workspace_changed = true;
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_REFERENCE_PREVIEW_DRAG: {:.1} {:.1} pan={:.1},{:.1}",
                                                    delta.x,
                                                    delta.y,
                                                    active_reference.layout.view_pan[0],
                                                    active_reference.layout.view_pan[1],
                                                );
                                            }
                                        }
                                        if preview.hovered() {
                                            let scroll_y =
                                                ui.input(|input| input.smooth_scroll_delta.y);
                                            if scroll_y != 0.0
                                                && let Some(pointer) = preview.hover_pos()
                                            {
                                                reference_zoom_about(
                                                    &mut active_reference.layout,
                                                    preview_rect,
                                                    pointer,
                                                    pointer,
                                                    (scroll_y * 0.002).exp(),
                                                );
                                            }
                                        }
                                        preview.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Image,
                                                ui.is_enabled(),
                                                active_name.as_str(),
                                            )
                                        });
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_REFERENCE_INSPECTOR_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                active,
                                                preview_rect.left(),
                                                preview_rect.top(),
                                                preview_rect.width(),
                                                preview_rect.height(),
                                                ui.ctx().pixels_per_point()
                                            );
                                        }
                                        if compact_reference_view && reference_count > 1 {
                                            // Keep board navigation in the
                                            // visible image viewport on short
                                            // windows. The buttons sit over
                                            // the preview rather than below a
                                            // long settings stack.
                                            let button_size = egui::vec2(44.0, 44.0);
                                            let previous_rect = egui::Rect::from_min_size(
                                                preview_rect.left_bottom()
                                                    + egui::vec2(4.0, -button_size.y - 4.0),
                                                button_size,
                                            );
                                            let next_rect = egui::Rect::from_min_size(
                                                preview_rect.right_bottom()
                                                    + egui::vec2(-button_size.x - 4.0, -button_size.y - 4.0),
                                                button_size,
                                            );
                                            let previous = ui
                                                .push_id("reference-board-previous", |ui| {
                                                    ui.put(previous_rect, egui::Button::new("‹"))
                                                })
                                                .inner
                                                .on_hover_text("Previous reference image");
                                            previous.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    "Previous reference image",
                                                )
                                            });
                                            let next = ui
                                                .push_id("reference-board-next", |ui| {
                                                    ui.put(next_rect, egui::Button::new("›"))
                                                })
                                                .inner
                                                .on_hover_text("Next reference image");
                                            next.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    "Next reference image",
                                                )
                                            });
                                            if self.test_path_dialog {
                                                for (name, response) in
                                                    [("PREVIOUS", &previous), ("NEXT", &next)]
                                                {
                                                    crate::studio_log!(
                                                        "UI_TEST_REFERENCE_{name}_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                        response.rect.left(),
                                                        response.rect.top(),
                                                        response.rect.width(),
                                                        response.rect.height(),
                                                        ui.ctx().pixels_per_point(),
                                                    );
                                                }
                                            }
                                            if previous.clicked() {
                                                let selected =
                                                    (active + reference_count - 1) % reference_count;
                                                selected_reference = Some(selected);
                                                if self.test_path_dialog {
                                                    crate::studio_log!(
                                                        "UI_TEST_REFERENCE_NAV_CLICK: previous {active}->{selected}"
                                                    );
                                                }
                                            }
                                            if next.clicked() {
                                                let selected = (active + 1) % reference_count;
                                                selected_reference = Some(selected);
                                                if self.test_path_dialog {
                                                    crate::studio_log!(
                                                        "UI_TEST_REFERENCE_NAV_CLICK: next {active}->{selected}"
                                                    );
                                                }
                                            }
                                        }
                                        if compact_reference_view {
                                            let center_rect = egui::Rect::from_center_size(
                                                preview_rect.right_top()
                                                    + egui::vec2(-40.0, 26.0),
                                                egui::vec2(68.0, 36.0),
                                            );
                                            let center = ui
                                                .push_id("reference-board-center", |ui| {
                                                    ui.put(center_rect, egui::Button::new("Center"))
                                                })
                                                .inner
                                                .on_hover_text("Center selected reference image");
                                            center.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Button,
                                                    ui.is_enabled(),
                                                    "Center selected reference image",
                                                )
                                            });
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_REFERENCE_CENTER_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    center.rect.left(),
                                                    center.rect.top(),
                                                    center.rect.width(),
                                                    center.rect.height(),
                                                    ui.ctx().pixels_per_point(),
                                                );
                                            }
                                            if center.clicked() {
                                                active_reference.layout.view_pan = [0.0, 0.0];
                                                workspace_changed = true;
                                                if self.test_path_dialog
                                                    && self.test_reference_import.is_some()
                                                {
                                                    self.test_reference_centered = true;
                                                }
                                            }
                                        }
                                        ui.add(
                                            egui::Label::new(crate::ui_tokens::type_text(
                                                format!("Selected · {active_name}"),
                                                crate::ui_tokens::TypeRole::Body,
                                                ui.visuals().text_color(),
                                            ))
                                            .wrap(),
                                        );
                                        let pin = ui
                                            .checkbox(
                                                &mut self.references_pinned,
                                                "Pin board over canvas",
                                            )
                                            .on_hover_text(
                                                "Keep floating reference images visible while another Inspector tab is open",
                                            );
                                        pin.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Checkbox,
                                                ui.is_enabled(),
                                                "Pin reference images over canvas",
                                            )
                                        });
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_REFERENCES_PIN_CHECKBOX_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                pin.rect.left(),
                                                pin.rect.top(),
                                                pin.rect.width(),
                                                pin.rect.height(),
                                                ui.ctx().pixels_per_point(),
                                            );
                                        }
                                        if pin.changed() {
                                            workspace_changed = true;
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_REFERENCES_PINNED: {}",
                                                    self.references_pinned
                                                );
                                            }
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            if ui
                                                .add_enabled(
                                                    reference_count
                                                        < crate::workspace::MAX_REFERENCES,
                                                    egui::Button::new("＋ Add images"),
                                                )
                                                .clicked()
                                            {
                                                self.picker = Some(FileRequest::AddReferences);
                                            }
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(
                                                        "Reference images stay outside artwork and exports.",
                                                    )
                                                    .weak(),
                                                )
                                                .wrap(),
                                            );
                                        });
                                        ui.horizontal_wrapped(|ui| {
                                            if !compact_reference_view {
                                                let center = ui
                                                    .button("Center")
                                                    .on_hover_text("Center the selected reference image");
                                                if self.test_path_dialog {
                                                    crate::studio_log!(
                                                        "UI_TEST_REFERENCE_CENTER_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                        center.rect.left(),
                                                        center.rect.top(),
                                                        center.rect.width(),
                                                        center.rect.height(),
                                                        ui.ctx().pixels_per_point()
                                                    );
                                                }
                                                if center.clicked() {
                                                    active_reference.layout.view_pan = [0.0, 0.0];
                                                    workspace_changed = true;
                                                    if self.test_path_dialog
                                                        && self.test_reference_import.is_some()
                                                    {
                                                        self.test_reference_centered = true;
                                                    }
                                                }
                                            }
                                            let zoom_out = ui
                                                .button("−")
                                                .on_hover_text("Zoom out reference");
                                            if zoom_out.clicked() {
                                                active_reference.layout.view_zoom = (active_reference
                                                    .layout
                                                    .view_zoom
                                                    * 0.8)
                                                    .clamp(0.25, 8.0);
                                                workspace_changed = true;
                                            }
                                            let zoom_in = ui
                                                .button("+")
                                                .on_hover_text("Zoom in reference");
                                            if zoom_in.clicked() {
                                                active_reference.layout.view_zoom = (active_reference
                                                    .layout
                                                    .view_zoom
                                                    * 1.25)
                                                    .clamp(0.25, 8.0);
                                                workspace_changed = true;
                                            }
                                            let lock = ui.checkbox(
                                                &mut active_reference.layout.position_locked,
                                                "Lock position",
                                            );
                                            lock.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Checkbox,
                                                    ui.is_enabled(),
                                                    "Lock reference position",
                                                )
                                            });
                                            workspace_changed |= lock.changed();
                                            if ui
                                                .small_button("Remove")
                                                .on_hover_text(
                                                    "Remove selected reference from this workspace",
                                                )
                                                .clicked()
                                            {
                                                remove_reference = Some(active);
                                            }
                                        });
                                        let opacity_slider = egui::Slider::new(
                                            &mut active_reference.layout.opacity,
                                            0.05..=1.0,
                                        )
                                        .text(if compact_reference_view {
                                            "Opacity"
                                        } else {
                                            "Overlay opacity"
                                        });
                                        let opacity = if compact_reference_view {
                                            ui.add_sized(
                                                [content_width, 32.0],
                                                opacity_slider,
                                            )
                                        } else {
                                            ui.add(opacity_slider)
                                        };
                                        if opacity.changed() {
                                            workspace_changed = true;
                                        }
                                    }
                                    ui.horizontal_wrapped(|ui| {
                                        for (index, reference) in self.references.iter().enumerate()
                                        {
                                            let name = reference
                                                .layout
                                                .path
                                                .file_name()
                                                .and_then(|name| name.to_str())
                                                .unwrap_or("Reference image");
                                            let selected = index == active;
                                            let image = ui
                                                .add(
                                                    egui::Image::new((
                                                        reference.texture.id(),
                                                        egui::vec2(64.0, 48.0),
                                                    ))
                                                    .sense(egui::Sense::click()),
                                                );
                                            image.widget_info(|| {
                                                egui::WidgetInfo::labeled(
                                                    egui::WidgetType::Image,
                                                    ui.is_enabled(),
                                                    name,
                                                )
                                            });
                                            if image.clicked() {
                                                selected_reference = Some(index);
                                            }
                                            if self.test_path_dialog {
                                                crate::studio_log!(
                                                    "UI_TEST_REFERENCE_CARD_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    index,
                                                    image.rect.left(),
                                                    image.rect.top(),
                                                    image.rect.width(),
                                                    image.rect.height(),
                                                    ui.ctx().pixels_per_point()
                                                );
                                            }
                                            if ui.selectable_label(selected, name).clicked() {
                                                selected_reference = Some(index);
                                            }
                                        }
                                    });
                                    if !compact_reference_view {
                                        ui.horizontal(|ui| {
                                        let previous = ui.add_enabled(
                                            self.references.len() > 1,
                                            egui::Button::new("‹ Previous"),
                                        );
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_REFERENCE_PREVIOUS_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                previous.rect.left(),
                                                previous.rect.top(),
                                                previous.rect.width(),
                                                previous.rect.height(),
                                                ui.ctx().pixels_per_point()
                                            );
                                        }
                                        if previous.clicked() {
                                            selected_reference = Some(
                                                (active + self.references.len() - 1)
                                                    % self.references.len(),
                                            );
                                        }
                                        let next = ui.add_enabled(
                                            self.references.len() > 1,
                                            egui::Button::new("Next ›"),
                                        );
                                        if self.test_path_dialog {
                                            crate::studio_log!(
                                                "UI_TEST_REFERENCE_NEXT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                next.rect.left(),
                                                next.rect.top(),
                                                next.rect.width(),
                                                next.rect.height(),
                                                ui.ctx().pixels_per_point()
                                            );
                                        }
                                        if next.clicked() {
                                            selected_reference =
                                                Some((active + 1) % self.references.len());
                                        }
                                        });
                                    }
                                    if self.test_path_dialog {
                                        crate::studio_log!(
                                            "UI_TEST_REFERENCE_ACTIVE_INDEX: {} {}",
                                            active,
                                            reference_count
                                        );
                                    }
                                }
                            }
                            }
                        };
                        if selected_tab == crate::workspace::InspectorTab::Layers
                            && !(compact_drawer && inspector_content_height < 320.0)
                        {
                            // Layers owns a fixed header, its own independently
                            // scrolling stack, and a pinned selected-layer
                            // footer in a normal workspace. At constrained
                            // heights the outer tab scroll keeps that footer
                            // reachable without allowing the window to grow
                            // beneath the status bar.
                            draw_tab(ui);
                        } else {
                            if inspector_test_mode
                                && selected_tab == crate::workspace::InspectorTab::Layers
                            {
                                crate::studio_log!(
                                    "UI_TEST_LAYER_COMPACT_OUTER_SCROLL: {:.1}",
                                    inspector_content_height
                                );
                            }
                            tab_scroll.show(ui, draw_tab);
                        }
                    });
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_INSPECTOR_AFTER_TAB: max={:?} avail={:.1} min={:?}",
                            ui.max_rect(),
                            ui.available_width(),
                            ui.min_rect()
                        );
                    }
                };
                let mut inspector_resizing = false;
                let panel_rect = if desktop_dock {
                    let max_width = crate::studio_layout::inspector_max_dock_width(screen);
                    let panel_id = egui::Id::new("studio-inspector");
                    let resize_id = panel_id.with("__resize");
                    inspector_resizing = ctx
                        .read_response(resize_id)
                        .is_some_and(|response| response.dragged());
                    // SidePanel state normally wins over default_width. Apply
                    // the responsive first-run or temporarily constrained
                    // width to its persisted geometry unless the user is
                    // actively dragging the resize handle. This keeps the
                    // roomy preference intact for when a narrow window grows
                    // again.
                    if !inspector_resizing
                        && let (Some(width), Some(mut state)) = (
                            dock_width,
                            egui::containers::panel::PanelState::load(ctx, panel_id),
                        )
                        && (state.rect.width() - width).abs() > 0.5
                    {
                        state.rect.max.x = state.rect.min.x + width;
                        ctx.data_mut(|data| data.insert_persisted(panel_id, state));
                    }
                    // egui's SidePanel width APIs are expressed in outer
                    // points, including the frame margins.
                    let panel = egui::SidePanel::right(panel_id)
                        .resizable(true)
                        .default_width(dock_width.unwrap_or(inspector_default_width))
                        .width_range(crate::studio_layout::MIN_INSPECTOR_DOCK_WIDTH..=max_width)
                        .frame(panel_frame)
                        .show(ctx, draw_contents);
                    let panel_state = egui::containers::panel::PanelState::load(
                        ctx,
                        egui::Id::new("studio-inspector"),
                    );
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_INSPECTOR_PANEL_GEOMETRY: screen={screen:?} available={:?} response={:?} stored={:?} expected_width={inspector_panel_width:.1}",
                            ctx.available_rect(),
                            panel.response.rect,
                            panel_state.map(|state| state.rect),
                        );
                    }
                    // `SidePanel::show` returns the content response rect,
                    // which may reflect a child ScrollArea's unconstrained
                    // desired width. Use the panel's persisted outer rect for
                    // hit-testing, canvas reservation, and saved preferences.
                    Some(panel_state.map_or(panel.response.rect, |state| state.rect))
                } else {
                    let compact_area_id = egui::Id::new("studio-inspector-compact");
                    let current_area_rect = egui::containers::AreaState::load(ctx, compact_area_id)
                        .map(|state| state.rect());
                    // AreaState includes the response's horizontal resize
                    // region in addition to the eight-point outer gutter.
                    // Account for both or a correctly fitted compact window
                    // looks oversized on every frame and cannot be resized.
                    let compact_area_target = compact_size + egui::vec2(34.0, 0.0);
                    let resize_to_compact = current_area_rect.is_some_and(|rect| {
                        crate::studio_layout::compact_window_exceeds_target(
                            rect.size(),
                            compact_area_target,
                        )
                    });
                    let inspector_frame =
                        crate::ui_tokens::floating_panel_frame(&ctx.style().visuals);
                    let window_chrome = egui::vec2(
                        inspector_frame.total_margin().sum().x,
                        inspector_frame.inner_margin.sum().y
                            + inspector_frame.stroke.width * 2.0
                            + 4.0,
                    );
                    let inspector_safe_rect = crate::studio_layout::compact_inspector_constraint(
                        inspector_viewport,
                        palette_response.response.rect,
                        saved_drawer_width_was_adapted,
                    );
                    let safe_outer_size = inspector_safe_rect.size().max(egui::Vec2::ZERO);
                    let max_outer_size = if full_sheet {
                        safe_outer_size
                    } else {
                        egui::vec2(compact_size.x.min(safe_outer_size.x), safe_outer_size.y)
                    };
                    let max_content_size =
                        (max_outer_size - window_chrome).max(egui::vec2(1.0, 1.0));
                    let default_content_size =
                        (compact_size - window_chrome).max(egui::vec2(1.0, 1.0));
                    let window = egui::Window::new("Inspector")
                        .id(compact_area_id)
                        .order(egui::Order::Foreground)
                        .frame(inspector_frame)
                        .title_bar(false)
                        .open(&mut controls_open)
                        .resizable(true)
                        .default_size(default_content_size)
                        .max_size(max_content_size)
                        .default_pos(compact_pos)
                        .constrain_to(inspector_safe_rect);
                    let window = if resize_to_compact {
                        // A prior roomy egui Area is not resized merely by
                        // changing max_size. Apply the current safe dimensions
                        // for this frame; once it fits, normal manual resizing
                        // is available again.
                        window
                            .current_pos(compact_pos)
                            .fixed_size(default_content_size)
                    } else {
                        window
                    };
                    window
                        .show(ctx, draw_contents)
                        .map(|panel| panel.response.rect)
                };
                self.inspector_rect = panel_rect;
                if close_inspector_requested {
                    controls_open = false;
                    workspace_changed = true;
                }
                if controls_open != self.show_controls {
                    workspace_changed = true;
                }
                self.show_controls = controls_open;
                if let Some(index) =
                    selected_reference.filter(|index| *index < self.references.len())
                {
                    self.compact_reference_index = index;
                    workspace_changed = true;
                    ctx.request_repaint();
                }
                if let Some(index) = remove_reference.filter(|index| *index < self.references.len())
                {
                    self.references.remove(index);
                    self.compact_reference_index = self
                        .compact_reference_index
                        .min(self.references.len().saturating_sub(1));
                    workspace_changed = true;
                }
                if let Some(rect) = panel_rect {
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_WORKSPACE_CONTROLS_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            rect.left(),
                            rect.top(),
                            rect.width(),
                            rect.height(),
                            ctx.pixels_per_point()
                        );
                        crate::studio_log!(
                            "UI_TEST_INSPECTOR_LAYOUT: {} {:?} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            if desktop_dock { "dock" } else { "overlay" },
                            self.inspector_tab,
                            rect.left(),
                            rect.top(),
                            rect.width(),
                            rect.height(),
                            ctx.pixels_per_point()
                        );
                    }
                    if desktop_dock && inspector_resizing {
                        let width = rect.width().clamp(280.0, 480.0);
                        if (width - self.inspector_width).abs() > 0.5
                            || !self.inspector_width_customized
                        {
                            self.inspector_width = width;
                            self.inspector_width_customized = true;
                            workspace_changed = true;
                        }
                    } else if desktop_dock && !self.inspector_width_customized {
                        // Do not persist a responsive default as an explicit
                        // user resize. It will be recalculated for the next
                        // effective viewport and UI scale.
                    } else if !desktop_dock {
                        let stored_size = self.compact_inspector_size;
                        if crate::studio_layout::compact_drawer_can_persist_size(
                            inspector_viewport,
                            palette_response.response.rect.width(),
                            stored_size[0],
                        ) && inspector_viewport.height() >= stored_size[1] + 16.0
                        {
                            let position = [rect.left(), rect.top()];
                            let size = [
                                rect.width().clamp(220.0, 800.0),
                                rect.height().clamp(180.0, 1400.0),
                            ];
                            if self.compact_inspector_position != position
                                || self.compact_inspector_size != size
                            {
                                self.compact_inspector_position = position;
                                self.compact_inspector_size = size;
                                workspace_changed = true;
                            }
                        }
                    }
                }
            }

            if self.layers_flyout_open
                && !(self.welcome
                    || self.new_dialog
                    || self.recovery_manager
                    || compact_workspace && self.brush_flyout_open)
            {
                let mut open = self.layers_flyout_open;
                let compact_rect = compact_companion_panels
                    .as_ref()
                    .and_then(|rects| rects.first().copied());
                let compact = compact_rect.is_some();
                let layers_id = compact_floating_panel_id("Layers", compact, compact_layout_key);
                let desired_size = compact_rect.map_or_else(
                    || egui::vec2(self.layers_flyout_size[0], self.layers_flyout_size[1]),
                    |rect| rect.size(),
                );
                let obstacles = self.visible_workspace_obstacles(ctx, "Layers", true);
                let layers_position = compact_rect.map_or_else(
                    || {
                        crate::studio_layout::flyout_position_avoiding(
                            screen,
                            palette_response.response.rect,
                            desired_size,
                            egui::pos2(
                                self.layers_flyout_position[0],
                                self.layers_flyout_position[1],
                            ),
                            &obstacles,
                        )
                    },
                    |rect| rect.min,
                );
                let layers_area = egui::AreaState::load(ctx, layers_id);
                let layers_needs_reanchor = layers_area.is_some_and(|state| {
                    let current = state.rect();
                    !screen.contains_rect(current)
                        || current.intersects(palette_response.response.rect)
                        || compact_rect.is_some_and(|target| {
                            current.width() > target.width() + 24.0
                                || current.height() > target.height() + 24.0
                        })
                        || obstacles
                            .iter()
                            .any(|obstacle| current.intersects(*obstacle))
                });
                let panel = egui::Window::new("Layers")
                    .id(layers_id)
                    .order(egui::Order::Foreground)
                    .frame(crate::ui_tokens::floating_panel_frame(&ctx.style().visuals))
                    .open(&mut open)
                    .resizable(!compact)
                    .default_size(desired_size)
                    .max_size(egui::vec2(
                        if compact {
                            desired_size.x
                        } else {
                            (screen.width() - 16.0).max(1.0)
                        },
                        if compact {
                            desired_size.y
                        } else {
                            (screen.height() - 16.0).max(1.0)
                        },
                    ))
                    .default_pos(layers_position)
                    .constrain_to(screen.shrink(8.0));
                let panel = if compact {
                    let panel = panel.fixed_size(desired_size);
                    if layers_needs_reanchor {
                        panel.current_pos(layers_position)
                    } else {
                        panel
                    }
                } else if layers_needs_reanchor {
                    panel.current_pos(layers_position)
                } else {
                    panel
                }
                .show(ctx, |ui| {
                    let mut drag_ui = LayerDragUi {
                        handles: &mut self.layer_drag_handles,
                        drop_targets: &mut self.layer_drop_targets,
                        source: self.layer_drag_source,
                        target: self.layer_drag_target,
                    };
                    let mut thumbnail_context = LayerThumbnailContext {
                        cache: &mut self.layer_thumbnail_cache,
                        document_epoch: self.layer_thumbnail_document_epoch,
                    };
                    let contents = |ui: &mut egui::Ui| {
                        layer_flyout_contents(
                            ui,
                            session.live_mut().project_mut(),
                            &mut thumbnail_context,
                            actions,
                            LayerFlyoutOptions {
                                test_mode: self.test_path_dialog,
                                compact,
                                inspector_mode: false,
                                editing_mask: self.mask_editing_layer,
                                selected_mask_target: self.mask_target_layer,
                                selected_vector_path: self.selected_vector_path,
                            },
                            &mut drag_ui,
                        );
                    };
                    egui::ScrollArea::vertical()
                        .id_salt(if compact {
                            "compact-layers-content"
                        } else {
                            "layers-content"
                        })
                        .auto_shrink([false, false])
                        .max_height(if compact {
                            (desired_size.y - 128.0).max(96.0)
                        } else {
                            (screen.height() - 112.0).max(96.0)
                        })
                        .show(ui, contents);
                });
                if let Some(panel) = panel {
                    let rect = panel.response.rect;
                    let position = [rect.left(), rect.top()];
                    let size = [rect.width(), rect.height()];
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_LAYERS_WINDOW_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            rect.left(),
                            rect.top(),
                            rect.width(),
                            rect.height(),
                            ctx.pixels_per_point(),
                        );
                    }
                    if !compact
                        && (position != self.layers_flyout_position
                            || size != self.layers_flyout_size)
                    {
                        self.layers_flyout_position = position;
                        self.layers_flyout_size = size;
                        workspace_changed = true;
                    }
                }
                self.layers_flyout_open = open;
            }
            if self.test_path_dialog {
                crate::studio_log!("UI_TEST_LAYERS_PANEL_STATE: {}", self.layers_flyout_open);
            }

            if self.brush_flyout_open && !self.welcome && !self.new_dialog && !self.recovery_manager
            {
                let mut open = self.brush_flyout_open;
                let mut brush_preset_selected = false;
                let obstacles =
                    self.visible_workspace_obstacles(ctx, "Brush library", screen.width() >= 760.0);
                // Keep a useful side column open for the reference board on
                // desktops. Small windows get a narrower temporary gallery;
                // persisted desktop dimensions are left untouched.
                let brush_size = crate::studio_layout::flyout_size(
                    screen,
                    palette_response.response.rect,
                    crate::studio_layout::brush_flyout_preferred_size(screen.width()),
                );
                let brush_position = crate::studio_layout::flyout_position_avoiding(
                    screen,
                    palette_response.response.rect,
                    brush_size,
                    egui::pos2(self.brush_flyout_position[0], self.brush_flyout_position[1]),
                    &obstacles,
                );
                let brush_area = egui::AreaState::load(ctx, egui::Id::new("Brush library"));
                let brush_previous_rect = brush_area.map(|state| state.rect());
                let brush_needs_reanchor = brush_area.is_none_or(|state| {
                    let current_rect = state.rect();
                    !screen.contains_rect(current_rect)
                        || crate::studio_layout::flyout_size_exceeds(
                            current_rect.size(),
                            brush_size,
                        )
                        || current_rect.intersects(palette_response.response.rect)
                        || obstacles
                            .iter()
                            .any(|obstacle| current_rect.intersects(*obstacle))
                });
                let panel = egui::Window::new("Brush library")
                    .order(egui::Order::Foreground)
                    .frame(crate::ui_tokens::floating_panel_frame(&ctx.style().visuals))
                    .open(&mut open)
                    .resizable(screen.width() >= 760.0)
                    .default_size(brush_size)
                    .max_size(brush_size)
                    .default_pos(brush_position);
                let panel = if screen.width() < 760.0 {
                    panel.fixed_size(brush_size)
                } else {
                    panel
                };
                let panel = if brush_needs_reanchor {
                    // `Window::default_size` does not shrink a previously
                    // persisted AreaState. When an old or colliding rectangle
                    // needs reanchoring, apply one bounded size reset, then
                    // restore the user's normal resize behavior next frame.
                    panel.current_pos(brush_position).fixed_size(brush_size)
                } else {
                    panel
                }
                    .constrain_to(screen.shrink(8.0))
                    .show(ctx, |ui| {
                        let compact_brush_panel = screen.width() < 760.0;
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .max_width((brush_size.x - 24.0).max(160.0))
                            // Account for the floating window title and frame;
                            // an unconstrained content viewport can make egui
                            // exceed max_size and slide the panel over the tools.
                            .max_height((brush_size.y - 100.0).max(80.0))
                            .show(ui, |ui| {
                        ui.set_width((brush_size.x - 24.0).max(160.0));
                        ui.set_max_width((brush_size.x - 24.0).max(160.0));
                        let project = session.live_mut().project_mut();
                        if !compact_brush_panel {
                            crate::ui_tokens::section_heading(
                                ui,
                                "Brush library",
                                Some("10 presets"),
                            );
                            ui.label("Pressure data is preserved when the active input provides it.");
                        }
                        if self
                            .brush_preview
                            .as_ref()
                            .is_none_or(|preview| preview.brush != project.brush)
                        {
                            match crate::brush_preview::render_rgba(&project.brush) {
                                Ok(pixels) => {
                                    let image = egui::ColorImage::from_rgba_unmultiplied(
                                        [
                                            crate::brush_preview::WIDTH as usize,
                                            crate::brush_preview::HEIGHT as usize,
                                        ],
                                        &pixels,
                                    );
                                    if let Some(preview) = self.brush_preview.as_mut() {
                                        preview.brush = project.brush.clone();
                                        preview.texture.set(image, egui::TextureOptions::LINEAR);
                                    } else {
                                        self.brush_preview = Some(BrushPreviewCache {
                                            brush: project.brush.clone(),
                                            texture: ui.ctx().load_texture(
                                                "active raster brush preview",
                                                image,
                                                egui::TextureOptions::LINEAR,
                                            ),
                                        });
                                    }
                                }
                                Err(_) => self.brush_preview = None,
                            }
                        }
                        if !compact_brush_panel
                            && let Some(preview) = self.brush_preview.as_ref()
                        {
                            let response = active_brush_preview(
                                ui,
                                &project.brush,
                                &preview.texture,
                                false,
                            );
                            if self.test_path_dialog && !self.test_brush_preview_logged {
                                self.test_brush_preview_logged = true;
                                crate::studio_log!(
                                    "UI_TEST_BRUSH_PREVIEW_BOUNDS: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    response.rect.left(),
                                    response.rect.top(),
                                    response.rect.width(),
                                    response.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.selectable_label(!self.favorites_only, "All brushes").clicked() {
                                self.favorites_only = false;
                            }
                            if ui.selectable_label(self.favorites_only, "★ Favorites").clicked() {
                                self.favorites_only = true;
                            }
                            ui.add_sized(
                                [132.0, 36.0],
                                egui::TextEdit::singleline(&mut self.brush_search)
                                    .hint_text("Find a brush"),
                            );
                        });
                        ui.add_space(4.0);
                        let query = self.brush_search.trim().to_lowercase();
                        let mut visible_count = 0;
                        let mut fully_visible_narrow_cards = 0;
                        for (group, kinds) in [
                            ("Ink and drawing", &[BrushKind::Ink, BrushKind::Pencil, BrushKind::Calligraphy][..]),
                            ("Paint and air", &[BrushKind::Round, BrushKind::Soft, BrushKind::Marker, BrushKind::Airbrush][..]),
                            ("Texture and utility", &[BrushKind::Textured, BrushKind::Wash, BrushKind::Eraser][..]),
                        ] {
                            let filtered: Vec<_> = kinds.iter().copied().filter(|kind| {
                                (!self.favorites_only || self.favorite_brushes.contains(kind))
                                    && (query.is_empty() || brush_display_name(*kind).to_lowercase().contains(&query))
                            }).collect();
                            if filtered.is_empty() { continue; }
                            visible_count += filtered.len();
                            if !compact_brush_panel {
                                crate::ui_tokens::section_heading(ui, group, None);
                            }
                            if screen.width() < 760.0 {
                                for kind in filtered {
                                    ui.horizontal(|ui| {
                                        let selected = project.brush.kind == kind;
                                        let card_width = (ui.available_width() - 44.0).clamp(120.0, 440.0);
                                        let texture = self.brush_preset_texture(ui.ctx(), kind);
                                        let (activated, card_rect) = brush_preset_card_with_preview(
                                            ui,
                                            kind,
                                            selected,
                                            project.brush.color,
                                            card_width,
                                            64.0,
                                            texture,
                                        );
                                        let visible_card = card_rect.intersect(ui.clip_rect());
                                        if visible_card.height() >= 64.0 {
                                            fully_visible_narrow_cards += 1;
                                        }
                                        if self.test_path_dialog
                                            && compact_brush_panel
                                            && !self.test_brush_narrow_card_logged
                                            && visible_card.height() >= 60.0
                                        {
                                            self.test_brush_narrow_card_logged = true;
                                            crate::studio_log!(
                                                "UI_TEST_BRUSH_NARROW_CARD_VISIBLE: {:.1} {:.1} {:.1} {:.1} {:.1}",
                                                card_rect.left(),
                                                card_rect.top(),
                                                visible_card.width(),
                                                visible_card.height(),
                                                ui.ctx().pixels_per_point(),
                                            );
                                        }
                                        if activated {
                                            self.set_brush_preset(&mut project.brush, kind);
                                            self.tool = EditTool::Brush;
                                            brush_preset_selected = true;
                                            if self.test_path_dialog {
                                                crate::studio_log!("UI_TEST_BRUSH_LIBRARY_PRESET_SELECTED: {kind:?}");
                                            }
                                        }
                                        let favorite = self.favorite_brushes.contains(&kind);
                                        let response = ui.add_sized(
                                            [36.0, 44.0],
                                            egui::Button::new(if favorite { "★" } else { "☆" }),
                                        );
                                        response.widget_info(|| egui::WidgetInfo::labeled(
                                            egui::WidgetType::Button,
                                            ui.is_enabled(),
                                            if favorite { "Remove from favorite brushes" } else { "Add to favorite brushes" },
                                        ));
                                        if response.on_hover_text(if favorite { "Remove from favorites" } else { "Add to favorites" }).clicked() {
                                            if let Some(index) = self.favorite_brushes.iter().position(|value| *value == kind) {
                                                self.favorite_brushes.remove(index);
                                            } else if self.favorite_brushes.len() < crate::workspace::MAX_FAVORITE_BRUSHES {
                                                self.favorite_brushes.push(kind);
                                            } else {
                                                self.status = format!("Favorites are limited to {} brushes", crate::workspace::MAX_FAVORITE_BRUSHES);
                                            }
                                            workspace_changed = true;
                                        }
                                    });
                                }
                            } else {
                                // Keep four presets from forcing the entire
                                // flyout wider than its viewport. Horizontal
                                // wrapping in a vertically scrolling area can
                                // inherit an unbounded content width, so form
                                // explicit three-card rows instead.
                                for row in filtered.chunks(3) {
                                    ui.horizontal(|ui| {
                                    for kind in row.iter().copied() {
                                        ui.vertical(|ui| {
                                            let selected = project.brush.kind == kind;
                                            let texture = self.brush_preset_texture(ui.ctx(), kind);
                                            let (activated, _) = brush_preset_card_with_preview(ui, kind, selected, project.brush.color, 148.0, 82.0, texture);
                                            if activated {
                                                self.set_brush_preset(&mut project.brush, kind);
                                                self.tool = EditTool::Brush;
                                                brush_preset_selected = true;
                                                if self.test_path_dialog {
                                                    crate::studio_log!("UI_TEST_BRUSH_LIBRARY_PRESET_SELECTED: {kind:?}");
                                                }
                                            }
                                            let favorite = self.favorite_brushes.contains(&kind);
                                            let label = if favorite { "★" } else { "☆" };
                                            let response = ui.add_sized([148.0, 32.0], egui::Button::new(label));
                                            response.widget_info(|| egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                ui.is_enabled(),
                                                if favorite { "Remove from favorite brushes" } else { "Add to favorite brushes" },
                                            ));
                                            if response.on_hover_text(if favorite { "Remove from favorites" } else { "Add to favorites" }).clicked() {
                                                if let Some(index) = self.favorite_brushes.iter().position(|value| *value == kind) {
                                                    self.favorite_brushes.remove(index);
                                                } else if self.favorite_brushes.len() < crate::workspace::MAX_FAVORITE_BRUSHES {
                                                    self.favorite_brushes.push(kind);
                                                } else {
                                                    self.status = format!("Favorites are limited to {} brushes", crate::workspace::MAX_FAVORITE_BRUSHES);
                                                }
                                                workspace_changed = true;
                                            }
                                        });
                                    }
                                    });
                                }
                            }
                        }
                        if self.test_path_dialog
                            && compact_brush_panel
                            && self.test_brush_narrow_visible_card_count
                                != Some(fully_visible_narrow_cards)
                        {
                            self.test_brush_narrow_visible_card_count =
                                Some(fully_visible_narrow_cards);
                            crate::studio_log!(
                                "UI_TEST_BRUSH_NARROW_VISIBLE_CARDS: {fully_visible_narrow_cards}"
                            );
                        }
                        if visible_count == 0 {
                            ui.add_space(8.0);
                            ui.weak(if self.favorites_only {
                                "No matching favorites yet. Add a brush with the star button."
                            } else {
                                "No brushes match this search."
                            });
                        }
                        // On narrow windows the searchable preset gallery is
                        // the first thing an artist sees. Keep the large active
                        // sample below it, where it remains available by scroll.
                        if compact_brush_panel
                            && let Some(preview) = self.brush_preview.as_ref()
                        {
                            ui.separator();
                            let response = active_brush_preview(
                                ui,
                                &project.brush,
                                &preview.texture,
                                true,
                            );
                            if self.test_path_dialog && !self.test_brush_preview_logged {
                                self.test_brush_preview_logged = true;
                                crate::studio_log!(
                                    "UI_TEST_BRUSH_PREVIEW_BOUNDS: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    response.rect.left(),
                                    response.rect.top(),
                                    response.rect.width(),
                                    response.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                        }
                        if self.test_path_dialog && !self.test_brush_preset_previews_logged {
                            self.test_brush_preset_previews_logged = true;
                            crate::studio_log!(
                                "UI_TEST_BRUSH_PRESET_PREVIEWS: {}",
                                self.brush_preset_previews.len()
                            );
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            let current = egui::Color32::from_rgb(
                                project.brush.color[0], project.brush.color[1], project.brush.color[2],
                            );
                            let swatch = egui::Frame::new().fill(current).corner_radius(6.0)
                                .stroke(ui.visuals().window_stroke).inner_margin(egui::Margin::same(6))
                                .show(ui, |ui| { ui.label(" "); });
                            let _ = swatch;
                            ui.strong(brush_display_name(project.brush.kind));
                            ui.weak("Active");
                        });
                        ui.weak("Size and opacity are available in the canvas options row.");
                        egui::CollapsingHeader::new("Flow and dynamics").show(ui, |ui| {
                            ui.add(egui::Slider::new(&mut project.brush.flow, 0.01..=1.0).text("Flow"));
                            ui.add(egui::Slider::new(&mut project.brush.hardness, 0.0..=1.0).text("Hardness"));
                            ui.add(egui::Slider::new(&mut project.brush.spacing, 0.02..=1.0).text("Spacing"));
                            ui.add(
                                egui::Slider::new(
                                    &mut project.brush.angle,
                                    -std::f64::consts::PI..=std::f64::consts::PI,
                                )
                                .text("Angle"),
                            )
                            .on_hover_text("Rotate the textured brush pattern while painting.");
                            ui.add(
                                egui::Slider::new(&mut project.brush.smoothing, 0.0..=1.0)
                                    .text("Stabilization"),
                            )
                            .on_hover_text("Adaptive position filtering; 0 disables it. Fast movement stays responsive.");
                            ui.checkbox(&mut project.brush.pressure_size, "Pressure controls size");
                            ui.checkbox(&mut project.brush.pressure_opacity, "Pressure controls opacity");
                            ui.checkbox(&mut project.brush.tilt, "Use pen tilt when available");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Color");
                            ui.color_edit_button_srgb(&mut project.brush.color);
                            if let Some(previous) = self.recent_brush_colors.iter().copied().find(|color| *color != project.brush.color) {
                                let response = ui.add_sized(
                                    [28.0, 28.0],
                                    egui::Button::new(egui::RichText::new(" ").size(1.0).color(egui::Color32::TRANSPARENT))
                                        .fill(egui::Color32::from_rgb(previous[0], previous[1], previous[2])),
                                ).on_hover_text("Previous color");
                                if response.clicked() { project.brush.color = previous; }
                            }
                        });
                            });
                    });
                if brush_preset_selected {
                    open = false;
                }
                if let Some(panel) = panel {
                    if self.test_path_dialog && !self.test_brush_panel_visible {
                        self.test_brush_panel_visible = true;
                        crate::studio_log!("UI_TEST_BRUSH_PANEL_VISIBLE");
                    }
                    if self.test_path_dialog
                        && screen.width() < 760.0
                        && !self.test_brush_narrow_layout_logged
                    {
                        self.test_brush_narrow_layout_logged = true;
                        let panel_rect = panel.response.rect;
                        let palette_rect = palette_response.response.rect;
                        crate::studio_log!(
                            "UI_TEST_BRUSH_NARROW_LAYOUT: {:.1} {:.1} {:.1} {:.1} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            panel_rect.left(),
                            panel_rect.top(),
                            panel_rect.width(),
                            panel_rect.height(),
                            palette_rect.left(),
                            palette_rect.top(),
                            palette_rect.width(),
                            palette_rect.height(),
                            ctx.pixels_per_point(),
                        );
                    }
                    if self.test_path_dialog && !self.test_brush_window_logged {
                        self.test_brush_window_logged = true;
                        crate::studio_log!(
                            "UI_TEST_BRUSH_WINDOW_RECT: {:.1} {:.1} {:.1} {:.1} {:.2} open={}",
                            panel.response.rect.left(),
                            panel.response.rect.top(),
                            panel.response.rect.width(),
                            panel.response.rect.height(),
                            ctx.pixels_per_point(),
                            open,
                        );
                    }
                    if self.test_path_dialog && !self.test_brush_layout_logged {
                        self.test_brush_layout_logged = true;
                        crate::studio_log!(
                            "UI_TEST_BRUSH_PANEL: screen={:.0}x{:.0} palette={:?} previous={:?} size={:?} desired={:?} actual={:?} reanchor={}",
                            screen.width(),
                            screen.height(),
                            palette_response.response.rect,
                            brush_previous_rect,
                            brush_size,
                            brush_position,
                            panel.response.rect,
                            brush_needs_reanchor
                        );
                    }
                    let position = [panel.response.rect.left(), panel.response.rect.top()];
                    if position != self.brush_flyout_position {
                        self.brush_flyout_position = position;
                        workspace_changed = true;
                    }
                }
                self.brush_flyout_open = open;
            }
            if !self.brush_flyout_open {
                self.test_brush_panel_visible = false;
            }
            if self.color_flyout_open && !self.welcome && !self.new_dialog && !self.recovery_manager
            {
                let mut open = self.color_flyout_open;
                let obstacles = self.visible_workspace_obstacles(ctx, "Color controls", true);
                // Reserve the window frame and any minimum-width controls when
                // picking a collision-free position; the content size remains
                // 360 × 620 below.
                let color_size = egui::vec2(420.0, 660.0);
                let color_position = crate::studio_layout::flyout_position_avoiding(
                    screen,
                    palette_response.response.rect,
                    color_size,
                    egui::pos2(self.color_flyout_position[0], self.color_flyout_position[1]),
                    &obstacles,
                );
                let color_area = egui::AreaState::load(ctx, egui::Id::new("Color controls"));
                let color_needs_reanchor = color_area.is_some_and(|state| {
                    let current = state.rect();
                    !screen.contains_rect(current)
                        || current.intersects(palette_response.response.rect)
                        || obstacles
                            .iter()
                            .any(|obstacle| current.intersects(*obstacle))
                });
                let panel = egui::Window::new("Color controls")
                    .order(egui::Order::Foreground)
                    .frame(crate::ui_tokens::floating_panel_frame(&ctx.style().visuals))
                    .open(&mut open)
                    .resizable(true)
                    .default_size(egui::vec2(360.0, 620.0))
                    .max_size(egui::vec2(
                        (screen.width() - 16.0).max(1.0),
                        (screen.height() - 16.0).max(1.0),
                    ))
                    .default_pos(color_position)
                    .constrain_to(screen.shrink(8.0));
                let panel = if color_needs_reanchor {
                    panel.current_pos(color_position)
                } else {
                    panel
                }
                .show(ctx, |ui| {
                    ui.set_width((screen.width() - 48.0).clamp(220.0, 360.0));
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .max_height((screen.height() - 112.0).max(120.0))
                        .show(ui, |ui| {
                            let project = session.live_mut().project_mut();
                            ui.horizontal(|ui| {
                                ui.label(crate::ui_tokens::type_text(
                                    "Color",
                                    crate::ui_tokens::TypeRole::PanelTitle,
                                    ui.visuals().text_color(),
                                ));
                                ui.weak("sRGB");
                            });
                            ui.label("Pick a color or sample directly from the canvas.");
                            ui.horizontal(|ui| {
                                ui.label("Current");
                                if let Some(previous) = self
                                    .recent_brush_colors
                                    .iter()
                                    .copied()
                                    .find(|color| *color != project.brush.color)
                                {
                                    let _ = color_swatch(
                                        ui,
                                        previous,
                                        "Previous brush color",
                                        false,
                                        42.0,
                                    );
                                    ui.weak("Previous");
                                }
                            });
                            ui.color_edit_button_srgb(&mut project.brush.color);
                            saved_color_palette_contents(
                                ui,
                                &mut project.brush.color,
                                &mut self.saved_color_swatches,
                                self.test_path_dialog,
                                &mut self.test_color_palette_logged,
                                &mut workspace_changed,
                                &mut self.status,
                            );
                            let mut hsv = crate::color_controls::rgb_to_hsv(project.brush.color);
                            if hsv[1] > 0.01 && hsv[2] > 0.01 {
                                self.color_hue = hsv[0];
                            }
                            let mut hue_degrees = self.color_hue * 360.0;
                            let mut wheel_hue = None;
                            let mut hue_changed = false;
                            let mut selected_sv = None;
                            ui.label("Choose a shade");
                            ui.horizontal(|ui| {
                                let (selected_hue, wheel_response) =
                                    hue_selection_wheel(ui, self.color_hue, hsv[1], hsv[2]);
                                wheel_hue = selected_hue;
                                if self.test_path_dialog {
                                    let rect = wheel_response.rect;
                                    crate::studio_log!(
                                        "UI_TEST_HUE_WHEEL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        rect.left(),
                                        rect.top(),
                                        rect.width(),
                                        rect.height(),
                                        ui.ctx().pixels_per_point(),
                                    );
                                }
                                ui.vertical(|ui| {
                                    ui.label("Hue");
                                    let hue_response = ui.add_sized(
                                        [ui.available_width().clamp(110.0, 200.0), 26.0],
                                        egui::Slider::new(&mut hue_degrees, 0.0..=360.0)
                                            .suffix("°"),
                                    );
                                    hue_response.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::Slider,
                                            ui.is_enabled(),
                                            "Hue",
                                        )
                                    });
                                    hue_changed = hue_response.changed();
                                    let hue = wheel_hue
                                        .unwrap_or_else(|| (hue_degrees / 360.0).rem_euclid(1.0));
                                    selected_sv = saturation_value_field(ui, hue, hsv[1], hsv[2]);
                                });
                            });
                            let hue =
                                wheel_hue.unwrap_or_else(|| (hue_degrees / 360.0).rem_euclid(1.0));
                            if let Some([saturation, value]) = selected_sv {
                                hsv[1] = saturation;
                                hsv[2] = value;
                            }
                            if wheel_hue.is_some() || hue_changed || selected_sv.is_some() {
                                self.color_hue = hue;
                                project.brush.color =
                                    crate::color_controls::hsv_to_rgb([hue, hsv[1], hsv[2]]);
                            }
                            let saturation_changed = ui
                                .add(egui::Slider::new(&mut hsv[1], 0.0..=1.0).text("Saturation"))
                                .changed();
                            let value_changed = ui
                                .add(egui::Slider::new(&mut hsv[2], 0.0..=1.0).text("Brightness"))
                                .changed();
                            if hue_changed || saturation_changed || value_changed {
                                self.color_hue = hue;
                                project.brush.color =
                                    crate::color_controls::hsv_to_rgb([hue, hsv[1], hsv[2]]);
                            }
                            let current_hex =
                                crate::color_controls::format_hex_rgb(project.brush.color);
                            if self.hex_color_for != Some(project.brush.color) {
                                self.hex_color.clone_from(&current_hex);
                                self.hex_color_for = Some(project.brush.color);
                            }
                            ui.horizontal(|ui| {
                                ui.label("HEX");
                                let response = ui.add(
                                    egui::TextEdit::singleline(&mut self.hex_color)
                                        .char_limit(7)
                                        .desired_width(104.0)
                                        .hint_text("#RRGGBB"),
                                );
                                let apply = ui.button("Apply").clicked()
                                    || (response.lost_focus()
                                        && ui.input(|input| input.key_pressed(egui::Key::Enter)));
                                if apply {
                                    if let Some(color) =
                                        crate::color_controls::parse_hex_rgb(&self.hex_color)
                                    {
                                        project.brush.color = color;
                                        self.hex_color_for = Some(color);
                                        self.status = "Brush color updated".into();
                                    } else {
                                        self.status =
                                            "Enter a six-digit color such as #C55CFF".into();
                                    }
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("RGB");
                                for component in &mut project.brush.color {
                                    ui.add(egui::DragValue::new(component).range(0..=255).speed(1));
                                }
                            });
                            if ui.button("Eyedropper  ·  I").clicked() {
                                self.tool = EditTool::Eyedropper;
                                self.color_flyout_open = false;
                            }
                            ui.separator();
                            ui.strong("Recent colors");
                            ui.horizontal_wrapped(|ui| {
                                if self.recent_brush_colors.is_empty() {
                                    ui.weak("Colors you choose will appear here.");
                                }
                                for (index, color) in
                                    self.recent_brush_colors.clone().into_iter().enumerate()
                                {
                                    let hex = crate::color_controls::format_hex_rgb(color);
                                    if color_swatch(
                                        ui,
                                        color,
                                        &format!("Use color {hex}"),
                                        project.brush.color == color,
                                        38.0,
                                    ) {
                                        project.brush.color = color;
                                    }
                                    if index == crate::workspace::MAX_RECENT_BRUSH_COLORS - 1 {
                                        break;
                                    }
                                }
                            });
                        });
                });
                if let Some(panel) = panel {
                    let position = [panel.response.rect.left(), panel.response.rect.top()];
                    if position != self.color_flyout_position {
                        self.color_flyout_position = position;
                        workspace_changed = true;
                    }
                }
                self.color_flyout_open = open;
            }

            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ctx, |ui| {
                    *central = ui.available_rect_before_wrap();
                    if session.mode() == crate::interaction::Mode::Live
                        && self.tool == EditTool::Gradient
                        && self.edit_pointer.is_some()
                        && self.edit_points.len() == 2
                        && let Some(mapping) = CanvasMapping::for_document(
                            [
                                (ctx.content_rect().width() * ctx.pixels_per_point()).round()
                                    as u32,
                                (ctx.content_rect().height() * ctx.pixels_per_point()).round()
                                    as u32,
                            ],
                            [
                                f64::from(session.live().project().state().width),
                                f64::from(session.live().project().state().height),
                            ],
                            [
                                f64::from(central.min.x * ctx.pixels_per_point()),
                                f64::from(central.min.y * ctx.pixels_per_point()),
                                f64::from(central.max.x * ctx.pixels_per_point()),
                                f64::from(central.max.y * ctx.pixels_per_point()),
                            ],
                        )
                        .and_then(|mapping| {
                            mapping.navigated(self.navigation.zoom, self.navigation.pan)
                        })
                        .ok()
                    {
                        let start = self.edit_points[0];
                        let end = self.edit_points[1];
                        let project = session.live().project();
                        let state = project.state();
                        let opacity = (project.brush.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                        let key = gradient_preview_key(
                            [state.width, state.height],
                            self.gradient_kind,
                            start,
                            end,
                            [project.brush.color, self.gradient_end_color],
                            opacity,
                            state.selection.as_ref(),
                        );
                        if self.gradient_preview_key != Some(key) {
                            let preview = gradient_preview_image(
                                [state.width, state.height],
                                self.gradient_kind,
                                start,
                                end,
                                [project.brush.color, self.gradient_end_color],
                                opacity,
                                state.selection.as_ref(),
                            );
                            if let Some(texture) = self.gradient_preview_texture.as_mut() {
                                texture.set(preview, egui::TextureOptions::LINEAR);
                            } else {
                                self.gradient_preview_texture = Some(ctx.load_texture(
                                    "provisional-gradient-preview",
                                    preview,
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                            self.gradient_preview_key = Some(key);
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_GRADIENT_PREVIEW: {:?} {} {} {}",
                                    self.gradient_kind,
                                    start[0],
                                    start[1],
                                    end[0]
                                );
                            }
                        }
                        if let Some(texture) = self.gradient_preview_texture.as_ref()
                            && let (Ok(top_left), Ok(bottom_right)) = (
                                mapping.document_to_client([0.0, 0.0]),
                                mapping.document_to_client([
                                    f64::from(state.width),
                                    f64::from(state.height),
                                ]),
                            )
                        {
                            let scale = f64::from(ctx.pixels_per_point());
                            let image_rect = egui::Rect::from_min_max(
                                egui::pos2(
                                    (top_left[0] / scale) as f32,
                                    (top_left[1] / scale) as f32,
                                ),
                                egui::pos2(
                                    (bottom_right[0] / scale) as f32,
                                    (bottom_right[1] / scale) as f32,
                                ),
                            );
                            ui.painter().image(
                                texture.id(),
                                image_rect,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                egui::Color32::WHITE,
                            );
                            if let (Ok(from), Ok(to)) = (
                                mapping.document_to_client(start),
                                mapping.document_to_client(end),
                            ) {
                                let to_points = |point: [f64; 2]| {
                                    egui::pos2((point[0] / scale) as f32, (point[1] / scale) as f32)
                                };
                                let from = to_points(from);
                                let to = to_points(to);
                                ui.painter().line_segment(
                                    [from, to],
                                    egui::Stroke::new(4.0, egui::Color32::BLACK),
                                );
                                ui.painter().line_segment(
                                    [from, to],
                                    egui::Stroke::new(1.5, egui::Color32::WHITE),
                                );
                                for (point, color) in
                                    [(from, project.brush.color), (to, self.gradient_end_color)]
                                {
                                    let fill =
                                        egui::Color32::from_rgb(color[0], color[1], color[2]);
                                    ui.painter().circle_filled(point, 5.0, fill);
                                    ui.painter().circle_stroke(
                                        point,
                                        6.0,
                                        egui::Stroke::new(1.5, egui::Color32::WHITE),
                                    );
                                }
                            }
                        }
                    }
                });

            let mut screen_viewport = if self.show_controls && screen.width() >= 880.0 {
                *central
            } else if self.show_controls {
                ctx.content_rect()
            } else {
                *central
            };
            // References normally live in their Inspector tab. Pinning
            // presents just the selected image as a bounded canvas picture-
            // in-picture, never as a stack of independent utility windows.
            let temporary_pinned_workspace = self.references_pinned
                && !self.welcome
                && !self.new_dialog
                && !self.recovery_manager
                && !self.references.is_empty();
            let reference_presentation_transition =
                temporary_pinned_workspace != self.reference_layout_was_pinned;
            if temporary_pinned_workspace {
                let navigation_controls_visible = !self.welcome
                    && !self.new_dialog
                    && !self.manual_file_dialog
                    && !self.brush_flyout_open
                    && !self.layers_flyout_open
                    && !self.color_flyout_open;
                let protected_controls = navigation_controls_visible
                    .then(|| crate::studio_layout::canvas_navigation_protection_rect(*central))
                    .filter(|rect| rect.is_positive())
                    .into_iter()
                    .collect::<Vec<_>>();
                let safe_viewport = crate::studio_layout::pinned_reference_viewport(
                    screen_viewport,
                    self.inspector_rect,
                    self.palette_rect,
                    &protected_controls,
                );
                if safe_viewport != screen_viewport {
                    screen_viewport = safe_viewport;
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_PINNED_REFERENCE_SAFE_VIEWPORT: {:.1} {:.1} {:.1} {:.1}",
                            screen_viewport.left(),
                            screen_viewport.top(),
                            screen_viewport.width(),
                            screen_viewport.height(),
                        );
                    }
                }
            }
            let reference_count = self.references.len();
            let last_reference_index = reference_count.saturating_sub(1);
            let reference_pip_rect = temporary_pinned_workspace
                .then(|| {
                    crate::studio_layout::reference_picture_in_picture(
                        screen_viewport,
                        self.reference_pip_position,
                    )
                })
                .flatten();
            self.reference_pip_visible = reference_pip_rect.is_some();
            if reference_pip_rect.is_none() {
                self.reference_pip_drag_origin = None;
                self.reference_pip_snap_pending = None;
            }
            let reference_overlay_active = reference_pip_rect.is_some();
            let reference_visible_workspace = false;
            if self.test_path_dialog
                && self.test_reference_overlay_state != Some(reference_overlay_active)
            {
                self.test_reference_overlay_state = Some(reference_overlay_active);
                crate::studio_log!(
                    "UI_TEST_REFERENCE_OVERLAY_ACTIVE: {}",
                    reference_overlay_active
                );
            }
            let mut compact_reference_request = None;
            for (index, reference) in self.references.iter_mut().enumerate() {
                let visible_in_reference_inspector = self.show_controls
                    && self.inspector_tab == crate::workspace::InspectorTab::References
                    && !self.welcome
                    && !self.new_dialog
                    && !self.recovery_manager
                    && index == active_compact_reference;
                if !visible_in_reference_inspector {
                    reference.viewport = None;
                }
            }
            // Do not expose imported references as floating windows by
            // default. Their image-first board is the References Inspector;
            // an explicit pin creates one compact, workspace-only overlay.
            if let (Some(pip_rect), Some(reference)) = (
                reference_pip_rect,
                self.references.get_mut(active_compact_reference),
            ) {
                let source_size = reference.texture.size_vec2();
                let reference_id = reference.layout.path.clone();
                let mut close_pip = false;
                let mut pip_request = None;
                let mut title_drag_state = None;
                let pip_size = pip_rect.size();
                let pending_snap = self.reference_pip_snap_pending.take();
                let area = egui::Area::new(egui::Id::new("studio-reference-picture-in-picture"))
                    .order(egui::Order::Foreground)
                    .default_pos(pip_rect.min)
                    .default_size(pip_size)
                    .constrain_to(screen_viewport)
                    // The title is the explicit drag handle. Keep movement in
                    // its response so controls and image gestures cannot move
                    // the overlay accidentally.
                    .movable(false);
                let area = if let Some(position) = pending_snap {
                    area.current_pos(egui::pos2(position[0], position[1]))
                } else {
                    area
                };
                let area = area.show(ctx, |ui| {
                        egui::Frame::window(ui.style())
                            .inner_margin(egui::Margin::same(4))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(2.0, 2.0);
                                ui.set_width((pip_size.x - 12.0).max(132.0));
                                let drag_title = ui.add_sized(
                                    [ui.available_width(), 20.0],
                                    egui::Label::new(format!(
                                        "⠿  Reference {} / {}",
                                        active_compact_reference + 1,
                                        reference_count
                                    ))
                                    .sense(egui::Sense::drag()),
                                );
                                title_drag_state = Some((
                                    drag_title.hovered(),
                                    drag_title.drag_started(),
                                    drag_title.dragged(),
                                    drag_title.drag_stopped(),
                                    drag_title.drag_delta(),
                                ));
                                drag_title.widget_info(|| egui::WidgetInfo::labeled(
                                    egui::WidgetType::Label,
                                    true,
                                    "Drag to move pinned reference image",
                                ));
                                ui.horizontal(|ui| {
                                    let previous = ui.add_enabled_ui(reference_count > 1, |ui| {
                                        ui.add_sized([44.0, 44.0], egui::Button::new("‹"))
                                    }).inner;
                                    previous.widget_info(|| egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        "Show previous reference image",
                                    ));
                                    if previous.on_hover_text("Show previous reference image").clicked() {
                                        pip_request = Some((active_compact_reference + reference_count - 1) % reference_count);
                                    }
                                    ui.weak(format!("{}/{}", active_compact_reference + 1, reference_count));
                                    let next = ui.add_enabled_ui(reference_count > 1, |ui| {
                                        ui.add_sized([44.0, 44.0], egui::Button::new("›"))
                                    }).inner;
                                    next.widget_info(|| egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        "Show next reference image",
                                    ));
                                    if next.on_hover_text("Show next reference image").clicked() {
                                        pip_request = Some((active_compact_reference + 1) % reference_count);
                                    }
                                    let unpin = ui.add_sized([44.0, 44.0], egui::Button::new("×"));
                                    unpin.widget_info(|| egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        ui.is_enabled(),
                                        "Unpin reference overlay",
                                    ));
                                    if unpin.on_hover_text("Unpin reference overlay").clicked() {
                                        close_pip = true;
                                    }
                                });
                                let image_size = egui::vec2(
                                    ui.available_width().max(1.0),
                                    (pip_size.y - 82.0).max(48.0),
                                );
                                let (viewport, response) = ui.allocate_exact_size(image_size, egui::Sense::hover());
                                reference.viewport = Some(viewport);
                                let image_rect = reference_image_rect(
                                    viewport,
                                    source_size,
                                    reference.layout.view_zoom,
                                    reference.layout.view_pan,
                                );
                                ui.painter().rect_filled(viewport, 3.0, ui.visuals().extreme_bg_color);
                                if let Some(image_rect) = image_rect {
                                    ui.painter().with_clip_rect(viewport).image(
                                        reference.texture.id(),
                                        image_rect,
                                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                                        egui::Color32::from_white_alpha((reference.layout.opacity * 255.0).round() as u8),
                                    );
                                }
                                if response.hovered() {
                                    let scroll_y = ui.input(|input| input.smooth_scroll_delta.y);
                                    if scroll_y != 0.0
                                        && let Some(pointer) = response.hover_pos()
                                    {
                                        reference_zoom_about(
                                            &mut reference.layout,
                                            viewport,
                                            pointer,
                                            pointer,
                                            (scroll_y * 0.002).exp(),
                                        );
                                    }
                                }
                                let _ = response.clone().on_hover_text(format!(
                                    "{} · {} × {} px · references are not part of artwork or exports",
                                    reference_id.file_name().and_then(|name| name.to_str()).unwrap_or("Reference image"),
                                    reference.source_size[0], reference.source_size[1]
                                ));
                                if self.test_path_dialog {
                                    crate::studio_log!(
                                        "UI_TEST_REFERENCE_PIP_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                        viewport.left(), viewport.top(), viewport.width(), viewport.height(), ctx.pixels_per_point()
                                    );
                                }
                            });
                    });
                let realized = area.response.rect;
                if realized.is_positive() {
                    let area_position = [realized.left(), realized.top()];
                    let (title_hovered, title_started, title_dragged, title_stopped, title_delta) =
                        title_drag_state.unwrap_or((false, false, false, false, egui::Vec2::ZERO));
                    if title_started || (title_dragged && self.reference_pip_drag_origin.is_none())
                    {
                        self.reference_pip_drag_origin = Some(area_position);
                        self.reference_pip_position = area_position;
                    }
                    let drag_origin = self.reference_pip_drag_origin;
                    let drag_position = drag_origin.map(|_| {
                        let candidate = [
                            self.reference_pip_position[0] + title_delta.x,
                            self.reference_pip_position[1] + title_delta.y,
                        ];
                        crate::studio_layout::reference_picture_in_picture(
                            screen_viewport,
                            candidate,
                        )
                        .map(|rect| [rect.left(), rect.top()])
                        .unwrap_or(self.reference_pip_position)
                    });
                    if self.test_path_dialog
                        && (title_hovered || title_started || title_dragged || title_stopped)
                    {
                        crate::studio_log!(
                            "UI_TEST_REFERENCE_PIP_DRAG_STATE: title_hover={} started={} dragged={} stopped={} rect={:.1},{:.1},{:.1},{:.1} delta={:.1},{:.1}",
                            title_hovered,
                            title_started,
                            title_dragged,
                            title_stopped,
                            realized.left(),
                            realized.top(),
                            realized.width(),
                            realized.height(),
                            title_delta.x,
                            title_delta.y,
                        );
                    }
                    if title_dragged && let Some(position) = drag_position {
                        self.reference_pip_position = position;
                        self.reference_pip_snap_pending = Some(position);
                        workspace_changed = true;
                    }
                    if title_stopped {
                        if drag_origin.is_some() {
                            let position = self.reference_pip_position;
                            let dragged_rect = egui::Rect::from_min_size(
                                egui::pos2(position[0], position[1]),
                                realized.size(),
                            );
                            if let Some(snapped) = crate::studio_layout::snap_reference_picture(
                                screen_viewport,
                                dragged_rect,
                            ) {
                                let snapped_position = [snapped.left(), snapped.top()];
                                self.reference_pip_position = snapped_position;
                                self.reference_pip_snap_pending = Some(snapped_position);
                            } else {
                                self.reference_pip_position = position;
                                self.reference_pip_snap_pending = Some(position);
                            }
                            workspace_changed = true;
                            ctx.request_repaint();
                        }
                        self.reference_pip_drag_origin = None;
                    } else if drag_origin.is_some()
                        && !ctx.input(|input| input.pointer.primary_down())
                        && !title_dragged
                    {
                        // Clear stale drag state after focus loss or pointer
                        // cancellation, without retaining a stuck gesture.
                        self.reference_pip_drag_origin = None;
                    }
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_REFERENCE_PIP_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            realized.left(),
                            realized.top(),
                            realized.width(),
                            realized.height(),
                            ctx.pixels_per_point()
                        );
                    }
                }
                if close_pip {
                    self.references_pinned = false;
                    self.reference_pip_drag_origin = None;
                    self.reference_pip_snap_pending = None;
                    workspace_changed = true;
                }
                compact_reference_request = pip_request;
            }
            for (index, reference) in self.references.iter_mut().enumerate() {
                let visible_in_inspector = self.show_controls
                    && self.inspector_tab == crate::workspace::InspectorTab::References
                    && !self.welcome
                    && !self.new_dialog
                    && !self.recovery_manager
                    && index == active_compact_reference;
                let visible_in_picture_in_picture =
                    temporary_pinned_workspace && index == active_compact_reference;
                if !reference_visible_workspace
                    && !visible_in_inspector
                    && !visible_in_picture_in_picture
                {
                    reference.viewport = None;
                    continue;
                }
                // The old independent reference windows are intentionally
                // disabled. Keep the selected Inspector/PIP viewport that was
                // registered above; clearing it here would break touch and
                // pointer gesture targeting while leaving the image visible.
                if !reference_visible_workspace {
                    continue;
                }
                let file_name = reference
                    .layout
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Reference image")
                    .to_owned();
                // Use a stable, compact panel title instead of letting a long
                // source filename force the floating window wider than its
                // compact viewport slot. Keep the original filename available
                // in the settings menu and image tooltip.
                let title = if compact_workspace && reference_count > 1 {
                    format!("Reference {}/{}", index + 1, reference_count)
                } else {
                    format!("Reference {}", index + 1)
                };
                let reference_id = reference.layout.path.clone();
                let compact_index = usize::from(self.layers_flyout_open)
                    + if compact_workspace { 0 } else { index };
                let compact_rect = compact_companion_panels
                    .as_ref()
                    .and_then(|rects| rects.get(compact_index).copied());
                let compact = compact_rect.is_some();
                if self.test_path_dialog && compact_workspace {
                    crate::studio_log!(
                        "UI_TEST_COMPACT_REFERENCE_ACTIVE: {} {}",
                        index,
                        reference_count
                    );
                }
                if self.test_path_dialog && screen_viewport.width() < 760.0 {
                    crate::studio_log!(
                        "UI_TEST_REFERENCE_COMPACT_TARGET: {} compact={} target={:?} current={:?}",
                        index,
                        compact,
                        compact_rect,
                        compact_rect
                            .and_then(|_| egui::AreaState::load(
                                ctx,
                                reference_panel_id(&reference_id, true, compact_layout_key)
                            ))
                            .map(|state| state.rect()),
                    );
                }
                let id = reference_panel_id(&reference_id, compact, compact_layout_key);
                let mut open = true;
                let mut remove_requested = false;
                let mut center_requested = false;
                let mut reset_position_requested = false;
                let before = reference.layout.clone();
                let initial_layout_pending = reference.initial_layout_pending;
                let window_size = compact_rect.map_or_else(
                    || {
                        [
                            before.size[0].min(screen_viewport.width().max(1.0)),
                            before.size[1].min(screen_viewport.height().max(1.0)),
                        ]
                    },
                    |rect| [(rect.width() - 14.0).max(180.0), rect.height()],
                );
                let desired_pos = compact_rect.map_or_else(
                    || clamp_reference_position(before.position, window_size, screen_viewport),
                    |rect| rect.min,
                );
                let area = egui::AreaState::load(ctx, id);
                let current_rect = area.map(|state| state.rect());
                let current_pos = current_rect.map(|rect| rect.min);
                let correction = current_pos.and_then(|current| {
                    if compact {
                        let current_rect = current_rect.unwrap_or_else(|| {
                            egui::Rect::from_min_size(
                                current,
                                egui::vec2(window_size[0], window_size[1]),
                            )
                        });
                        let overlaps_other_panel = compact_companion_panels
                            .as_ref()
                            .into_iter()
                            .flatten()
                            .enumerate()
                            .any(|(other_index, other)| {
                                other_index != compact_index && current_rect.intersects(*other)
                            });
                        let overlaps_palette = self
                            .palette_rect
                            .is_some_and(|palette| current_rect.intersects(palette));
                        let invalid = !screen_viewport.contains_rect(current_rect)
                            || overlaps_palette
                            || overlaps_other_panel;
                        invalid.then_some(desired_pos)
                    } else {
                        let safe_current = clamp_reference_position(
                            [current.x, current.y],
                            window_size,
                            screen_viewport,
                        );
                        let persisted_differs = current.distance(desired_pos) > 1.0
                            && before.position != [current.x, current.y];
                        let target = if persisted_differs {
                            desired_pos
                        } else {
                            safe_current
                        };
                        (current.distance(target) > 1.0).then_some(target)
                    }
                });
                let mut window = egui::Window::new(egui::RichText::new(title).size(18.0).strong())
                    .order(egui::Order::Foreground)
                    .id(id)
                    .open(&mut open)
                    .movable(!before.position_locked)
                    .resizable(!compact)
                    .max_size(if compact {
                        egui::vec2(window_size[0], window_size[1])
                    } else {
                        screen_viewport.size()
                    })
                    .default_size(egui::vec2(window_size[0], window_size[1]));
                if let Some(pos) = correction {
                    window = window.current_pos(pos);
                } else {
                    window = window.default_pos(desired_pos);
                }
                if compact {
                    window = window.fixed_size(egui::vec2(window_size[0], window_size[1]));
                }
                let response = window.show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if compact {
                            ui.spacing_mut().item_spacing.x = 2.0;
                        }
                        if compact && reference_count > 1 {
                            let previous = ui
                                .add_sized(
                                    [if compact { 24.0 } else { 28.0 }, 32.0],
                                    egui::Button::new("‹"),
                                )
                                .on_hover_text("Show previous reference image");
                            previous.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    "Show previous reference image",
                                )
                            });
                            if previous.clicked() {
                                compact_reference_request =
                                    Some((index + reference_count - 1) % reference_count);
                            }
                            ui.small(format!("{}/{}", index + 1, reference_count));
                            let next = ui
                                .add_sized(
                                    [if compact { 24.0 } else { 28.0 }, 32.0],
                                    egui::Button::new("›"),
                                )
                                .on_hover_text("Show next reference image");
                            next.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    ui.is_enabled(),
                                    "Show next reference image",
                                )
                            });
                            if next.clicked() {
                                compact_reference_request = Some((index + 1) % reference_count);
                            }
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_REFERENCE_COMPACT_NAV: {} {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    index,
                                    reference_count,
                                    next.rect.left(),
                                    next.rect.top(),
                                    next.rect.width(),
                                    next.rect.height(),
                                    ctx.pixels_per_point(),
                                );
                            }
                        }
                        let zoom_out = ui
                            .add_sized(
                                [if compact { 24.0 } else { 36.0 }, 32.0],
                                egui::Button::new("−"),
                            )
                            .on_hover_text("Zoom out reference image");
                        zoom_out.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                ui.is_enabled(),
                                "Zoom out reference image",
                            )
                        });
                        if zoom_out.clicked() {
                            if let Some(viewport) = reference.viewport {
                                reference_zoom_about(
                                    &mut reference.layout,
                                    viewport,
                                    viewport.center(),
                                    viewport.center(),
                                    0.8,
                                );
                            } else {
                                reference.layout.view_zoom =
                                    (reference.layout.view_zoom * 0.8).max(0.25);
                            }
                        }
                        let zoom_in = ui
                            .add_sized(
                                [if compact { 24.0 } else { 36.0 }, 32.0],
                                egui::Button::new("+"),
                            )
                            .on_hover_text("Zoom in reference image");
                        zoom_in.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                ui.is_enabled(),
                                "Zoom in reference image",
                            )
                        });
                        if zoom_in.clicked() {
                            if let Some(viewport) = reference.viewport {
                                reference_zoom_about(
                                    &mut reference.layout,
                                    viewport,
                                    viewport.center(),
                                    viewport.center(),
                                    1.25,
                                );
                            } else {
                                reference.layout.view_zoom =
                                    (reference.layout.view_zoom * 1.25).min(8.0);
                            }
                        }
                        ui.weak(format!("{:.0}%", reference.layout.view_zoom * 100.0));
                        let settings = ui.menu_button(if compact { "⋯" } else { "Settings" }, |ui| {
                            ui.weak(file_name);
                            ui.separator();
                            let center_image = ui.button("Center image");
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_REFERENCE_CENTER_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    center_image.rect.left(),
                                    center_image.rect.top(),
                                    center_image.rect.width(),
                                    center_image.rect.height(),
                                    ui.ctx().pixels_per_point(),
                                );
                            }
                            if center_image.clicked() {
                                reference.layout.view_pan = [0.0, 0.0];
                                if self.test_path_dialog && self.test_reference_import.is_some() {
                                    self.test_reference_centered = true;
                                }
                                ui.close();
                            }
                            if ui.button("Fit image to window").clicked() {
                                reference.layout.view_zoom = 1.0;
                                reference.layout.view_pan = [0.0, 0.0];
                                ui.close();
                            }
                            if ui.button("Center reference window").clicked() {
                                center_requested = true;
                                ui.close();
                            }
                            if ui.button("Reset window position").clicked() {
                                reset_position_requested = true;
                                ui.close();
                            }
                            ui.checkbox(
                                &mut reference.layout.position_locked,
                                "Lock window position",
                            );
                            ui.add(
                                egui::Slider::new(&mut reference.layout.opacity, 0.05..=1.0)
                                    .text("Opacity"),
                            );
                            if ui.button("Remove reference…").clicked() {
                                remove_requested = true;
                                ui.close();
                            }
                        });
                        settings.response.widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::WidgetType::Button,
                                ui.is_enabled(),
                                "Reference settings",
                            )
                        });
                        let settings_rect = settings.response.rect;
                        settings.response.on_hover_text("Reference settings");
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_REFERENCE_SETTINGS_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                settings_rect.left(),
                                settings_rect.top(),
                                settings_rect.width(),
                                settings_rect.height(),
                                ctx.pixels_per_point(),
                            );
                        }
                    });
                    let mut available = ui.available_size().max(egui::vec2(48.0, 48.0));
                    if compact {
                        // A reference board can have a fixed minimum body height
                        // for its image viewport. Cap that viewport temporarily
                        // so the decorated window stays above the app status
                        // strip at 640 × 480; larger layouts retain the natural
                        // image area and the saved panel size is untouched.
                        let source_size = reference.texture.size_vec2();
                        let fit_height = if source_size.x > 0.0 {
                            available.x * source_size.y / source_size.x
                        } else {
                            132.0
                        };
                        let panel_content_height = compact_rect
                            .map(|rect| (rect.height() - 132.0).max(48.0))
                            .unwrap_or(132.0);
                        available.y = available
                            .y
                            .min(fit_height)
                            .min(panel_content_height)
                            .max(48.0);
                    }
                    let source_size = reference.texture.size_vec2();
                    let (viewport, image_response) =
                        ui.allocate_exact_size(available, egui::Sense::drag());
                    image_response.clone().on_hover_text(format!(
                        "Original image: {} × {} pixels",
                        reference.source_size[0], reference.source_size[1]
                    ));
                    reference.viewport = Some(viewport);
                    if image_response.hovered() {
                        let scroll_y = ui.input(|input| input.smooth_scroll_delta.y);
                        if scroll_y != 0.0
                            && let Some(pointer) = image_response.hover_pos()
                        {
                            reference_zoom_about(
                                &mut reference.layout,
                                viewport,
                                pointer,
                                pointer,
                                (scroll_y * 0.002).exp(),
                            );
                        }
                    }
                    if image_response.dragged() {
                        let delta = image_response.drag_delta();
                        reference.layout.view_pan[0] =
                            (reference.layout.view_pan[0] + delta.x).clamp(-10000.0, 10000.0);
                        reference.layout.view_pan[1] =
                            (reference.layout.view_pan[1] + delta.y).clamp(-10000.0, 10000.0);
                    }
                    let image_rect = reference_image_rect(
                        viewport,
                        source_size,
                        reference.layout.view_zoom,
                        reference.layout.view_pan,
                    );
                    if let Some(image_rect) = image_rect {
                        let visible_image_rect = image_rect.intersect(viewport);
                        if self.test_path_dialog
                            && reference_visible_workspace
                            && visible_image_rect.is_positive()
                        {
                            if compact_workspace {
                                crate::studio_log!(
                                    "UI_TEST_REFERENCE_COMPACT_IMAGE_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    index,
                                    visible_image_rect.left(),
                                    visible_image_rect.top(),
                                    visible_image_rect.width(),
                                    visible_image_rect.height(),
                                    ctx.pixels_per_point(),
                                );
                            }
                            crate::studio_log!(
                                "UI_TEST_REFERENCE_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                visible_image_rect.left(),
                                visible_image_rect.top(),
                                visible_image_rect.width(),
                                visible_image_rect.height(),
                                ctx.pixels_per_point(),
                            );
                            if index == last_reference_index {
                                crate::studio_log!(
                                    "UI_TEST_REFERENCE_LAST_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                    visible_image_rect.left(),
                                    visible_image_rect.top(),
                                    visible_image_rect.width(),
                                    visible_image_rect.height(),
                                    ctx.pixels_per_point(),
                                );
                            }
                        }
                        ui.painter().with_clip_rect(viewport).image(
                            reference.texture.id(),
                            image_rect,
                            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                            egui::Color32::from_white_alpha(
                                (reference.layout.opacity * 255.0).round() as u8,
                            ),
                        );
                        if self.test_path_dialog
                            && reference_visible_workspace
                            && !self.test_reference_preview_logged
                        {
                            self.test_reference_preview_logged = true;
                            crate::studio_log!(
                                "UI_TEST_REFERENCE_IMAGE_VISIBLE: {}x{}",
                                reference.source_size[0], reference.source_size[1]
                            );
                        }
                    }
                    if image_response.dragged() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    } else if image_response.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                    }
                });
                if let Some(response) = response {
                    let rect = response.response.rect;
                    if self.test_path_dialog && reference_visible_workspace {
                        crate::studio_log!(
                            "UI_TEST_REFERENCE_WINDOW_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            rect.left(),
                            rect.top(),
                            rect.width(),
                            rect.height(),
                            ctx.pixels_per_point(),
                        );
                        crate::studio_log!(
                            "UI_TEST_REFERENCE_LAYOUT_RECT: {} {:.1} {:.1} {:.1} {:.1} {:.2}",
                            index,
                            rect.left(),
                            rect.top(),
                            rect.width(),
                            rect.height(),
                            ctx.pixels_per_point(),
                        );
                        if index == last_reference_index {
                            crate::studio_log!(
                                "UI_TEST_REFERENCE_LAST_WINDOW_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                rect.left(),
                                rect.top(),
                                rect.width(),
                                rect.height(),
                                ctx.pixels_per_point(),
                            );
                        }
                    }
                    let next_position = if center_requested {
                        centered_reference_position([rect.width(), rect.height()], screen_viewport)
                    } else if reset_position_requested {
                        clamp_reference_position(
                            [40.0 + index as f32 * 28.0, 80.0 + index as f32 * 24.0],
                            [rect.width(), rect.height()],
                            screen_viewport,
                        )
                    } else {
                        clamp_reference_position(
                            [rect.min.x, rect.min.y],
                            [rect.width(), rect.height()],
                            screen_viewport,
                        )
                    };
                    let user_moved_window = response.response.dragged()
                        && ctx
                            .input(|input| input.pointer.button_down(egui::PointerButton::Primary));
                    let explicitly_repositioned = center_requested || reset_position_requested;
                    if initial_layout_pending {
                        // egui can enlarge the requested new-window size for
                        // its title bar and reference controls. Persist one
                        // correction from the realized window bounds so the
                        // first saved placement stays fully visible.
                        reference.layout.position = [next_position.x, next_position.y];
                        reference.initial_layout_pending = false;
                        workspace_changed = true;
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_REFERENCE_INITIAL_LAYOUT_SETTLED: {index} {:.1} {:.1} {:.1} {:.1}",
                                next_position.x,
                                next_position.y,
                                rect.width(),
                                rect.height(),
                            );
                        }
                    } else if crate::studio_layout::should_persist_reference_position(
                        reference_presentation_transition,
                        user_moved_window,
                        explicitly_repositioned,
                    ) {
                        reference.layout.position = [next_position.x, next_position.y];
                    }
                    if !compact && !temporary_pinned_workspace && !reference_presentation_transition
                    {
                        reference.layout.size = [rect.width(), rect.height()];
                    }
                    if center_requested || reset_position_requested {
                        workspace_changed = true;
                    }
                    workspace_changed |= reference.layout != before;
                }
                if !open || remove_requested {
                    workspace_changed = true;
                    reference.layout.opacity = 0.0;
                }
            }
            self.reference_layout_was_pinned = temporary_pinned_workspace;
            if let Some(next_reference) = compact_reference_request
                && next_reference < self.references.len()
            {
                self.compact_reference_index = next_reference;
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_REFERENCE_COMPACT_ACTIVE: {next_reference}");
                }
                ctx.request_repaint();
            }
            if self
                .references
                .iter()
                .any(|reference| reference.layout.size[0] == 0.0)
            {
                // Invalid persisted geometry is sanitized by WorkspacePreferences.
                workspace_changed = true;
            }
            self.references
                .retain(|reference| reference.layout.opacity >= 0.05);
            if self.test_path_dialog && reference_visible_workspace {
                crate::studio_log!("UI_TEST_REFERENCE_PANEL_COUNT: {}", self.references.len());
            }
            if !self.welcome && !self.new_dialog && !self.manual_file_dialog {
                let mut panel_open = self.symmetry_panel_open;
                let mut symmetry_changed = false;
                let mut origin_armed = self.symmetry_origin_armed;
                let screen = ctx.content_rect();
                let default_pos = egui::pos2(
                    (screen.right() - 292.0).max(screen.left() + 8.0),
                    (screen.top() + 72.0).min(screen.bottom() - 180.0),
                );
                egui::Window::new("Drawing Symmetry")
                    .id(egui::Id::new("Drawing Symmetry"))
                    .open(&mut panel_open)
                    .default_pos(default_pos)
                    .default_width(264.0)
                    .max_width((screen.width() - 16.0).max(220.0))
                    .resizable(false)
                    .show(ctx, |ui| {
                        symmetry_changed = symmetry_panel_contents(
                            ui,
                            &mut self.symmetry,
                            &mut origin_armed,
                            self.test_path_dialog,
                        );
                    });
                self.symmetry_panel_open = panel_open;
                if !panel_open {
                    origin_armed = false;
                }
                if self.symmetry.mode == paint_document::SymmetryMode::Off {
                    origin_armed = false;
                }
                if origin_armed != self.symmetry_origin_armed {
                    self.symmetry_origin_armed = origin_armed;
                    if self.test_path_dialog {
                        crate::studio_log!("UI_TEST_SYMMETRY_ORIGIN_ARMED: {origin_armed}");
                    }
                }
                if symmetry_changed {
                    workspace_changed = true;
                    ctx.request_repaint();
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_SYMMETRY_CHANGED: {:?} axes={} center={:.3},{:.3}",
                            self.symmetry.mode,
                            self.symmetry.axes,
                            self.symmetry.center[0],
                            self.symmetry.center[1]
                        );
                    }
                }
                if self.test_path_dialog && self.symmetry_panel_open {
                    crate::studio_log!(
                        "UI_TEST_SYMMETRY_PANEL: {:?} axes={} center={:.3},{:.3}",
                        self.symmetry.mode,
                        self.symmetry.axes,
                        self.symmetry.center[0],
                        self.symmetry.center[1]
                    );
                }
            }
            self.workspace_save_pending |= workspace_changed;
            if self.workspace_save_pending && !ctx.input(|input| input.pointer.any_down()) {
                self.workspace_save_pending = false;
                if let Err(error) = self.persist_workspace() {
                    self.status = format!("Could not save workspace layout: {error}");
                }
            }
        }

        if !self.welcome
            && !self.new_dialog
            && !self.manual_file_dialog
            && !self.brush_flyout_open
            && !self.layers_flyout_open
            && !self.color_flyout_open
        {
            egui::Area::new(egui::Id::new("canvas zoom controls"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(central.right() - 250.0, central.bottom() - 48.0))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(ui.visuals().panel_fill)
                        .corner_radius(10.0)
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui.small_button("−").on_hover_text("Zoom out").clicked() {
                                    self.workspace_needs_save |= self.navigation.pinch(
                                        self.workspace_center,
                                        self.workspace_center,
                                        self.workspace_center,
                                        0.8,
                                    );
                                }
                                ui.weak(format!("{:.0}%", self.navigation.zoom * 100.0));
                                if ui.small_button("+").on_hover_text("Zoom in").clicked() {
                                    self.workspace_needs_save |= self.navigation.pinch(
                                        self.workspace_center,
                                        self.workspace_center,
                                        self.workspace_center,
                                        1.25,
                                    );
                                }
                                if ui.button("Fit canvas").clicked() {
                                    self.navigation = Default::default();
                                    self.workspace_needs_save = true;
                                }
                            });
                        });
                });
        }

        if self.welcome {
            let screen = ctx.content_rect();
            let side_pad = if screen.width() < 720.0 { 16.0 } else { 32.0 };
            let mut open_recent = None;
            let mut open_project_requested = false;
            let mut remove_draft = None;
            let mut start_preset = None;
            let mut custom_size_requested = false;
            let featured_recent = self
                .recent_cards
                .iter()
                .find(|card| card.bytes.is_some() && card.thumbnail.is_some())
                .cloned();
            let has_featured_artwork = featured_recent
                .as_ref()
                .is_some_and(|card| card.thumbnail.is_some());
            egui::Area::new(egui::Id::new("studio home screen"))
                .order(egui::Order::Foreground)
                .fixed_pos(screen.min)
                .interactable(true)
                .show(ctx, |ui| {
                    ui.set_min_size(screen.size());
                    ui.set_max_size(screen.size());
                    egui::Frame::new()
                        .fill(ui.visuals().panel_fill)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                    let content_width = screen.width().min(1600.0);
                                    let content_left = ((screen.width() - content_width) * 0.5).max(0.0);
                                    ui.horizontal(|ui| {
                                        ui.add_space(content_left);
                                        ui.vertical(|ui| {
                                            ui.set_width(content_width);
                                            if self.test_path_dialog
                                                && screen.width() >= 1800.0
                                                && !self.test_home_content_bounds_logged
                                            {
                                                self.test_home_content_bounds_logged = true;
                                                let rect = ui.available_rect_before_wrap();
                                                crate::studio_log!(
                                                    "UI_TEST_HOME_CONTENT_BOUNDS: {:.1} {:.1} {:.1} {:.1}",
                                                    rect.left(), rect.top(), rect.width(), rect.height(),
                                                );
                                            }
                                ui.add_space(if screen.height() < 620.0 { 10.0 } else { 18.0 });
                                let hero_margin = if screen.width() < 720.0 { 16 } else { 28 };
                                crate::ui_tokens::hero_frame(ui.visuals())
                                    .inner_margin(egui::Margin::same(hero_margin))
                                    .show(ui, |ui| {
                                        ui.set_max_height(home_hero_height(screen.width()));
                                            ui.set_min_width((content_width - side_pad * 2.0).max(240.0));
                                        if !self.high_contrast {
                                            let bounds = ui.available_rect_before_wrap();
                                            let accent = ui.visuals().hyperlink_color;
                                            let radius = (bounds.width() * 0.17).clamp(80.0, 230.0);
                                            // A low-contrast violet halo gives the hero depth
                                            // without introducing fake artwork or competing
                                            // with an actual recent-project thumbnail.
                                            ui.painter().circle_filled(
                                                egui::pos2(bounds.right() - radius * 0.34, bounds.top() + radius * 0.24),
                                                radius,
                                                accent.gamma_multiply(if ui.visuals().dark_mode { 0.08 } else { 0.045 }),
                                            );
                                        }
                                        ui.horizontal(|ui| {
                                            crate::ui_tokens::brand_wordmark(ui, 40.0);
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                ui.weak("PAINT  ·  ILLUSTRATE  ·  EXPLORE");
                                            });
                                        });
                                        ui.add_space(if screen.width() < 760.0 { 8.0 } else { 18.0 });
                                        let compact = screen.width() < 760.0;
                                        ui.with_layout(
                                            if compact { egui::Layout::top_down(egui::Align::Min) } else { egui::Layout::left_to_right(egui::Align::Center) },
                                            |ui| {
                                                ui.vertical(|ui| {
                                                    ui.set_width(if compact {
                                                        content_width
                                                    } else {
                                                        content_width * 0.46
                                                    });
                                                    let surface = crate::ui_tokens::hero_surface(ui.visuals());
                                                    let foreground = crate::appearance::readable_text_color(
                                                        ui.visuals().text_color(), surface,
                                                    );
                                                    let muted = crate::appearance::readable_text_color(
                                                        ui.visuals().weak_text_color(), surface,
                                                    );
                                                    let dark_mode = ui.visuals().dark_mode;
                                                    let contrast = crate::appearance::contrast_ratio(foreground, surface);
                                                    let accent = crate::appearance::readable_text_accent(ui.visuals().hyperlink_color, surface);
                                                    let slogan_gradient = if self.high_contrast {
                                                        None
                                                    } else {
                                                        crate::appearance::accessible_text_gradient(
                                                            egui::Color32::from_rgb(165, 111, 255),
                                                            egui::Color32::from_rgb(235, 112, 220),
                                                            surface,
                                                        )
                                                    };
                                                    let slogan_contrast = slogan_gradient.map_or_else(
                                                        || crate::appearance::contrast_ratio(accent, surface),
                                                        |colors| crate::appearance::text_gradient_min_contrast(colors, surface),
                                                    );
                                                    if self.test_path_dialog && contrast >= 4.5 {
                                                        let logged = if dark_mode {
                                                            &mut self.test_home_dark_contrast_logged
                                                        } else {
                                                            &mut self.test_home_light_contrast_logged
                                                        };
                                                        if !*logged {
                                                            *logged = true;
                                                            crate::studio_log!("UI_TEST_HOME_HEADLINE_CONTRAST: {} {:.2}", if dark_mode { "dark" } else { "light" }, contrast);
                                                            crate::studio_log!("UI_TEST_HOME_SLOGAN_CONTRAST: {} {:.2}", if dark_mode { "dark" } else { "light" }, slogan_contrast);
                                                        }
                                                    }
                                                    if let Some(colors) = slogan_gradient {
                                                        let response = ui.add(
                                                            egui::Label::new(crate::ui_tokens::gradient_type_job(
                                                                "No limits. No bullshit.",
                                                                crate::ui_tokens::TypeRole::Slogan,
                                                                colors,
                                                            ))
                                                            .wrap(),
                                                        );
                                                        response.widget_info(|| {
                                                            egui::WidgetInfo::labeled(
                                                                egui::WidgetType::Label,
                                                                true,
                                                                "No limits. No bullshit.",
                                                            )
                                                        });
                                                    } else {
                                                        ui.label(crate::ui_tokens::type_text(
                                                            "No limits. No bullshit.",
                                                            crate::ui_tokens::TypeRole::Slogan,
                                                            accent,
                                                        ));
                                                    }
                                                    ui.add_space(4.0);
                                                    ui.label(crate::ui_tokens::display_text(
                                                        "Create, open, or continue artwork.",
                                                        (ui.available_width() * 0.065).clamp(30.0, 46.0),
                                                        foreground,
                                                    ));
                                                    ui.add_space(8.0);
                                                    ui.label(egui::RichText::new("Start something new, open a project, or continue where you left off.")
                                                        .size(if compact { 16.0 } else { 17.5 }).color(muted));
                                                    ui.add_space(if compact { 8.0 } else { 12.0 });
                                                    ui.horizontal_wrapped(|ui| {
                                                        let action_width = (screen.width() * 0.42).clamp(168.0, 232.0);
                                                        let action_height = if compact { 48.0 } else { 54.0 };
                                                        let accent_fill = ui.visuals().hyperlink_color;
                                                        let action_text = crate::appearance::readable_text_color(
                                                            ui.visuals().text_color(),
                                                            accent_fill,
                                                        );
                                                        let primary = egui::Button::new(crate::ui_tokens::type_text(
                                                            "New artwork",
                                                            crate::ui_tokens::TypeRole::Button,
                                                            action_text,
                                                        ))
                                                            .fill(accent_fill)
                                                            .min_size(egui::vec2(action_width, action_height));
                                                        if ui.add(primary).clicked() {
                                                            self.picker_from_welcome = false;
                                                            if !self.test_path_dialog { self.new_name = "Untitled".into(); }
                                                            self.new_from_welcome = true;
                                                            self.new_dialog = true;
                                                            self.welcome = false;
                                                        }
                                                        let open_project = ui.add_sized(
                                                            [action_width, action_height],
                                                            egui::Button::new("Open project…"),
                                                        );
                                                        if self.test_path_dialog {
                                                            crate::studio_log!(
                                                                "UI_TEST_HOME_OPEN_PROJECT_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                                open_project.rect.left(),
                                                                open_project.rect.top(),
                                                                open_project.rect.width(),
                                                                open_project.rect.height(),
                                                                ui.ctx().pixels_per_point(),
                                                            );
                                                        }
                                                        if open_project.clicked() {
                                                            if self.test_path_dialog {
                                                                crate::studio_log!("UI_TEST_HOME_OPEN_PROJECT_CLICKED");
                                                            }
                                                            self.picker_from_welcome = true;
                                                            self.picker = Some(FileRequest::OpenProject);
                                                            self.welcome = false;
                                                        }
                                                    });
                                                    if !compact {
                                                        ui.add_space(5.0);
                                                        ui.label(egui::RichText::new("Offline by default · Your work stays on this device.")
                                                            .size(13.0).color(muted));
                                                    }
                                                });
                                                if has_featured_artwork {
                                                    ui.add_space(18.0);
                                                    let preview_drawn = home_featured_artwork(
                                                        ui,
                                                        featured_recent.as_ref(),
                                                        &mut open_recent,
                                                        screen.height(),
                                                    );
                                                    if self.test_path_dialog
                                                        && preview_drawn
                                                        && !self.test_home_preview_logged
                                                    {
                                                        self.test_home_preview_logged = true;
                                                        crate::studio_log!("UI_TEST_HOME_RECENT_PREVIEW_VISIBLE");
                                                    }
                                                } else if !compact {
                                                    // A first-run Home still uses its generous
                                                    // horizontal hero for real choices, rather
                                                    // than leaving an empty image-sized void.
                                                    ui.add_space(18.0);
                                                    ui.vertical(|ui| {
                                                        ui.heading("Start with a canvas");
                                                        ui.weak("Popular formats · 300 DPI");
                                                        ui.add_space(6.0);
                                                        ui.horizontal_wrapped(|ui| {
                                                            let (_, card_width) =
                                                                quick_document_card_layout(
                                                                    (ui.available_width() - 8.0)
                                                                        .max(240.0),
                                                                );
                                                            for (name, width, height) in [
                                                                ("Portrait", 1800, 2400),
                                                                ("Square", 2048, 2048),
                                                                ("Landscape", 2400, 1800),
                                                            ] {
                                                                let (activated, rect) = home_document_card_with_rect(
                                                                    ui,
                                                                    name,
                                                                    [width, height],
                                                                    card_width,
                                                                );
                                                                let marker = [
                                                                    rect.left().round() as i32,
                                                                    rect.top().round() as i32,
                                                                    rect.width().round() as i32,
                                                                    rect.height().round() as i32,
                                                                    (ctx.pixels_per_point() * 100.0).round() as i32,
                                                                ];
                                                                if self.test_path_dialog
                                                                    && name == "Portrait"
                                                                    && self.test_home_preset_rect_logged != Some(marker)
                                                                {
                                                                    self.test_home_preset_rect_logged = Some(marker);
                                                                    crate::studio_log!(
                                                                        "UI_TEST_HOME_PRESET_CARD_RECT|Portrait|{:.1} {:.1} {:.1} {:.1} {:.2}",
                                                                        rect.left(), rect.top(), rect.width(), rect.height(), ctx.pixels_per_point(),
                                                                    );
                                                                }
                                                                if activated {
                                                                    start_preset =
                                                                        Some((width, height));
                                                                }
                                                            }
                                                        });
                                                        if ui
                                                            .button("Custom or print size…")
                                                            .clicked()
                                                        {
                                                            custom_size_requested = true;
                                                        }
                                                        if self.test_path_dialog
                                                            && !self.test_home_quick_start_logged
                                                        {
                                                            self.test_home_quick_start_logged = true;
                                                            crate::studio_log!("UI_TEST_HOME_QUICK_START_VISIBLE");
                                                        }
                                                    });
                                                }
                                            },
                                        );
                                    });
                                if has_featured_artwork || screen.width() < 760.0 {
                                    ui.add_space(12.0);
                                    ui.horizontal(|ui| {
                                        ui.add_space(side_pad);
                                        crate::ui_tokens::section_heading(
                                            ui,
                                            "Start with a canvas",
                                            Some("Choose a format, then fine-tune it"),
                                        );
                                    });
                                    ui.add_space(8.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add_space(side_pad);
                                        let (_, card_width) = quick_document_card_layout(
                                            (ui.available_width() - side_pad - 8.0).max(240.0),
                                        );
                                        for (name, width, height) in [
                                            ("Portrait", 1800, 2400),
                                            ("Square", 2048, 2048),
                                            ("Landscape", 2400, 1800),
                                            ("A4 Print", 2480, 3508),
                                        ] {
                                            let (activated, rect) = home_document_card_with_rect(
                                                ui,
                                                name,
                                                [width, height],
                                                card_width,
                                            );
                                            let marker = [
                                                rect.left().round() as i32,
                                                rect.top().round() as i32,
                                                rect.width().round() as i32,
                                                rect.height().round() as i32,
                                                (ctx.pixels_per_point() * 100.0).round() as i32,
                                            ];
                                            if self.test_path_dialog
                                                && name == "Portrait"
                                                && self.test_home_preset_rect_logged != Some(marker)
                                            {
                                                self.test_home_preset_rect_logged = Some(marker);
                                                crate::studio_log!(
                                                    "UI_TEST_HOME_PRESET_CARD_RECT|Portrait|{:.1} {:.1} {:.1} {:.1} {:.2}",
                                                    rect.left(), rect.top(), rect.width(), rect.height(), ctx.pixels_per_point(),
                                                );
                                            }
                                            if activated {
                                                start_preset = Some((width, height));
                                            }
                                        }
                                        if home_custom_document_card(ui, card_width) {
                                            custom_size_requested = true;
                                        }
                                    });
                                }
                                ui.add_space(if screen.height() < 620.0 { 16.0 } else { 24.0 });
                                let stack_home_sections = home_sections_stacked(screen.width());
                                ui.with_layout(
                                    if stack_home_sections {
                                        egui::Layout::top_down(egui::Align::Min)
                                    } else {
                                        egui::Layout::left_to_right(egui::Align::Min)
                                    },
                                    |ui| {
                                    ui.add_space(side_pad);
                                    let available_section_width = ui.available_width();
                                    let (recent_section_width, support_section_width) =
                                        if stack_home_sections {
                                            (available_section_width, available_section_width)
                                        } else {
                                            home_horizontal_section_widths(available_section_width)
                                        };
                                    ui.vertical(|ui| {
                                        ui.set_width(recent_section_width);
                                        crate::ui_tokens::section_heading(
                                            ui,
                                            "Recent artwork",
                                            Some("Ordered by most recently opened"),
                                        );
                                        ui.add_space(8.0);
                                        if self.recent.paths.is_empty() {
                                            crate::ui_tokens::card_frame(ui.visuals(), false).inner_margin(egui::Margin::same(22)).show(ui, |ui| {
                                                ui.set_min_width(ui.available_width().max(1.0));
                                                ui.label(crate::ui_tokens::type_text(
                                                    "Nothing recent yet",
                                                    crate::ui_tokens::TypeRole::CardTitle,
                                                    ui.visuals().text_color(),
                                                ));
                                                ui.label("Your projects will appear here after you save or open one.");
                                            });
                                        } else {
                                            recent_search_field(ui, &mut self.recent_search);
                                            let visible_recent = self.recent_cards.iter()
                                                .filter(|card| recent_project_matches(&card.path, &self.recent_search))
                                                .cloned()
                                                .collect::<Vec<_>>();
                                            if visible_recent.is_empty() {
                                                ui.add_space(8.0);
                                                ui.label(egui::RichText::new("No recent artwork matches that filename.").color(ui.visuals().weak_text_color()));
                                            } else {
                                            let gallery_width = ui.available_width();
                                            let max_columns = recent_gallery_max_columns(gallery_width);
                                            let displayed_count = visible_recent.len().min(8);
                                            let include_open_card = home_open_card_needed(
                                                displayed_count,
                                                max_columns,
                                                self.recent_search.trim().is_empty(),
                                            );
                                            let (columns, card_width) = recent_gallery_layout(
                                                gallery_width,
                                                displayed_count + usize::from(include_open_card),
                                            );
                                            egui::Grid::new("home recent projects").num_columns(columns).spacing([14.0, 14.0]).show(ui, |ui| {
                                                for (index, card) in visible_recent.iter().take(8).enumerate() {
                                                    let path = &card.path;
                                                    let thumbnail = card.thumbnail.clone();
                                                    let name = path.file_stem().unwrap_or_default().to_string_lossy();
                                                    let details = if let Some(bytes) = card.bytes {
                                                        let size_mb = bytes as f64 / (1024.0 * 1024.0);
                                                        let dimensions = card.dimensions.map(|(w, h, dpi)| format!("{w} × {h} px · {dpi} DPI")).unwrap_or_else(|| "Dimensions unavailable".into());
                                                        format!("{} · {size_mb:.1} MiB\n{}", dimensions, recent_opened_label(card.opened_unix_seconds))
                                                    } else {
                                                        "File moved or unavailable\nUse Open to locate the project again".into()
                                                    };
                                                    let available = card.bytes.is_some();
                                                    let card = crate::ui_tokens::card_frame(ui.visuals(), false).inner_margin(egui::Margin::same(12)).show(ui, |ui| {
                                                        ui.set_min_width(card_width);
                                                        ui.set_min_height(290.0);
                                                        ui.vertical(|ui| {
                                                            if let Some(texture) = thumbnail {
                                                                let source_size = texture.size();
                                                                let preview_height = recent_artwork_preview_height(card_width);
                                                                let scale = ((card_width - 30.0) / source_size[0] as f32).min(preview_height / source_size[1] as f32);
                                                                let image_size = egui::vec2(source_size[0] as f32 * scale, source_size[1] as f32 * scale);
                                                                let image_frame = egui::Frame::new().fill(ui.visuals().extreme_bg_color).corner_radius(8.0).inner_margin(4.0).show(ui, |ui| {
                                                                    ui.set_min_size(egui::vec2(card_width - 36.0, preview_height));
                                                                    ui.centered_and_justified(|ui| {
                                                                        ui.add(egui::Image::new((texture.id(), image_size)).fit_to_exact_size(image_size));
                                                                    });
                                                                });
                                                                if self.test_path_dialog
                                                                    && screen.width() >= 1800.0
                                                                    && index == 0
                                                                {
                                                                    let rect = image_frame.response.rect;
                                                                    crate::studio_log!(
                                                                        "UI_TEST_HOME_RECENT_THUMBNAIL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                                        rect.left(),
                                                                        rect.top(),
                                                                        rect.width(),
                                                                        rect.height(),
                                                                        ui.ctx().pixels_per_point(),
                                                                    );
                                                                }
                                                            } else {
                                                                egui::Frame::new().fill(ui.visuals().extreme_bg_color).corner_radius(6.0).show(ui, |ui| {
                                                                    ui.set_min_size(egui::vec2(card_width - 30.0, (card_width * 0.62).clamp(140.0, 220.0)));
                                                                    ui.centered_and_justified(|ui| { ui.weak("Artwork preview"); });
                                                                });
                                                            }
                                                            if self.test_path_dialog {
                                                                let badge_fill = ui.visuals().hyperlink_color;
                                                                let badge_text = crate::appearance::readable_text_color(
                                                                    ui.visuals().text_color(),
                                                                    badge_fill,
                                                                );
                                                                let badge = egui::Frame::new()
                                                                    .fill(badge_fill)
                                                                    .corner_radius(4.0)
                                                                    .inner_margin(egui::Margin::symmetric(6, 2))
                                                                    .show(ui, |ui| {
                                                                        ui.label(crate::ui_tokens::type_text(
                                                                            "DEVELOPMENT TEST FIXTURE",
                                                                            crate::ui_tokens::TypeRole::Caption,
                                                                            badge_text,
                                                                        ));
                                                                    });
                                                                if index == 0 {
                                                                    let rect = badge.response.rect;
                                                                    crate::studio_log!(
                                                                        "UI_TEST_HOME_FIXTURE_BADGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                                        rect.left(),
                                                                        rect.top(),
                                                                        rect.width(),
                                                                        rect.height(),
                                                                        ui.ctx().pixels_per_point(),
                                                                    );
                                                                }
                                                            }
                                                            ui.add_space(4.0);
                                                            ui.label(crate::ui_tokens::type_text(
                                                                name.to_string(),
                                                                crate::ui_tokens::TypeRole::CardTitle,
                                                                ui.visuals().text_color(),
                                                            ));
                                                            ui.label(crate::ui_tokens::type_text(
                                                                details,
                                                                crate::ui_tokens::TypeRole::Metadata,
                                                                ui.visuals().weak_text_color(),
                                                            ));
                                                            if !available { ui.colored_label(ui.visuals().error_fg_color, "Missing project"); }
                                                        });
                                                    });
                                                    let visible_card = card.response.rect.intersect(ui.clip_rect());
                                                    if self.test_path_dialog
                                                        && screen.width() >= 1800.0
                                                    {
                                                        crate::studio_log!(
                                                            "UI_TEST_HOME_RECENT_CARD_GEOMETRY: {:.1} {:.1} {:.1} {:.1} {:.1}",
                                                            card.response.rect.left(),
                                                            card.response.rect.top(),
                                                            card.response.rect.width(),
                                                            visible_card.height(),
                                                            card.response.rect.height(),
                                                        );
                                                    }
                                                    if available {
                                                        let response = ui.interact(
                                                            card.response.rect,
                                                            egui::Id::new(("recent project", index)),
                                                            egui::Sense::click(),
                                                        );
                                                        let project_label = format!("Open project {}", path.file_name().unwrap_or_default().to_string_lossy());
                                                        response.widget_info(|| egui::WidgetInfo::labeled(
                                                            egui::WidgetType::Button,
                                                            ui.is_enabled(),
                                                            project_label.clone(),
                                                        ));
                                                        if response.clicked() {
                                                            open_recent = Some(path.clone());
                                                        }
                                                    }
                                                    if (index + 1) % columns == 0
                                                        || (!include_open_card && index == visible_recent.len().min(8) - 1)
                                                    { ui.end_row(); }
                                                }
                                                if include_open_card {
                                                    if home_open_project_card(ui, card_width, self.test_path_dialog) {
                                                        open_project_requested = true;
                                                    }
                                                    if (visible_recent.len() + 1) % columns == 0 {
                                                        ui.end_row();
                                                    }
                                                }
                                            });
                                            }
                                        }
                                    });
                                    ui.add_space(24.0);
                                    ui.vertical(|ui| {
                                        ui.set_width(support_section_width);
                                        crate::ui_tokens::section_heading(
                                            ui,
                                            "Continue safely",
                                            None,
                                        );
                                        ui.label("Recovery and unnamed work stay separate from exported artwork.");
                                        if !self.recovery_files.is_empty() {
                                            ui.add_space(8.0);
                                            egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(10.0).inner_margin(12.0).show(ui, |ui| {
                                                ui.label(crate::ui_tokens::type_text(
                                                    "Recoverable work",
                                                    crate::ui_tokens::TypeRole::PanelTitle,
                                                    ui.visuals().text_color(),
                                                ));
                                                if ui.button(format!("Manage {} recovery checkpoints…", self.recovery_files.len())).clicked() {
                                                    self.recovery_files = paint_document::recovery::directory()
                                                        .map(|directory| paint_document::recovery::available(&directory))
                                                        .unwrap_or_default();
                                                    self.recovery_preview = None;
                                                    self.recovery_manager = true;
                                                    self.recovery_manager_from_home = true;
                                                }
                                                for path in self.recovery_files.iter().take(4) {
                                                    let label = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Unsaved document").replace(['_', '-'], " ");
                                                    if ui.button(format!("Recover · {label}")).clicked() { actions.push(Action::Recover(path.clone())); self.welcome = false; }
                                                }
                                            });
                                        } else if ui.button("Recovery manager…").clicked() {
                                            self.recovery_files = paint_document::recovery::directory()
                                                .map(|directory| paint_document::recovery::available(&directory))
                                                .unwrap_or_default();
                                            self.recovery_preview = None;
                                            self.recovery_manager = true;
                                            self.recovery_manager_from_home = true;
                                        }
                                        if !self.drafts.is_empty() {
                                            ui.add_space(10.0);
                                            let page_count = self.drafts.len().div_ceil(crate::drafts::DISPLAY_BATCH_SIZE);
                                            self.drafts_page = self.drafts_page.min(page_count.saturating_sub(1));
                                            let visible_range = crate::drafts::display_range(self.drafts.len(), self.drafts_page);
                                            if self.test_path_dialog && self.test_drafts_page_logged != Some(self.drafts_page) {
                                                crate::studio_log!(
                                                    "UI_TEST_SAVED_DRAFTS_PAGE: page={} pages={} range={}..{} total={}",
                                                    self.drafts_page + 1,
                                                    page_count,
                                                    visible_range.start,
                                                    visible_range.end,
                                                    self.drafts.len()
                                                );
                                                self.test_drafts_page_logged = Some(self.drafts_page);
                                            }
                                            egui::Frame::new().fill(ui.visuals().faint_bg_color).corner_radius(10.0).inner_margin(12.0).show(ui, |ui| {
                                                ui.label(egui::RichText::new("Saved drafts").strong());
                                                for path in self.drafts[visible_range.clone()].iter() {
                                                    ui.horizontal(|ui| {
                                                        if ui.button(crate::drafts::display_name(path)).clicked() { self.picker_from_welcome = true; actions.push(Action::Recent(path.clone())); self.welcome = false; }
                                                        if ui.small_button("Remove…").clicked() { remove_draft = Some(path.clone()); }
                                                    });
                                                }
                                                ui.horizontal(|ui| {
                                                    let first = visible_range.start + 1;
                                                    let last = visible_range.end;
                                                    ui.label(format!("Showing {first}–{last} of {} drafts", self.drafts.len()));
                                                    if page_count > 1 {
                                                        if ui.add_enabled(self.drafts_page > 0, egui::Button::new("Previous")).clicked() {
                                                            self.drafts_page -= 1;
                                                        }
                                                        let next = ui.add_enabled(self.drafts_page + 1 < page_count, egui::Button::new("Next"));
                                                        if self.test_path_dialog {
                                                            let rect = next.rect;
                                                            let scale = ui.ctx().pixels_per_point();
                                                            let marker = [
                                                                (rect.left() * 10.0).round() as i32,
                                                                (rect.top() * 10.0).round() as i32,
                                                                (rect.width() * 10.0).round() as i32,
                                                                (rect.height() * 10.0).round() as i32,
                                                                (scale * 100.0).round() as i32,
                                                            ];
                                                            if self.test_drafts_next_rect_logged != Some(marker) {
                                                                for _ in 0..2 {
                                                                    crate::studio_log!(
                                                                        "UI_TEST_SAVED_DRAFTS_NEXT_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                                                                        rect.left(),
                                                                        rect.top(),
                                                                        rect.width(),
                                                                        rect.height(),
                                                                        scale
                                                                    );
                                                                }
                                                                self.test_drafts_next_rect_logged = Some(marker);
                                                            }
                                                        }
                                                        if self.test_path_dialog {
                                                            let hover_state =
                                                                (self.drafts_page, next.hovered());
                                                            if self.test_drafts_next_hover_logged
                                                                != Some(hover_state)
                                                            {
                                                                crate::studio_log!(
                                                                    "UI_TEST_SAVED_DRAFTS_NEXT_HOVER: page={} hovered={}",
                                                                    self.drafts_page + 1,
                                                                    hover_state.1
                                                                );
                                                                self.test_drafts_next_hover_logged =
                                                                    Some(hover_state);
                                                            }
                                                        }
                                                        if next.clicked() {
                                                            if self.test_path_dialog {
                                                                crate::studio_log!(
                                                                    "UI_TEST_SAVED_DRAFTS_NEXT_CLICKED: from={} to={} pages={} total={}",
                                                                    self.drafts_page + 1,
                                                                    self.drafts_page + 2,
                                                                    page_count,
                                                                    self.drafts.len()
                                                                );
                                                            }
                                                            self.drafts_page += 1;
                                                        }
                                                    }
                                                });
                                            });
                                        }
                                    });
                                    },
                                );
                                ui.add_space(24.0);
                                ui.horizontal(|ui| { ui.add_space(side_pad); ui.small("Ctrl+N New artwork · Ctrl+O Open · Ctrl+Shift+N New layer"); });
                                ui.add_space(22.0);
                                        });
                                    });
                            });
                        });
                });
            if open_project_requested {
                self.picker_from_welcome = true;
                self.picker = Some(FileRequest::OpenProject);
                self.welcome = false;
            }
            if let Some((width, height)) = start_preset {
                self.new_unit = crate::document_setup::DocumentUnit::Pixels;
                self.new_width = f64::from(width);
                self.new_height = f64::from(height);
                self.new_dpi = 300;
                self.new_custom_size_selected = false;
                self.picker_from_welcome = false;
                if !self.test_path_dialog {
                    self.new_name = "Untitled".into();
                }
                self.new_from_welcome = false;
                self.new_dialog = false;
                self.welcome = false;
                actions.push(Action::New);
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_HOME_PRESET_CREATE_REQUESTED: {width} {height}");
                }
            }
            if custom_size_requested {
                self.picker_from_welcome = false;
                self.new_from_welcome = true;
                self.new_dialog = true;
                self.welcome = false;
            }
            if let Some(path) = open_recent {
                self.picker_from_welcome = true;
                actions.push(Action::Recent(path));
                self.welcome = false;
            }
            if let Some(path) = remove_draft {
                self.draft_cleanup = Some(path);
            }
        } else if self.recovery_manager && self.cleanup.is_none() {
            let viewport = ctx.content_rect();
            let limits = crate::studio_layout::recovery_modal_limits(viewport);
            let mut modal_content_rect = egui::Rect::NOTHING;
            egui::Modal::new(egui::Id::new("recovery manager")).show(ctx, |ui| {
                ui.set_max_size(limits.max_size);
                ui.set_width_range(limits.min_width..=limits.max_size.x);
                ui.heading("Artwork recovery manager");
                ui.label("These local checkpoints are separate from saved projects. Recover opens a copy as a new unsaved document.");
                if self.recovery_files.is_empty() {
                    ui.label("No inactive recovery checkpoints are available.");
                } else {
                    egui::ScrollArea::vertical().max_height(limits.list_height).show(ui, |ui| {
                        for (index, path) in self.recovery_files.clone().into_iter().enumerate() {
                            let name = recovery_checkpoint_label(&path, index);
                            let recovery_surface = ui.visuals().faint_bg_color;
                            let recovery_label_color = crate::appearance::readable_text_color(
                                ui.visuals().text_color(),
                                recovery_surface,
                            );
                            if self.test_path_dialog && !self.test_recovery_label_logged {
                                self.test_recovery_label_logged = true;
                                crate::studio_log!("UI_TEST_RECOVERY_LABEL: {name}");
                                if index == 0 {
                                let contrast = crate::appearance::contrast_ratio(
                                    recovery_label_color,
                                    recovery_surface,
                                );
                                crate::studio_log!(
                                    "UI_TEST_RECOVERY_LABEL_CONTRAST: {} {:.2}",
                                    if ui.visuals().dark_mode { "dark" } else { "light" },
                                    contrast,
                                );
                                }
                            }
                            let snapshot_metadata = std::fs::metadata(&path)
                                .ok()
                                .filter(|metadata| metadata.is_file());
                            let journal_path = path.with_extension("rpl.journal");
                            let journal_metadata = std::fs::metadata(&journal_path)
                                .ok()
                                .filter(|metadata| metadata.is_file());
                            let backup_path = path.with_extension("rpl.bak");
                            let backup_metadata = std::fs::metadata(&backup_path)
                                .ok()
                                .filter(|metadata| metadata.is_file());
                            let metadata = snapshot_metadata
                                .as_ref()
                                .or(journal_metadata.as_ref())
                                .or(backup_metadata.as_ref());
                            let can_recover = metadata.is_some();
                            let source_label = recovery_source_label(
                                snapshot_metadata.is_some(),
                                journal_metadata.is_some(),
                                backup_metadata.is_some(),
                            );
                            let bytes = metadata.map(std::fs::Metadata::len);
                            let updated = metadata
                                .and_then(|metadata| metadata.modified().ok())
                                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|duration| recovery_updated_label(duration.as_secs()))
                                .unwrap_or_else(|| "Checkpoint time unavailable".into());
                            let dimensions = storage::peek_dimensions(&path)
                                .or_else(|| {
                                    backup_metadata
                                        .as_ref()
                                        .and_then(|_| storage::peek_dimensions(&backup_path))
                                })
                                .map(|(width, height, dpi)| format!("{width} × {height} px · {dpi} DPI"))
                                .unwrap_or_else(|| {
                                    if journal_metadata.is_some() {
                                        "Dimensions will be checked during recovery".into()
                                    } else {
                                        "Project dimensions unavailable".into()
                                    }
                                });
                            let preview = self.recovery_preview.as_ref()
                                .filter(|(preview_path, _)| preview_path == &path)
                                .and_then(|(_, texture)| texture.clone());
                            let preview_attempted = self.recovery_preview.as_ref()
                                .is_some_and(|(preview_path, _)| preview_path == &path);
                            egui::Frame::new().fill(ui.visuals().faint_bg_color)
                                .corner_radius(8.0).inner_margin(10.0).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if let Some(texture) = preview {
                                            let response = ui.add(
                                                egui::Image::new(&texture)
                                                    .max_size(egui::vec2(120.0, 80.0))
                                                    .alt_text("Artwork recovery preview"),
                                            );
                                            if self.test_path_dialog
                                                && !self.test_recovery_preview_logged
                                            {
                                                self.test_recovery_preview_logged = true;
                                                crate::studio_log!("UI_TEST_RECOVERY_PREVIEW_VISIBLE");
                                                crate::studio_log!(
                                                    "UI_TEST_RECOVERY_PREVIEW_IMAGE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2} {:.1}",
                                                    response.rect.left(),
                                                    response.rect.top(),
                                                    response.rect.width(),
                                                    response.rect.height(),
                                                    ctx.pixels_per_point(),
                                                    ctx.content_rect().min.y,
                                                );
                                            }
                                        } else if preview_attempted {
                                            ui.label("Preview unavailable");
                                        } else {
                                            let response = ui.button("Preview");
                                            if self.test_path_dialog && index == 0 {
                                                crate::studio_log!(
                                                    "UI_TEST_RECOVERY_PREVIEW_TARGET: {:.1} {:.1} {:.1} {:.1} {:.2} {:.1}",
                                                    response.rect.left(),
                                                    response.rect.top(),
                                                    response.rect.width(),
                                                    response.rect.height(),
                                                    ctx.pixels_per_point(),
                                                    ctx.content_rect().min.y,
                                                );
                                            }
                                            if self.test_path_dialog && index == 0 {
                                                if response.hovered()
                                                    && !self.test_recovery_preview_hover_logged
                                                {
                                                    self.test_recovery_preview_hover_logged = true;
                                                    crate::studio_log!("UI_TEST_RECOVERY_PREVIEW_HOVERED");
                                                } else if !response.hovered() {
                                                    self.test_recovery_preview_hover_logged = false;
                                                }
                                            }
                                            if response.clicked() {
                                                let texture =
                                                    crate::recovery_previews::load(&path, ctx);
                                                self.recovery_preview = Some((path.clone(), texture));
                                            }
                                        }
                                        ui.vertical(|ui| {
                                            ui.label(crate::ui_tokens::type_text(
                                                name,
                                                crate::ui_tokens::TypeRole::CardTitle,
                                                recovery_label_color,
                                            ));
                                            let metadata = ui.visuals().weak_text_color();
                                            ui.label(crate::ui_tokens::type_text(
                                                source_label,
                                                crate::ui_tokens::TypeRole::Metadata,
                                                metadata,
                                            ));
                                            ui.label(crate::ui_tokens::type_text(
                                                dimensions,
                                                crate::ui_tokens::TypeRole::Metadata,
                                                metadata,
                                            ));
                                            ui.label(crate::ui_tokens::type_text(
                                                updated,
                                                crate::ui_tokens::TypeRole::Metadata,
                                                metadata,
                                            ));
                                            ui.label(crate::ui_tokens::type_text(
                                                bytes.map(|size| format!("{} KiB", size.div_ceil(1024)))
                                                    .unwrap_or_else(|| "Recovery data unavailable".into()),
                                                crate::ui_tokens::TypeRole::Metadata,
                                                metadata,
                                            ));
                                        });
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.button("Remove…").clicked() {
                                                self.cleanup = Some(path.clone());
                                            }
                                            if ui.add_enabled(can_recover, egui::Button::new("Recover")).clicked() {
                                                actions.push(Action::Recover(path.clone()));
                                                self.recovery_manager = false;
                                                self.welcome = false;
                                            }
                                        });
                                    });
                                });
                            ui.add_space(6.0);
                        }
                    });
                }
                ui.separator();
                if ui.button("Done").clicked() {
                    self.recovery_manager = false;
                    if self.recovery_manager_from_home {
                        self.welcome = true;
                    }
                    self.recovery_manager_from_home = false;
                }
                modal_content_rect = ui.min_rect();
            });
            if self.test_path_dialog {
                let rect = modal_content_rect;
                crate::studio_log!(
                    "UI_TEST_RECOVERY_MODAL_BOUNDS: {:.1} {:.1} {:.1} {:.1} {:.1} {:.1}",
                    rect.left(),
                    rect.top(),
                    rect.right(),
                    rect.bottom(),
                    viewport.width(),
                    viewport.height(),
                );
            }
        } else if let Some(path) = self.cleanup.clone() {
            egui::Modal::new(egui::Id::new("delete recovery checkpoint")).show(ctx, |ui| {
                ui.heading("Delete recovery checkpoint?");
                ui.label(path.to_string_lossy());
                ui.label("Deletes this checkpoint and its backup. First verify an independent saved project. Active sessions and ordinary artwork files are protected.");
                if ui.button("Delete this recovery and backup").clicked() {
                    actions.push(Action::RemoveRecovery(path));
                    self.cleanup = None;
                }
                if ui.button("Cancel").clicked() {
                    self.cleanup = None;
                }
            });
        } else if let Some(path) = self.draft_cleanup.clone() {
            egui::Modal::new(egui::Id::new("delete persistent draft")).show(ctx, |ui| {
                ui.heading("Remove this saved draft?");
                ui.label(crate::drafts::display_name(&path));
                ui.label("This permanently removes the selected draft and its backup. It does not affect other projects or the active document.");
                if ui.button("Remove draft and backup").clicked() {
                    actions.push(Action::RemoveDraft(path));
                    self.draft_cleanup = None;
                }
                if ui.button("Cancel").clicked() {
                    self.draft_cleanup = None;
                }
            });
        } else if self.new_dialog {
            if self.test_path_dialog && !self.test_new_artwork_logged {
                self.test_new_artwork_logged = true;
                crate::studio_log!("UI_TEST_NEW_ARTWORK_VISIBLE");
            }
            egui::Modal::new(egui::Id::new("new document")).show(ctx, |ui| {
                let dialog_width = (ctx.content_rect().width() - 32.0).clamp(280.0, 880.0);
                ui.set_min_width(dialog_width.min(440.0));
                ui.set_max_width(dialog_width);
                let dialog_view_height = ctx.content_rect().height();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .min_scrolled_height((dialog_view_height - 48.0).clamp(180.0, 720.0))
                    .max_height((dialog_view_height - 24.0).max(120.0))
                    .show(ui, |ui| {
                ui.heading("Create a new canvas");
                ui.horizontal(|ui| {
                    ui.label("Document name");
                    let field_width = (ui.available_width() - 120.0).max(120.0);
                    let response = ui.add_sized(
                        [field_width, 38.0],
                        egui::TextEdit::singleline(&mut self.new_name)
                            .hint_text("Untitled"),
                    );
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(
                            egui::WidgetType::TextEdit,
                            true,
                            "Document name",
                        )
                    });
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_NEW_DOCUMENT_NAME_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            response.rect.left(),
                            response.rect.top(),
                            response.rect.width(),
                            response.rect.height(),
                            ctx.pixels_per_point(),
                        );
                    }
                });
                ui.label("Choose a paper format, then fine-tune dimensions and output settings.");
                ui.add_space(6.0);
                let (_, card_width) = document_format_grid(ui.available_width());
                let formats = [
                    ("Portrait", 1800, 2400, 300),
                    ("Landscape", 2400, 1800, 300),
                    ("Square", 2048, 2048, 300),
                    ("A4 Print", 2480, 3508, 300),
                    ("Comic Page", 2550, 3300, 300),
                    ("Full HD", 1920, 1080, 96),
                ];
                let current_width_px = self.new_unit.to_pixels(self.new_width, self.new_dpi);
                let current_height_px = self.new_unit.to_pixels(self.new_height, self.new_dpi);
                let current_matches_preset = formats.iter().any(|(_, width, height, dpi)| {
                    current_width_px == Some(*width)
                        && current_height_px == Some(*height)
                        && self.new_dpi == *dpi
                });
                ui.horizontal_wrapped(|ui| {
                    for (label, width, height, dpi) in formats {
                        let selected = current_width_px == Some(width)
                            && current_height_px == Some(height)
                            && self.new_dpi == dpi
                            && !self.new_custom_size_selected;
                        let (activated, _paper, card_rect) = document_format_card_with_preview(
                            ui,
                            label,
                            width as f32,
                            height as f32,
                            dpi,
                            selected,
                            card_width,
                        );
                        if self.test_path_dialog {
                            log_format_preview_rect(ui, label, _paper);
                            log_format_card_rect(ui, label, card_rect);
                        }
                        if activated {
                            self.new_unit = crate::document_setup::DocumentUnit::Pixels;
                            self.new_width = f64::from(width);
                            self.new_height = f64::from(height);
                            self.new_dpi = dpi;
                            self.new_custom_size_selected = false;
                        }
                    }
                    let custom_width = current_width_px.unwrap_or(1080);
                    let custom_height = current_height_px.unwrap_or(1080);
                    let (activated, _paper, card_rect) = document_format_card_with_preview(
                        ui,
                        "Custom",
                        custom_width as f32,
                        custom_height as f32,
                        self.new_dpi,
                        self.new_custom_size_selected || !current_matches_preset,
                        card_width,
                    );
                    if self.test_path_dialog {
                        log_format_preview_rect(ui, "Custom", _paper);
                        log_format_card_rect(ui, "Custom", card_rect);
                    }
                    if activated {
                        self.new_custom_size_selected = true;
                    }
                });
                let (preview_document_width, preview_document_height) = match (
                    current_width_px,
                    current_height_px,
                ) {
                    (Some(width), Some(height)) => (width as f32, height as f32),
                    _ => (1.0, 1.0),
                };
                let preview_slot_size = egui::vec2(208.0, 138.0);
                let preview_size = fit_paper_to_box(
                    preview_slot_size - egui::vec2(24.0, 24.0),
                    preview_document_width,
                    preview_document_height,
                );
                ui.horizontal_wrapped(|ui| {
                    let (slot, _) = ui.allocate_exact_size(preview_slot_size, egui::Sense::hover());
                    let painter = ui.painter();
                    painter.rect_filled(slot, 8.0, ui.visuals().faint_bg_color);
                    let preview = egui::Rect::from_center_size(slot.center(), preview_size);
                    if self.new_transparent {
                        let cell = 10.0;
                        let colors = [ui.visuals().faint_bg_color, ui.visuals().extreme_bg_color];
                        for y in 0..((preview.height() / cell).ceil() as i32) {
                            for x in 0..((preview.width() / cell).ceil() as i32) {
                                let rect = egui::Rect::from_min_size(
                                    preview.min + egui::vec2(x as f32 * cell, y as f32 * cell),
                                    egui::vec2(cell, cell),
                                ).intersect(preview);
                                painter.rect_filled(rect, 0.0, colors[((x + y) & 1) as usize]);
                            }
                        }
                    } else {
                        painter.rect_filled(
                            preview,
                            4.0,
                            egui::Color32::from_rgb(
                                self.new_background[0],
                                self.new_background[1],
                                self.new_background[2],
                            ),
                        );
                    }
                    painter.rect_stroke(preview, 4.0, ui.visuals().window_stroke, egui::StrokeKind::Inside);
                    painter.rect_stroke(slot, 8.0, ui.visuals().window_stroke, egui::StrokeKind::Inside);
                    ui.vertical(|ui| {
                        let preview_heading = crate::appearance::readable_text_color(
                            ui.visuals().text_color(),
                            ui.visuals().window_fill,
                        );
                        ui.label(crate::ui_tokens::display_text(
                            "Canvas preview",
                            17.0,
                            preview_heading,
                        ));
                        if let (Some(width), Some(height)) = (
                            self.new_unit.to_pixels(self.new_width, self.new_dpi),
                            self.new_unit.to_pixels(self.new_height, self.new_dpi),
                        ) {
                            ui.label(egui::RichText::new(format!("{width} × {height} px")).strong());
                        }
                        ui.add_space(4.0);
                        ui.label(if self.new_transparent {
                            "Transparent background"
                        } else {
                            "Solid color background"
                        });
                        ui.weak(format!("{} DPI · sRGB RGBA8", self.new_dpi));
                    });
                });
                egui::CollapsingHeader::new("Advanced dimensions, presets and resolution")
                    .default_open(false)
                    .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Preset");
                    egui::ComboBox::from_id_salt("new-document-preset")
                        .selected_text("Choose preset…")
                        .show_ui(ui, |ui| {
                            for preset in crate::document_setup::PRESETS {
                                if ui.selectable_label(false, preset.name).clicked() {
                                    self.new_unit = crate::document_setup::DocumentUnit::Pixels;
                                    self.new_width = f64::from(preset.width);
                                    self.new_height = f64::from(preset.height);
                                    self.new_dpi = preset.dpi;
                                    self.new_custom_size_selected = false;
                                }
                            }
                        });
                });
                if !self.recent_document_sizes.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label("Recent size");
                        egui::ComboBox::from_id_salt("recent-document-size")
                            .selected_text("Choose recent dimensions…")
                            .show_ui(ui, |ui| {
                                for size in self.recent_document_sizes.iter().copied() {
                                    let label = format!(
                                        "{} × {} px · {} DPI",
                                        size.width_px, size.height_px, size.dpi
                                    );
                                    if ui.selectable_label(false, label).clicked() {
                                        self.new_unit = crate::document_setup::DocumentUnit::Pixels;
                                        self.new_width = f64::from(size.width_px);
                                        self.new_height = f64::from(size.height_px);
                                        self.new_dpi = size.dpi;
                                        self.new_custom_size_selected = false;
                                    }
                                }
                            });
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("Units");
                    egui::ComboBox::from_id_salt("new-document-units")
                        .selected_text(self.new_unit.label())
                        .show_ui(ui, |ui| {
                            for unit in crate::document_setup::DocumentUnit::ALL {
                                if ui.selectable_label(self.new_unit == unit, unit.label()).clicked() {
                                    let width_px = self.new_unit.to_pixels(self.new_width, self.new_dpi);
                                    let height_px = self.new_unit.to_pixels(self.new_height, self.new_dpi);
                                    self.new_unit = unit;
                                    if let Some(width_px) = width_px {
                                        self.new_width = unit.from_pixels(width_px, self.new_dpi).unwrap_or(self.new_width);
                                    }
                                    if let Some(height_px) = height_px {
                                        self.new_height = unit.from_pixels(height_px, self.new_dpi).unwrap_or(self.new_height);
                                    }
                                }
                            }
                        });
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Width");
                    let width_changed = ui.add(egui::DragValue::new(&mut self.new_width).range(1.0..=100000.0).speed(1.0)).changed();
                    ui.label("Height");
                    let height_changed = ui.add(egui::DragValue::new(&mut self.new_height).range(1.0..=100000.0).speed(1.0)).changed();
                    let swapped = ui.button("Swap").clicked();
                    if swapped { std::mem::swap(&mut self.new_width, &mut self.new_height); }
                    self.new_custom_size_selected |= width_changed || height_changed || swapped;
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Resolution");
                    let dpi_changed = ui.add(egui::DragValue::new(&mut self.new_dpi).range(1..=9600).suffix(" DPI")).changed();
                    self.new_custom_size_selected |= dpi_changed;
                    ui.color_edit_button_srgb(&mut self.new_background);
                    ui.checkbox(&mut self.new_transparent, "Transparent");
                });
                });
                let dimensions = (
                    self.new_unit.to_pixels(self.new_width, self.new_dpi),
                    self.new_unit.to_pixels(self.new_height, self.new_dpi),
                );
                if let (Some(width), Some(height)) = dimensions {
                    ui.label(format!("{} × {} pixels · sparse tiles (up to 128 MiB artwork tile data)", width, height));
                } else {
                    ui.colored_label(egui::Color32::LIGHT_RED, "These settings exceed the current 4096 × 4096 project limit.");
                }
                ui.small("DPI affects print-size conversion; changing it does not add pixel detail. Raster color is sRGB RGBA8.");
                ui.horizontal(|ui| {
                let can_create = dimensions.0.is_some() && dimensions.1.is_some();
                let create_fill = ui.visuals().selection.bg_fill;
                let create_text = crate::appearance::readable_text_color(
                    ui.visuals().text_color(),
                    create_fill,
                );
                let create_button = egui::Button::new(
                    egui::RichText::new("Create document")
                        .strong()
                        .color(create_text),
                )
                .fill(create_fill);
                let create_response = ui.add_enabled(can_create, create_button);
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_NEW_DOCUMENT_CREATE_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        create_response.rect.left(),
                        create_response.rect.top(),
                        create_response.rect.width(),
                        create_response.rect.height(),
                        ctx.pixels_per_point(),
                    );
                }
                if create_response.clicked()
                    || (can_create && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    actions.push(Action::New);
                    self.new_dialog = false;
                    self.welcome = false;
                }
                if ui.button("Cancel").clicked() {
                    self.new_dialog = false;
                    if self.new_from_welcome {
                        self.welcome = true;
                    }
                    self.new_from_welcome = false;
                }
                });
                    });
            });
        } else if self.manual_file_dialog {
            egui::Modal::new(egui::Id::new("test project file path")).show(ctx, |ui| {
                ui.heading("Test workflow file path");
                // Plain Enter works in the new-document form but can be consumed
                // by this focused text field. Read it before the TextEdit handles
                // the event so the headless workflow can reliably submit the path.
                let submit = ui.input(|i| i.key_pressed(egui::Key::Enter));
                let path = ui.add(egui::TextEdit::singleline(&mut self.path).char_limit(4096));
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_FILE_PICKER_PATH_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        path.rect.left(),
                        path.rect.top(),
                        path.rect.width(),
                        path.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button("Continue").clicked() || submit {
                        if let Some(action) = self.manual_file_action.take() {
                            actions.push(action);
                        }
                        self.manual_file_dialog = false;
                        self.manual_file_submit = false;
                    }
                    let cancel = ui.button("Cancel");
                    if self.test_path_dialog {
                        let rect = cancel.rect;
                        crate::studio_log!(
                            "UI_TEST_FILE_PICKER_CANCEL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            rect.left(),
                            rect.top(),
                            rect.width(),
                            rect.height(),
                            ui.ctx().pixels_per_point(),
                        );
                    }
                    if cancel.clicked() {
                        if self.test_path_dialog {
                            crate::studio_log!("UI_TEST_FILE_PICKER_CANCELLED");
                        }
                        self.manual_file_action = None;
                        self.manual_file_dialog = false;
                        self.manual_file_submit = false;
                    }
                });
            });
        } else if self.confirm.is_some() {
            egui::Modal::new(egui::Id::new("preserve unsaved artwork")).show(ctx, |ui| {
                ui.heading("Preserve unsaved artwork");
                ui.label(
                    "Save first, or retain a recovery checkpoint before replacing this document.",
                );
                if ui.button("Keep recovery and continue").clicked() {
                    if self.preserve(session).is_ok() {
                        *approved = true;
                        if let Some(action) = self.confirm.take() {
                            actions.push(action);
                        }
                    } else {
                        self.status =
                            "Recovery unavailable: save current artwork before continuing".into();
                    }
                }
                if ui.button("Cancel").clicked() {
                    self.confirm = None;
                }
            });
        } else if self.close_requested {
            egui::Modal::new(egui::Id::new("close artwork")).show(ctx, |ui| {
                ui.set_max_width(460.0);
                ui.heading("Automatic save did not complete");
                ui.label("Your artwork is still open. Retry the save, choose another project location, or cancel closing.");
                if let Some(error) = &self.close_save_error {
                    ui.add_space(4.0);
                    ui.label("Save details:");
                    ui.add(egui::Label::new(error).wrap());
                    if self.test_path_dialog {
                        crate::studio_log!("UI_TEST_CLOSE_SAVE_ERROR_VISIBLE: {error}");
                    }
                }
                let retry = ui.button("Retry save");
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_CLOSE_SAVE_RETRY_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        retry.rect.left(),
                        retry.rect.top(),
                        retry.rect.width(),
                        retry.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                if retry.clicked() {
                    actions.push(Action::RetryClose);
                }
                let save_as = ui.button("Save As…");
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_CLOSE_SAVE_AS_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        save_as.rect.left(),
                        save_as.rect.top(),
                        save_as.rect.width(),
                        save_as.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                if save_as.clicked() {
                    self.picker = Some(FileRequest::SaveProjectAs);
                }
                let cancel = ui.button("Cancel");
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_CLOSE_SAVE_CANCEL_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        cancel.rect.left(),
                        cancel.rect.top(),
                        cancel.rect.width(),
                        cancel.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                if cancel.clicked() {
                    if self.test_path_dialog {
                        crate::studio_log!("UI_TEST_CLOSE_SAVE_CANCELLED");
                    }
                    self.close_requested = false;
                    self.close_save_error = None;
                }
            });
        }
    }

    fn placed_image_controls(
        &mut self,
        ctx: &egui::Context,
        session: &CanvasSession,
        actions: &mut Vec<Action>,
    ) {
        let Some(placement) = self.placed_image.as_mut() else {
            return;
        };
        let state = session.live().project().state();
        let document = [state.width, state.height];
        let mut open = true;
        let mut operation = None;
        egui::Window::new("Place image")
            .id(egui::Id::new("Place image controls"))
            .order(egui::Order::Foreground)
            .resizable(false)
            .collapsible(false)
            .open(&mut open)
            .default_pos(ctx.content_rect().right_top() - egui::vec2(326.0, -12.0))
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} · {} × {} px",
                    placement.name, placement.width, placement.height
                ));
                ui.small(
                    "Drag the preview on the canvas; the artwork stays untouched until placement.",
                );
                let scale = ui.add(
                    egui::Slider::new(&mut placement.scale, 0.01..=32.0)
                        .logarithmic(true)
                        .text("Scale"),
                );
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_IMAGE_SCALE_SLIDER_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        scale.rect.left(),
                        scale.rect.top(),
                        scale.rect.width(),
                        scale.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                let rotate = ui.add(
                    egui::Slider::new(&mut placement.angle_degrees, -180.0..=180.0).text("Rotate"),
                );
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_IMAGE_ROTATE_SLIDER_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                        rotate.rect.left(),
                        rotate.rect.top(),
                        rotate.rect.width(),
                        rotate.rect.height(),
                        ui.ctx().pixels_per_point()
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .button("Fit")
                        .on_hover_text("Fit inside the document while preserving aspect ratio")
                        .clicked()
                    {
                        operation = Some(0);
                    }
                    if ui
                        .button("Fill")
                        .on_hover_text("Cover the document while preserving aspect ratio")
                        .clicked()
                    {
                        operation = Some(1);
                    }
                    if ui.button("Center").clicked() {
                        operation = Some(2);
                    }
                    if ui.button("Reset").clicked() {
                        operation = Some(3);
                    }
                });
                ui.horizontal(|ui| {
                    let cancel = ui.button("Cancel");
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_IMAGE_CANCEL_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            cancel.rect.left(),
                            cancel.rect.top(),
                            cancel.rect.width(),
                            cancel.rect.height(),
                            ui.ctx().pixels_per_point()
                        );
                    }
                    if cancel.clicked() {
                        operation = Some(4);
                    }
                    let place = ui.button("Place on new layer");
                    if self.test_path_dialog {
                        crate::studio_log!(
                            "UI_TEST_IMAGE_PLACE_BUTTON_RECT: {:.1} {:.1} {:.1} {:.1} {:.2}",
                            place.rect.left(),
                            place.rect.top(),
                            place.rect.width(),
                            place.rect.height(),
                            ui.ctx().pixels_per_point()
                        );
                    }
                    if place.clicked() {
                        operation = Some(5);
                    }
                });
            });
        match operation {
            Some(0) => placement.fit(document),
            Some(1) => placement.fill(document),
            Some(2) => {
                placement.center = [f64::from(document[0]) / 2.0, f64::from(document[1]) / 2.0];
            }
            Some(3) => placement.reset(document),
            Some(4) => actions.push(Action::CancelPlacedImage),
            Some(5) => actions.push(Action::CommitPlacedImage),
            _ => {}
        }
        if !open {
            actions.push(Action::CancelPlacedImage);
        }
    }

    pub fn frame(
        &mut self,
        window: &Window,
        session: &mut CanvasSession,
        size: [u32; 2],
    ) -> egui::FullOutput {
        if session.mode() != crate::interaction::Mode::Live {
            self.touches.clear();
            self.pan_cursor = None;
            self.edit_pointer = None;
            self.edit_mapping = None;
            self.edit_points.clear();
            self.vector_drag_path = None;
            self.vector_drag_node = None;
            self.vector_drag_handle = None;
        }
        if let Some(theme) = window.theme() {
            self.system_dark = theme == winit::window::Theme::Dark;
        }
        let appearance_key = (
            self.appearance_mode,
            self.accent_scheme,
            self.custom_accent_rgb,
            self.system_dark,
            self.high_contrast,
            self.reduced_motion,
            (self.ui_scale * 1000.0).round() as u32,
        );
        if self.appearance_cache != Some(appearance_key) {
            let mut visuals = crate::appearance::visuals(
                self.appearance_mode,
                self.system_dark,
                self.accent_scheme,
                self.custom_accent_rgb,
            );
            if self.high_contrast {
                visuals = crate::appearance::high_contrast(
                    visuals,
                    self.appearance_mode.is_dark(self.system_dark),
                );
            }
            self.context.set_visuals(visuals);
            self.context.set_zoom_factor(self.ui_scale);
            crate::ui_tokens::install_motion_preference(&self.context, self.reduced_motion);
            self.appearance_cache = Some(appearance_key);
        }
        if self.test_path_dialog && !self.test_strong_text_contrast_logged {
            self.test_strong_text_contrast_logged = true;
            let visuals = self.context.style().visuals.clone();
            crate::studio_log!(
                "UI_TEST_STRONG_TEXT_CONTRAST: {} {:.2}",
                if visuals.dark_mode { "dark" } else { "light" },
                crate::appearance::contrast_ratio(visuals.strong_text_color(), visuals.panel_fill,)
            );
        }
        let raw = self.input.take_egui_input(window);
        let ctx = self.context.clone();
        self.palette_rect = None;
        self.canvas_input_exclusions.clear();
        let mut actions = Vec::new();
        if self.test_path_dialog && !self.new_dialog && self.test_reference_centered {
            self.test_reference_centered = false;
            // This is an integration-test-only injection point. It lets the
            // real import and placement path be exercised without opening a
            // native file picker in the headless Linux workflow.
            if let Some(path) = self.test_reference_import.take() {
                actions.push(Action::AddReference(path));
            }
        }
        if let Some((id, target_index)) = self.pending_layer_move.take() {
            actions.push(Action::MoveLayerTo(id, target_index));
        }
        if let Some(id) = self.pending_layer_select.take() {
            actions.push(Action::SelectRasterTarget(id));
        }
        if let Some(path) = self.test_placement_import.take() {
            self.welcome = false;
            actions.push(Action::PlaceFile(path));
        }
        if self.test_path_dialog && self.manual_file_dialog && self.manual_file_submit {
            self.manual_file_submit = false;
            self.manual_file_dialog = false;
            if let Some(action) = self.manual_file_action.take() {
                crate::studio_log!(
                    "TEST_PATH_DIALOG: queued action for deterministic submission path={:?}",
                    self.path
                );
                actions.push(action);
            }
        }
        let mut central = egui::Rect::NOTHING;
        let mut approved = false;
        let mut output = ctx.run(raw, |ctx| {
            self.widgets(ctx, session, &mut actions, &mut central, &mut approved);
            self.paint_symmetry_guides(ctx, central, session, size);
            self.paint_placed_image_preview(ctx, central, session, size);
            self.placed_image_controls(ctx, session, &mut actions);
        });
        // Tool controls are edited inside the UI frame. Capture their latest
        // mode parameters before subsequent native pointer events arrive.
        if let Err(error) = session.live_mut().project_mut().set_symmetry(self.symmetry) {
            self.status = format!("Could not apply drawing symmetry: {error}");
        }
        let selected = session.live().project().state().selected;
        let editing_mask = self.mask_editing_layer == Some(selected);
        let stroke_mode = stroke_mode_for_tool(self.tool, self.color_mix_strength, editing_mask);
        session.live_mut().set_stroke_mode(stroke_mode);

        if let Some(request) = self.picker.take() {
            if self.test_path_dialog && !matches!(request, FileRequest::AddReferences) {
                self.manual_file_action = request.action().or_else(|| {
                    matches!(request, FileRequest::PlaceImage).then_some(Action::Import)
                });
                self.manual_file_dialog = true;
                self.context.request_repaint();
            } else {
                let mut dialog = rfd::FileDialog::new();
                let (title, filter, extensions, saving) = match request {
                    FileRequest::OpenProject => {
                        ("Open project", "BitchPixel project", vec!["rpl"], false)
                    }
                    FileRequest::SaveProjectAs => {
                        ("Save project as", "BitchPixel project", vec!["rpl"], true)
                    }
                    FileRequest::SaveBrush => (
                        "Save brush preset",
                        "BitchPixel brush",
                        vec!["rplbrush"],
                        true,
                    ),
                    FileRequest::LoadBrush => (
                        "Load brush preset",
                        "BitchPixel brush",
                        vec!["rplbrush"],
                        false,
                    ),
                    FileRequest::ExportPng => ("Export PNG", "PNG image", vec!["png"], true),
                    FileRequest::PlaceImage => (
                        "Place image",
                        "Raster image",
                        vec!["png", "jpg", "jpeg"],
                        false,
                    ),
                    FileRequest::ImportOra => {
                        ("Open OpenRaster", "OpenRaster image", vec!["ora"], false)
                    }
                    FileRequest::ExportOra => {
                        ("Export OpenRaster", "OpenRaster image", vec!["ora"], true)
                    }
                    FileRequest::ExportSvg => {
                        ("Export SVG vector paths", "SVG image", vec!["svg"], true)
                    }
                    FileRequest::AddReferences => (
                        "Add reference images",
                        "Reference images",
                        vec!["png", "jpg", "jpeg"],
                        false,
                    ),
                };
                dialog = dialog.set_title(title).add_filter(filter, &extensions);
                if let Some(parent) = PathBuf::from(&self.path)
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    dialog = dialog.set_directory(parent);
                }
                if saving && let Some(name) = PathBuf::from(&self.path).file_name() {
                    dialog = dialog.set_file_name(name.to_string_lossy());
                }
                let selected = if matches!(request, FileRequest::AddReferences) {
                    dialog.pick_files().unwrap_or_default()
                } else if saving {
                    dialog.save_file().into_iter().collect()
                } else {
                    dialog.pick_file().into_iter().collect()
                };
                if selected.is_empty() {
                    self.status = "File selection canceled".into();
                    if self.picker_from_welcome {
                        self.welcome = true;
                    }
                    self.picker_from_welcome = false;
                } else if matches!(request, FileRequest::AddReferences) {
                    actions.extend(selected.into_iter().map(Action::AddReference));
                    self.picker_from_welcome = false;
                } else if let Some(path) = selected.into_iter().next() {
                    if matches!(request, FileRequest::PlaceImage) {
                        actions.push(Action::PlaceFile(path));
                    } else {
                        self.path = path.to_string_lossy().into_owned();
                        if let Some(action) = request.action() {
                            actions.push(action);
                        }
                    }
                }
            }
        }

        let mut reference_imported = 0;
        let mut reference_errors = Vec::new();
        for a in actions {
            if matches!(a, Action::RetryClose) {
                if let Err(error) = self.save_for_close(session) {
                    self.status = format!("Automatic save failed: {error}");
                    self.close_requested = true;
                }
                window.request_redraw();
                continue;
            }
            if let Action::AddReference(path) = a {
                let viewport = ctx.content_rect();
                match add_reference_path(&ctx, &mut self.references, path) {
                    Ok(()) => {
                        let index = self.references.len() - 1;
                        let size = default_reference_size(viewport);
                        let occupied: Vec<_> = self
                            .references
                            .iter()
                            .take(index)
                            .map(|existing| {
                                egui::Rect::from_min_size(
                                    egui::pos2(
                                        existing.layout.position[0],
                                        existing.layout.position[1],
                                    ),
                                    egui::vec2(existing.layout.size[0], existing.layout.size[1]),
                                )
                            })
                            .collect();
                        let position = default_reference_position(
                            viewport,
                            size,
                            self.palette_rect,
                            &occupied,
                        );
                        let reference = &mut self.references[index];
                        reference.layout.position = [position.x, position.y];
                        reference.layout.size = size;
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_REFERENCE_INITIAL_POSITION: {:.1} {:.1} {:.1} {:.1}",
                                position.x,
                                position.y,
                                size[0],
                                size[1]
                            );
                        }
                        reference_imported += 1;
                    }
                    Err(error) => reference_errors.push(error),
                }
                continue;
            }
            if matches!(
                a,
                Action::New
                    | Action::Open
                    | Action::Recover(_)
                    | Action::Recent(_)
                    | Action::ImportOra
            ) && session.live().project().dirty()
                && self.confirm.is_none()
                && !approved
            {
                self.confirm = Some(a);
                continue;
            }
            let opening_from_welcome =
                self.picker_from_welcome && matches!(&a, Action::Open | Action::Recent(_));
            session.mouse(MouseEvent::Interrupted, 0);
            let result = self.execute(a, session);
            if let Err(error) = result {
                if self.test_path_dialog && opening_from_welcome {
                    crate::studio_log!(
                        "UI_TEST_OPEN_PROJECT_FAILED: path={:?} error={error}",
                        self.path
                    );
                }
                self.status = error.to_string();
                if opening_from_welcome {
                    self.welcome = true;
                }
            } else if opening_from_welcome {
                self.picker_from_welcome = false;
            }
            window.request_redraw();
        }
        let brush_color = session.live().project().brush.color;
        if let Some(previous) = self.observed_brush_color
            && previous != brush_color
        {
            if self.test_path_dialog {
                crate::studio_log!(
                    "UI_TEST_COLOR_CURRENT_RGB: {} {} {}",
                    brush_color[0],
                    brush_color[1],
                    brush_color[2]
                );
            }
            crate::workspace::remember_brush_color(&mut self.recent_brush_colors, brush_color);
            if let Err(error) = self.persist_workspace() {
                self.status = format!("Could not save recent brush colors: {error}");
            }
        }
        self.observed_brush_color = Some(brush_color);
        if reference_imported > 0 || !reference_errors.is_empty() {
            let mut status = if reference_imported == 0 {
                "No reference images were added".to_string()
            } else {
                if let Err(error) = self.persist_workspace() {
                    reference_errors.push(format!("layout persistence failed: {error}"));
                }
                format!(
                    "Added {reference_imported} reference image(s); large previews are scaled for the GPU budget"
                )
            };
            if !reference_errors.is_empty() {
                status.push_str(" · ");
                status.push_str(&reference_errors.join(" · "));
            }
            self.status = status;
            // The picker returns after egui has produced this frame's texture
            // delta. Request another frame so newly loaded reference textures
            // are uploaded and the floating image windows become visible.
            window.request_redraw();
        }
        let sf = f64::from(output.pixels_per_point);
        let rect = [
            f64::from(central.min.x) * sf,
            f64::from(central.min.y) * sf,
            (f64::from(central.max.x) * sf).min(size[0] as f64),
            (f64::from(central.max.y) * sf).min(size[1] as f64),
        ];
        let state = session.live().project().state();
        self.mapping =
            CanvasMapping::for_document(size, [state.width as f64, state.height as f64], rect)
                .and_then(|m| m.navigated(self.navigation.zoom, self.navigation.pan))
                .ok();
        self.workspace_center = [(rect[0] + rect[2]) / 2.0, (rect[1] + rect[3]) / 2.0];
        if let Some(m) = self.mapping {
            session.live_mut().set_mapping(m);
            if self.test_path_dialog
                && !self.test_selection_bounds_logged
                && let Some(selection) = session.live().project().state().selection.as_ref()
                && let (Ok(client_top_left), Ok(client_bottom_right)) = (
                    m.document_to_client([selection.bounds()[0], selection.bounds()[1]]),
                    m.document_to_client([selection.bounds()[2], selection.bounds()[3]]),
                )
            {
                let [left, top, right, bottom] = selection.bounds();
                crate::studio_log!(
                    "UI_TEST_SELECTION_BOUNDS: {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} {:.2} {:.2}",
                    left,
                    top,
                    right,
                    bottom,
                    client_top_left[0],
                    client_top_left[1],
                    client_bottom_right[0],
                    client_bottom_right[1]
                );
                self.test_selection_bounds_logged = true;
            }
            if self.test_path_dialog {
                let document = m.document_size();
                if let (Ok(top_left), Ok(bottom_right)) = (
                    m.document_to_client([0.0, 0.0]),
                    m.document_to_client(document),
                ) {
                    crate::studio_log!(
                        "UI_TEST_SYMMETRY_CANVAS: {:.2} {:.2} {:.2} {:.2} {:.2} {:.2}",
                        top_left[0],
                        top_left[1],
                        bottom_right[0],
                        bottom_right[1],
                        document[0],
                        document[1]
                    );
                }
            }
        }
        if session.mode() == crate::interaction::Mode::Live
            && let Some(mapping) = self.mapping
        {
            if self.tool == EditTool::VectorPath {
                let selected_path = self.selected_vector_path.and_then(|path_id| {
                    session
                        .live()
                        .project()
                        .state()
                        .layers
                        .iter()
                        .find_map(|layer| {
                            layer
                                .vector_paths
                                .iter()
                                .find(|path| path.id == path_id)
                                .cloned()
                        })
                });
                let vector_points =
                    if let Some((path_id, anchor_index, handle)) = self.vector_drag_handle {
                        selected_path
                            .as_ref()
                            .filter(|path| path.id == path_id)
                            .and_then(|path| {
                                let mut preview = path.clone();
                                preview
                                    .move_control_handle(anchor_index, handle, self.edit_points[1])
                                    .ok()?;
                                Some(paint_document::vector::flattened_points(&preview))
                            })
                            .unwrap_or_default()
                    } else if let Some((path_id, anchor_index)) = self.vector_drag_node {
                        selected_path
                            .as_ref()
                            .filter(|path| path.id == path_id)
                            .and_then(|path| {
                                let mut preview = path.clone();
                                preview
                                    .move_anchor(anchor_index, self.edit_points[1])
                                    .ok()?;
                                Some(paint_document::vector::flattened_points(&preview))
                            })
                            .unwrap_or_default()
                    } else if let Some(path_id) = self.vector_drag_path {
                        let delta = [
                            self.edit_points[1][0] - self.edit_points[0][0],
                            self.edit_points[1][1] - self.edit_points[0][1],
                        ];
                        selected_path
                            .as_ref()
                            .filter(|path| path.id == path_id)
                            .map(paint_document::vector::flattened_points)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|point| [point[0] + delta[0], point[1] + delta[1]])
                            .collect::<Vec<_>>()
                    } else if self.edit_pointer.is_some() {
                        self.edit_points.clone()
                    } else if let Some(path_id) = self.selected_vector_path {
                        session
                            .live()
                            .project()
                            .state()
                            .layers
                            .iter()
                            .find_map(|layer| {
                                layer
                                    .vector_paths
                                    .iter()
                                    .find(|path| path.id == path_id)
                                    .map(paint_document::vector::flattened_points)
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                let points: Vec<_> = vector_points
                    .into_iter()
                    .filter_map(|point| mapping.to_clip(point).ok())
                    .map(|point| {
                        egui::pos2(
                            (point[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                            (1.0 - point[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                        )
                    })
                    .collect();
                if points.len() >= 2 {
                    for (width, color) in [
                        (4.0, egui::Color32::from_black_alpha(220)),
                        (1.8, egui::Color32::from_rgb(205, 128, 255)),
                    ] {
                        output.shapes.push(egui::epaint::ClippedShape {
                            clip_rect: central,
                            shape: egui::Shape::line(
                                points.clone(),
                                egui::Stroke::new(width, color),
                            ),
                        });
                    }
                }
                if let Some((path_id, selected_index, _)) = self.vector_node_editor
                    && let Some(path) = selected_path.as_ref().filter(|path| path.id == path_id)
                {
                    let mut preview = path.clone();
                    let preview_path = if let Some((_, anchor_index, handle)) =
                        self.vector_drag_handle.filter(|(id, _, _)| *id == path_id)
                    {
                        preview
                            .move_control_handle(
                                anchor_index,
                                handle,
                                self.edit_points.get(1).copied().unwrap_or(path.start),
                            )
                            .is_ok()
                    } else {
                        self.vector_drag_node.is_some_and(|(id, _)| id == path_id)
                            && preview
                                .move_anchor(
                                    selected_index,
                                    self.edit_points.get(1).copied().unwrap_or(path.start),
                                )
                                .is_ok()
                    };
                    let preview = if preview_path { &preview } else { path };
                    if let Some(anchor) = preview.anchor_points().get(selected_index).copied()
                        && let Ok(anchor_clip) = mapping.to_clip(anchor)
                    {
                        let anchor_screen = egui::pos2(
                            (anchor_clip[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                            (1.0 - anchor_clip[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                        );
                        for handle in [VectorHandle::Incoming, VectorHandle::Outgoing] {
                            let Some(point) = preview.control_handle(selected_index, handle) else {
                                continue;
                            };
                            let Ok(clip) = mapping.to_clip(point) else {
                                continue;
                            };
                            let center = egui::pos2(
                                (clip[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                                (1.0 - clip[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                            );
                            let selected = self.vector_handle_editor
                                == Some((path_id, selected_index, handle));
                            let active_drag =
                                self.vector_drag_handle == Some((path_id, selected_index, handle));
                            let color = if selected || active_drag {
                                egui::Color32::from_rgb(255, 190, 96)
                            } else {
                                egui::Color32::from_rgb(94, 220, 205)
                            };
                            output.shapes.push(egui::epaint::ClippedShape {
                                clip_rect: central,
                                shape: egui::Shape::line_segment(
                                    [anchor_screen, center],
                                    egui::Stroke::new(1.5, color),
                                ),
                            });
                            output.shapes.push(egui::epaint::ClippedShape {
                                clip_rect: central,
                                shape: egui::Shape::circle_filled(center, 5.5, color),
                            });
                            output.shapes.push(egui::epaint::ClippedShape {
                                clip_rect: central,
                                shape: egui::Shape::circle_stroke(
                                    center,
                                    5.5,
                                    egui::Stroke::new(1.2, egui::Color32::from_rgb(28, 20, 44)),
                                ),
                            });
                            if self.test_path_dialog {
                                crate::studio_log!(
                                    "UI_TEST_VECTOR_CONTROL_HANDLE: {path_id} {selected_index} {handle:?} {:.2} {:.2} {:.2}",
                                    center.x,
                                    center.y,
                                    output.pixels_per_point
                                );
                            }
                        }
                    }
                    for (index, anchor) in preview.anchor_points().into_iter().enumerate() {
                        let Some(clip) = mapping.to_clip(anchor).ok() else {
                            continue;
                        };
                        let center = egui::pos2(
                            (clip[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                            (1.0 - clip[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                        );
                        let radius = 7.0;
                        output.shapes.push(egui::epaint::ClippedShape {
                            clip_rect: central,
                            shape: egui::Shape::circle_filled(
                                center,
                                radius,
                                if index == selected_index {
                                    egui::Color32::from_rgb(255, 190, 96)
                                } else {
                                    egui::Color32::from_rgb(202, 128, 255)
                                },
                            ),
                        });
                        output.shapes.push(egui::epaint::ClippedShape {
                            clip_rect: central,
                            shape: egui::Shape::circle_stroke(
                                center,
                                radius,
                                egui::Stroke::new(1.5, egui::Color32::from_rgb(28, 20, 44)),
                            ),
                        });
                        if index == selected_index
                            && self.test_path_dialog
                            && !self.test_vector_node_rect_logged
                        {
                            self.test_vector_node_rect_logged = true;
                            crate::studio_log!(
                                "UI_TEST_VECTOR_NODE_HANDLE: {path_id} {index} {:.2} {:.2} {:.2}",
                                center.x,
                                center.y,
                                output.pixels_per_point
                            );
                        }
                    }
                }
            } else if self.edit_pointer.is_some()
                && self.tool == EditTool::QuickShape
                && self.edit_points.len() >= 2
            {
                let points: Vec<_> = self
                    .edit_points
                    .iter()
                    .filter_map(|point| mapping.to_clip(*point).ok())
                    .map(|point| {
                        egui::pos2(
                            (point[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                            (1.0 - point[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                        )
                    })
                    .collect();
                if points.len() >= 2 {
                    output.shapes.push(egui::epaint::ClippedShape {
                        clip_rect: central,
                        shape: egui::Shape::line(
                            points,
                            egui::Stroke::new(2.0, egui::Color32::from_rgb(194, 125, 255)),
                        ),
                    });
                }
            } else {
                let shape_tool = matches!(
                    self.tool,
                    EditTool::ShapeLine | EditTool::ShapeRectangle | EditTool::ShapeEllipse
                );
                if self.edit_pointer.is_some() && shape_tool && self.edit_points.len() == 2 {
                    let from = self.edit_points[0];
                    let to = self.edit_points[1];
                    let shape_kind = match self.tool {
                        EditTool::ShapeLine => ShapeKind::Line,
                        EditTool::ShapeRectangle => ShapeKind::Rectangle,
                        EditTool::ShapeEllipse => ShapeKind::Ellipse,
                        _ => unreachable!("shape tool checked"),
                    };
                    let [left, top, right, bottom] = [
                        from[0].min(to[0]),
                        from[1].min(to[1]),
                        from[0].max(to[0]),
                        from[1].max(to[1]),
                    ];
                    let document_points: Vec<_> = match shape_kind {
                        ShapeKind::Line => vec![from, to],
                        ShapeKind::Rectangle => {
                            vec![[left, top], [right, top], [right, bottom], [left, bottom]]
                        }
                        ShapeKind::Ellipse => (0..64)
                            .map(|index| {
                                let angle = index as f64 * std::f64::consts::TAU / 64.0;
                                [
                                    (left + right) / 2.0 + angle.cos() * (right - left) / 2.0,
                                    (top + bottom) / 2.0 + angle.sin() * (bottom - top) / 2.0,
                                ]
                            })
                            .collect(),
                    };
                    let points: Vec<_> = document_points
                        .into_iter()
                        .filter_map(|point| mapping.to_clip(point).ok())
                        .map(|point| {
                            egui::pos2(
                                (point[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                                (1.0 - point[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                            )
                        })
                        .collect();
                    if self.shape_filled && shape_kind != ShapeKind::Line {
                        output.shapes.push(egui::epaint::ClippedShape {
                            clip_rect: central,
                            shape: egui::Shape::convex_polygon(
                                points.clone(),
                                egui::Color32::from_rgba_unmultiplied(168, 93, 255, 72),
                                egui::Stroke::NONE,
                            ),
                        });
                    }
                    if points.len() >= 2 {
                        let outline = |color, width| {
                            if shape_kind == ShapeKind::Line {
                                egui::Shape::line(points.clone(), egui::Stroke::new(width, color))
                            } else {
                                egui::Shape::closed_line(
                                    points.clone(),
                                    egui::Stroke::new(width, color),
                                )
                            }
                        };
                        for (width, color) in
                            [(4.0, egui::Color32::BLACK), (1.5, egui::Color32::WHITE)]
                        {
                            output.shapes.push(egui::epaint::ClippedShape {
                                clip_rect: central,
                                shape: outline(color, width),
                            });
                        }
                        if self.test_path_dialog {
                            let bounds =
                                points
                                    .iter()
                                    .fold(egui::Rect::NOTHING, |mut bounds, point| {
                                        bounds.extend_with(*point);
                                        bounds
                                    });
                            let current =
                                [bounds.left(), bounds.top(), bounds.right(), bounds.bottom()];
                            let changed =
                                self.test_shape_preview_bounds_logged
                                    .is_none_or(|previous| {
                                        current.iter().zip(previous).any(|(current, previous)| {
                                            (current - previous).abs() > 1.0
                                        })
                                    });
                            if changed {
                                self.test_shape_preview_bounds_logged = Some(current);
                                crate::studio_log!(
                                    "UI_TEST_SHAPE_PREVIEW_BOUNDS: {:.2} {:.2} {:.2} {:.2} {:.2}",
                                    current[0],
                                    current[1],
                                    current[2],
                                    current[3],
                                    output.pixels_per_point,
                                );
                            }
                        }
                    }
                } else {
                    let (selection, preview_outline) = if let Some(drag) = &self.selection_transform
                    {
                        (
                            Some(drag.selection.clone()),
                            Some(transform_selection_outline(&drag.selection, drag.transform)),
                        )
                    } else if self.edit_pointer.is_some() {
                        let kind = match self.tool {
                            EditTool::Ellipse => SelectionKind::Ellipse,
                            EditTool::Lasso => SelectionKind::Lasso,
                            _ => SelectionKind::Rectangle,
                        };
                        (Selection::new(kind, self.edit_points.clone()).ok(), None)
                    } else {
                        (session.live().project().state().selection.clone(), None)
                    };
                    if let Some(selection) = selection {
                        let to_screen = |p: [f64; 2]| {
                            mapping.to_clip(p).ok().map(|p| {
                                egui::pos2(
                                    (p[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                                    (1.0 - p[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                                )
                            })
                        };
                        let points =
                            preview_outline.unwrap_or_else(|| selection_outline_points(&selection));
                        let points: Vec<_> = points.into_iter().filter_map(to_screen).collect();
                        for (width, color) in
                            [(3.0, egui::Color32::BLACK), (1.0, egui::Color32::WHITE)]
                        {
                            output.shapes.push(egui::epaint::ClippedShape {
                                clip_rect: central,
                                shape: egui::Shape::closed_line(
                                    points.clone(),
                                    egui::Stroke::new(width, color),
                                ),
                            });
                        }

                        let show_handles = self.selection_transform.is_none()
                            && self.edit_pointer.is_none()
                            && matches!(
                                self.tool,
                                EditTool::Rectangle | EditTool::Ellipse | EditTool::Lasso
                            );
                        if show_handles
                            && let Some([[scale_x, scale_y], [rotate_x, rotate_y]]) =
                                selection_transform_handles(
                                    mapping,
                                    &selection,
                                    output.pixels_per_point,
                                )
                            && let Some(top_center) = to_screen([
                                (selection.bounds()[0] + selection.bounds()[2]) / 2.0,
                                selection.bounds()[1],
                            ])
                        {
                            let scale_point = egui::pos2(
                                scale_x as f32 / output.pixels_per_point,
                                scale_y as f32 / output.pixels_per_point,
                            );
                            let rotate_point = egui::pos2(
                                rotate_x as f32 / output.pixels_per_point,
                                rotate_y as f32 / output.pixels_per_point,
                            );
                            for shape in [
                                egui::Shape::line_segment(
                                    [top_center, rotate_point],
                                    egui::Stroke::new(1.5, egui::Color32::from_rgb(179, 87, 255)),
                                ),
                                egui::Shape::rect_filled(
                                    egui::Rect::from_center_size(
                                        scale_point,
                                        egui::vec2(12.0, 12.0),
                                    ),
                                    2.0,
                                    egui::Color32::from_rgb(179, 87, 255),
                                ),
                                egui::Shape::rect_stroke(
                                    egui::Rect::from_center_size(
                                        scale_point,
                                        egui::vec2(12.0, 12.0),
                                    ),
                                    2.0,
                                    egui::Stroke::new(1.5, egui::Color32::WHITE),
                                    egui::StrokeKind::Inside,
                                ),
                                egui::Shape::circle_filled(
                                    rotate_point,
                                    6.0,
                                    egui::Color32::from_rgb(179, 87, 255),
                                ),
                                egui::Shape::circle_stroke(
                                    rotate_point,
                                    6.0,
                                    egui::Stroke::new(1.5, egui::Color32::WHITE),
                                ),
                            ] {
                                output.shapes.push(egui::epaint::ClippedShape {
                                    clip_rect: central,
                                    shape,
                                });
                            }
                            if self.test_path_dialog && !self.test_selection_handles_logged {
                                self.test_selection_handles_logged = true;
                                crate::studio_log!(
                                    "UI_TEST_SELECTION_TRANSFORM_HANDLES: {:.2} {:.2} {:.2} {:.2} {:.2}",
                                    scale_x,
                                    scale_y,
                                    rotate_x,
                                    rotate_y,
                                    output.pixels_per_point,
                                );
                            }
                        }
                    }
                }
            }
        }
        if matches!(
            self.tool,
            EditTool::Brush | EditTool::Smudge | EditTool::ColorMix
        ) && session.mode() == crate::interaction::Mode::Live
            && let Some(pen) = session.live().last_pen()
            && pen.phase != paint_input::Phase::Cancel
            && pen.in_range
            && !self.reference_under_client(pen.position_px)
            && let Some(mapping) = self.mapping.filter(|m| m.contains_client(pen.position_px))
        {
            let point = mapping
                .routing_viewport()
                .to_document(pen.position_px)
                .expect("valid mapped hover")
                .0;
            if let (Ok(center), Ok(edge)) = (
                mapping.to_clip(point),
                mapping.to_clip([
                    point[0] + session.live().project().brush.size / 2.0,
                    point[1],
                ]),
            ) {
                let center = egui::pos2(
                    (center[0] + 1.0) * size[0] as f32 / 2.0 / output.pixels_per_point,
                    (1.0 - center[1]) * size[1] as f32 / 2.0 / output.pixels_per_point,
                );
                let radius = ((edge[0] - mapping.to_clip(point).expect("validated point")[0])
                    * size[0] as f32
                    / 2.0
                    / output.pixels_per_point)
                    .abs();
                for (width, color) in [(3.0, egui::Color32::BLACK), (1.0, egui::Color32::WHITE)] {
                    output.shapes.push(egui::epaint::ClippedShape {
                        clip_rect: central,
                        shape: egui::Shape::circle_stroke(
                            center,
                            radius,
                            egui::Stroke::new(width, color),
                        ),
                    });
                }
            }
        }
        session.live_mut().project_mut().sync_brush_settings();
        let now = Instant::now();
        let project = session.live().project();
        self.autosave_schedule
            .observe(project.revision, project.dirty(), now);
        if let Some(recovery) = &self.recovery {
            for result in recovery.poll() {
                self.recovery_saving = false;
                match result {
                    Ok(()) => {
                        crate::studio_log!(
                            "RECOVERY_CHECKPOINT_COMPLETE: revision={}",
                            self.last_submitted
                        );
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_RECOVERY_COMPLETE: {}",
                                self.last_submitted
                            );
                        }
                        self.status = "Recovery checkpoint complete".into();
                    }
                    Err(e) => {
                        crate::studio_log!(
                            "RECOVERY_CHECKPOINT_FAILED: revision={} {e}",
                            self.last_submitted
                        );
                        if self.test_path_dialog {
                            crate::studio_log!(
                                "UI_TEST_RECOVERY_FAILED: {} {e}",
                                self.last_submitted
                            );
                        }
                        self.last_submitted = u64::MAX;
                        self.autosave_schedule.retry_later(now);
                        self.status = format!("RECOVERY FAILED: {e}; will retry shortly")
                    }
                }
            }
            let project = session.live().project();
            if project.dirty()
                && self.last_submitted != project.revision
                && !session.live().active()
                && self.autosave_schedule.ready(now)
            {
                if recovery.submit(project.state().clone()) {
                    self.last_submitted = project.revision;
                    self.autosave_schedule.submitted();
                    self.recovery_saving = true;
                    if self.test_path_dialog {
                        crate::studio_log!("UI_TEST_RECOVERY_SUBMITTED: {}", self.last_submitted);
                    }
                } else {
                    self.autosave_schedule.retry_later(now);
                }
            }
        }
        let vector_node_editor_state = self.selected_vector_path.map(|path_id| {
            (
                path_id,
                self.vector_node_editor
                    .is_some_and(|(editor_path, _, _)| editor_path == path_id),
            )
        });
        if self.test_path_dialog && vector_node_editor_state != self.test_vector_node_editor_state {
            if let Some((path_id, editing)) = vector_node_editor_state {
                crate::studio_log!("UI_TEST_VECTOR_NODE_EDITOR_STATE: {path_id} {editing}");
            }
            self.test_vector_node_editor_state = vector_node_editor_state;
        }
        self.input
            .handle_platform_output(window, output.platform_output.clone());
        output
    }

    /// Theme surface for the viewport while Home is active. The GPU shell
    /// clears to this color before egui controls so empty space stays cohesive.
    pub fn home_surface_color(&self) -> Option<egui::Color32> {
        self.welcome
            .then(|| self.context.style().visuals.panel_fill)
    }

    fn paint_symmetry_guides(
        &self,
        ctx: &egui::Context,
        central: egui::Rect,
        session: &CanvasSession,
        size: [u32; 2],
    ) {
        if session.mode() != crate::interaction::Mode::Live
            || central.is_negative()
            || self.symmetry.mode == paint_document::SymmetryMode::Off
        {
            return;
        }
        let state = session.live().project().state();
        let scale = f64::from(ctx.pixels_per_point());
        let rect = [
            f64::from(central.min.x) * scale,
            f64::from(central.min.y) * scale,
            (f64::from(central.max.x) * scale).min(f64::from(size[0])),
            (f64::from(central.max.y) * scale).min(f64::from(size[1])),
        ];
        let Some(mapping) = CanvasMapping::for_document(
            size,
            [f64::from(state.width), f64::from(state.height)],
            rect,
        )
        .ok()
        .and_then(|mapping| {
            mapping
                .navigated(self.navigation.zoom, self.navigation.pan)
                .ok()
        }) else {
            return;
        };
        let to_screen = |document: [f64; 2]| {
            mapping.to_clip(document).ok().map(|point| {
                egui::pos2(
                    (point[0] + 1.0) * size[0] as f32 / 2.0 / scale as f32,
                    (1.0 - point[1]) * size[1] as f32 / 2.0 / scale as f32,
                )
            })
        };
        let guides = self.symmetry.guide_lines(state.width, state.height);
        let painter = ctx
            .layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::new("drawing symmetry guides"),
            ))
            .with_clip_rect(central);
        let color = egui::Color32::from_rgba_unmultiplied(209, 137, 255, 165);
        for [[start_x, start_y], [end_x, end_y]] in &guides {
            if let (Some(start), Some(end)) =
                (to_screen([*start_x, *start_y]), to_screen([*end_x, *end_y]))
            {
                painter.line_segment([start, end], egui::Stroke::new(1.0, color));
            }
        }
        if let Some(origin) = to_screen([
            self.symmetry.center[0] * f64::from(state.width),
            self.symmetry.center[1] * f64::from(state.height),
        ]) {
            painter.circle_filled(origin, 3.0, egui::Color32::from_rgb(223, 160, 255));
            painter.circle_stroke(origin, 5.5, egui::Stroke::new(1.0, color));
        }
        if self.test_path_dialog {
            crate::studio_log!(
                "UI_TEST_SYMMETRY_GUIDES: {:?} {} {:.3} {:.3}",
                self.symmetry.mode,
                guides.len(),
                self.symmetry.center[0],
                self.symmetry.center[1]
            );
        }
    }

    fn paint_placed_image_preview(
        &self,
        ctx: &egui::Context,
        central: egui::Rect,
        session: &CanvasSession,
        size: [u32; 2],
    ) {
        if session.mode() != crate::interaction::Mode::Live || central.is_negative() {
            return;
        }
        let Some(placement) = &self.placed_image else {
            return;
        };
        let scale = f64::from(ctx.pixels_per_point());
        let rect = [
            f64::from(central.min.x) * scale,
            f64::from(central.min.y) * scale,
            (f64::from(central.max.x) * scale).min(f64::from(size[0])),
            (f64::from(central.max.y) * scale).min(f64::from(size[1])),
        ];
        let state = session.live().project().state();
        let Some(mapping) = CanvasMapping::for_document(
            size,
            [f64::from(state.width), f64::from(state.height)],
            rect,
        )
        .ok()
        .and_then(|mapping| {
            mapping
                .navigated(self.navigation.zoom, self.navigation.pan)
                .ok()
        }) else {
            return;
        };
        let points: Vec<_> = placement
            .corners()
            .into_iter()
            .filter_map(|point| mapping.to_clip(point).ok())
            .map(|point| {
                egui::pos2(
                    (point[0] + 1.0) * size[0] as f32 / 2.0 / scale as f32,
                    (1.0 - point[1]) * size[1] as f32 / 2.0 / scale as f32,
                )
            })
            .collect();
        if points.len() != 4 {
            return;
        }
        let mut mesh = egui::Mesh::with_texture(placement.texture.id());
        for (point, uv) in points.iter().zip([
            egui::pos2(0.0, 0.0),
            egui::pos2(1.0, 0.0),
            egui::pos2(1.0, 1.0),
            egui::pos2(0.0, 1.0),
        ]) {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: *point,
                uv,
                color: egui::Color32::WHITE,
            });
        }
        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
        let painter = ctx
            .layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::new("image placement preview"),
            ))
            .with_clip_rect(central);
        painter.add(egui::Shape::mesh(mesh));
        painter.add(egui::Shape::closed_line(
            points.clone(),
            egui::Stroke::new(1.5, egui::Color32::from_rgb(205, 113, 255)),
        ));

        if self.test_path_dialog {
            crate::studio_log!(
                "UI_TEST_IMAGE_PLACEMENT_PREVIEW: {} {} {:.3} {:.2} {:.1} {:.1}",
                placement.width,
                placement.height,
                placement.scale,
                placement.angle_degrees,
                placement.center[0],
                placement.center[1]
            );
            let min_x = points
                .iter()
                .map(|point| point.x)
                .fold(f32::INFINITY, f32::min);
            let min_y = points
                .iter()
                .map(|point| point.y)
                .fold(f32::INFINITY, f32::min);
            let max_x = points
                .iter()
                .map(|point| point.x)
                .fold(f32::NEG_INFINITY, f32::max);
            let max_y = points
                .iter()
                .map(|point| point.y)
                .fold(f32::NEG_INFINITY, f32::max);
            crate::studio_log!(
                "UI_TEST_IMAGE_PREVIEW_BOUNDS: {:.1} {:.1} {:.1} {:.1} {:.2}",
                min_x,
                min_y,
                max_x - min_x,
                max_y - min_y,
                ctx.pixels_per_point()
            );
        }
    }

    fn load_placed_image(
        &mut self,
        path: &std::path::Path,
        project: &Engine,
    ) -> Result<(), Failure> {
        let document = [project.state().width, project.state().height];
        self.placed_image = Some(PendingImagePlacement::load(&self.context, path, document)?);
        self.placement_drag = None;
        self.status = "Image ready to place · drag it on the canvas or adjust its transform".into();
        if self.test_path_dialog {
            let placement = self.placed_image.as_ref().expect("placement loaded");
            crate::studio_log!(
                "UI_TEST_IMAGE_PLACEMENT_LOADED: {} {} {}",
                placement.width,
                placement.height,
                placement.name
            );
        }
        Ok(())
    }

    fn reset_document_edit_state(&mut self) {
        // The anchor-control popup is a persistent editor, not a one-shot
        // menu. Close it when replacing the underlying document so a reused
        // vector ID cannot inherit another file's popup/focus state.
        egui::Popup::close_all(&self.context);
        self.edit_pointer = None;
        self.edit_mapping = None;
        self.edit_points.clear();
        self.vector_drag_path = None;
        self.vector_drag_node = None;
        self.vector_drag_handle = None;
        self.mask_editing_layer = None;
        self.mask_target_layer = None;
        self.selected_vector_path = None;
        self.vector_node_editor = None;
        self.vector_handle_editor = None;
        self.pending_vector_style = None;
    }

    fn execute(&mut self, a: Action, session: &mut CanvasSession) -> Result<(), Failure> {
        self.symmetry_origin_armed = false;
        self.symmetry_origin_pointer = None;
        self.selection_transform = None;
        self.test_selection_handles_logged = false;
        let project = session.live_mut().project_mut();
        match a {
            Action::ImportOra => {
                self.placed_image = None;
                self.placement_drag = None;
                self.mask_editing_layer = None;
                self.mask_target_layer = None;
                let state = paint_document::openraster::load(std::path::Path::new(&self.path))?;
                let next = Recovery::start(&paint_document::recovery::directory()?)?;
                self.reset_document_edit_state();
                self.invalidate_document_thumbnail_cache();
                *project = Engine::from_state(state)?;
                project.revision = 1;
                self.recovery = Some(next);
                self.store = None;
                self.path = "imported-artwork.rpl".into();
                self.last_submitted = u64::MAX;
                self.status="OpenRaster imported. Save As .rpl to retain native editing. Layer locks/presets/history are not in ORA; resolution rounds to integer DPI".into();
            }
            Action::ExportOra => {
                let started = std::time::Instant::now();
                let masks_flattened = project
                    .state()
                    .layers
                    .iter()
                    .any(|layer| layer.mask.as_ref().is_some_and(|mask| mask.enabled));
                let vectors_flattened = project
                    .state()
                    .layers
                    .iter()
                    .any(|layer| !layer.vector_paths.is_empty());
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_OPENRASTER_MASKS_FLATTENED: {masks_flattened}");
                    crate::studio_log!("UI_TEST_OPENRASTER_VECTORS_FLATTENED: {vectors_flattened}");
                }
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_OPENRASTER_EXPORT_STARTED: true");
                }
                if let Err(error) =
                    paint_document::openraster::export(std::path::Path::new(&self.path), project)
                {
                    if self.test_path_dialog {
                        crate::studio_log!("UI_TEST_OPENRASTER_EXPORT_FAILED: {error}");
                    }
                    return Err(error.into());
                }
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_OPENRASTER_EXPORT_COMPLETED: {:.3}",
                        started.elapsed().as_secs_f64()
                    );
                }
                self.status = if masks_flattened && vectors_flattened {
                    "OpenRaster exported: masks and editable vector paths were flattened into layer pixels; the .rpl source retains editing. Locks, presets and history are omitted".into()
                } else if vectors_flattened {
                    "OpenRaster exported: editable vector paths were flattened into layer pixels; the .rpl source retains paths. Locks, presets and history are omitted".into()
                } else if masks_flattened {
                    "OpenRaster exported: layer masks were flattened into layer pixels; the .rpl source keeps editable masks. Locks, presets and history are omitted".into()
                } else {
                    "OpenRaster exported: raster layers retained; background becomes a layer. Locks, presets and history are omitted".into()
                };
            }
            Action::ExportSvg => {
                let report =
                    paint_document::svg::export(std::path::Path::new(&self.path), project.state())?;
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_SVG_EXPORT: paths={} raster_omitted={} masks_omitted={} blend_omitted={} background_omitted={}",
                        report.vector_paths,
                        report.raster_layers_omitted,
                        report.masked_layers_omitted,
                        report.non_normal_blend_layers_omitted,
                        report.background_omitted
                    );
                }
                self.status = if report.has_omissions() {
                    let mut omitted = Vec::new();
                    if report.background_omitted {
                        omitted.push("background color");
                    }
                    if report.raster_layers_omitted != 0 {
                        omitted.push("raster pixels");
                    }
                    if report.masked_layers_omitted != 0 {
                        omitted.push("layer masks");
                    }
                    if report.non_normal_blend_layers_omitted != 0 {
                        omitted.push("non-Normal blend behavior");
                    }
                    format!(
                        "SVG exported with {} editable paths. Omitted from SVG: {}. Use PNG for a complete image",
                        report.vector_paths,
                        omitted.join(", ")
                    )
                } else if report.vector_paths == 0 {
                    "SVG exported with no visible vector paths; raster artwork is available through PNG export".into()
                } else {
                    format!(
                        "SVG exported with {} editable vector paths",
                        report.vector_paths
                    )
                };
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_SVG_STATUS: {}", self.status);
                }
            }
            Action::RemoveRecovery(path) => {
                paint_document::recovery::remove(&paint_document::recovery::directory()?, &path)?;
                self.recovery_files.retain(|p| p != &path);
                self.status = "Selected recovery checkpoint and backup removed".into();
            }
            Action::RemoveDraft(path) => {
                crate::drafts::remove(&path)?;
                self.drafts = crate::drafts::list();
                let page_count = self
                    .drafts
                    .len()
                    .div_ceil(crate::drafts::DISPLAY_BATCH_SIZE);
                self.drafts_page = self.drafts_page.min(page_count.saturating_sub(1));
                self.status = "Selected draft and backup removed".into();
            }
            Action::AddReference(_) => {
                return Err("Reference import is handled by the workspace".into());
            }
            Action::RetryClose => {
                return Err("Close retry must be handled by the workspace".into());
            }
            Action::Fill(erase) => project.fill_selection(erase)?,
            Action::Deselect => project.set_selection(None)?,
            Action::Transform(m) => project.transform_selection(m)?,
            Action::Crop => project.crop_selection()?,
            Action::Undo => {
                project.undo();
                if self.test_path_dialog {
                    let selected = project.state().selected;
                    let opacity = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == selected)
                        .map(|layer| layer.opacity)
                        .unwrap_or(0);
                    crate::studio_log!(
                        "UI_TEST_HISTORY_UNDO: {} {} {} {}",
                        project.revision,
                        selected,
                        project.state().layers.len(),
                        opacity
                    );
                    crate::studio_log!(
                        "UI_TEST_HISTORY_LAYER_COUNT: {}",
                        project.state().layers.len()
                    );
                }
            }
            Action::Redo => {
                project.redo();
                if self.test_path_dialog {
                    let selected = project.state().selected;
                    let opacity = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == selected)
                        .map(|layer| layer.opacity)
                        .unwrap_or(0);
                    crate::studio_log!(
                        "UI_TEST_HISTORY_REDO: {} {} {} {}",
                        project.revision,
                        selected,
                        project.state().layers.len(),
                        opacity
                    );
                }
            }
            Action::Add => project.add_layer()?,
            Action::Duplicate => project.duplicate_layer()?,
            Action::Delete => project.delete_layer()?,
            Action::DuplicateLayer(id) => {
                project.select(id);
                project.duplicate_layer()?;
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_LAYER_CONTEXT_DUPLICATED: {} {}",
                        project.state().layers.len(),
                        project.state().selected,
                    );
                }
            }
            Action::CopySelectionToLayer => {
                let source_id = project.state().selected;
                let copied_id = project.copy_selection_to_new_layer()?;
                if self.test_path_dialog {
                    let layer = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == copied_id)
                        .ok_or(paint_document::PaintError::Invalid)?;
                    crate::studio_log!(
                        "UI_TEST_LAYER_SELECTION_COPIED: {source_id} {copied_id} {}",
                        layer.tiles.len()
                    );
                }
            }
            Action::MoveSelectionToLayer => {
                let source_id = project.state().selected;
                let moved_id = project.move_selection_to_new_layer()?;
                if self.test_path_dialog {
                    let layer = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == moved_id)
                        .ok_or(paint_document::PaintError::Invalid)?;
                    let source_tiles = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == source_id)
                        .map_or(0, |layer| layer.tiles.len());
                    crate::studio_log!(
                        "UI_TEST_LAYER_SELECTION_MOVED: {source_id} {moved_id} {} {source_tiles}",
                        layer.tiles.len()
                    );
                }
            }
            Action::DeleteLayer(id) => {
                project.select(id);
                project.delete_layer()?;
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_LAYER_CONTEXT_DELETED: {} {}",
                        project.state().layers.len(),
                        project.state().selected,
                    );
                }
            }
            Action::ClearLayer(id) => {
                project.clear_layer_by_id(id)?;
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_CONTEXT_CLEARED: {id}");
                }
            }
            Action::DeleteVectorPath(id) => {
                project.remove_vector_path(id)?;
                if self.selected_vector_path == Some(id) {
                    self.selected_vector_path = None;
                    self.pending_vector_style = None;
                }
                self.status = "Vector path deleted · Ctrl+Z to undo".into();
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_VECTOR_PATH_DELETED: {id}");
                }
            }
            Action::DuplicateVectorPath(id) => {
                let duplicate_id = project.duplicate_vector_path(id)?;
                self.selected_vector_path = Some(duplicate_id);
                self.vector_node_editor = None;
                self.vector_handle_editor = None;
                self.pending_vector_style = None;
                self.status = "Editable vector path duplicated · Ctrl+Z to undo".into();
                if self.test_path_dialog {
                    let path_count: usize = project
                        .state()
                        .layers
                        .iter()
                        .map(|layer| layer.vector_paths.len())
                        .sum();
                    crate::studio_log!(
                        "UI_TEST_VECTOR_PATH_DUPLICATED: {id} {duplicate_id} {path_count}"
                    );
                }
            }
            Action::TransformVectorPath(id, scale, rotation_degrees) => {
                project.transform_vector_path(id, scale, rotation_degrees)?;
                self.selected_vector_path = Some(id);
                self.vector_node_editor = None;
                self.vector_handle_editor = None;
                self.status = "Vector path transformed · Ctrl+Z to undo".into();
                if self.test_path_dialog {
                    let path = project
                        .state()
                        .layers
                        .iter()
                        .find_map(|layer| layer.vector_paths.iter().find(|path| path.id == id))
                        .ok_or(paint_document::PaintError::Invalid)?;
                    crate::studio_log!(
                        "UI_TEST_VECTOR_PATH_TRANSFORMED: {id} {scale:.2} {rotation_degrees:.1} {:.2} {:?}",
                        path.width,
                        path.anchor_points(),
                    );
                }
            }
            Action::SetVectorPathStyle(id, stroke, width) => {
                project.set_vector_path_style(id, stroke, width)?;
                self.status = "Vector path style updated · Ctrl+Z to undo".into();
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_STYLE_APPLIED: {id} {:.2} {} {} {} {}",
                        width,
                        stroke[0],
                        stroke[1],
                        stroke[2],
                        stroke[3]
                    );
                }
            }
            Action::SetVectorPathVisibility(id, visible) => {
                project.set_vector_path_visible(id, visible)?;
                self.selected_vector_path = Some(id);
                self.vector_node_editor = None;
                self.vector_handle_editor = None;
                self.status = if visible {
                    "Vector path shown · Ctrl+Z to undo".into()
                } else {
                    "Vector path hidden · Ctrl+Z to undo".into()
                };
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_VECTOR_PATH_VISIBILITY: {id} {visible}");
                }
            }
            Action::SetVectorPathClosed(id, closed) => {
                project.set_vector_path_closed(id, closed)?;
                self.status = if closed {
                    "Vector path closed · Ctrl+Z to undo".into()
                } else {
                    "Vector path reopened and fill removed · Ctrl+Z to undo".into()
                };
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_VECTOR_PATH_CLOSED: {id} {closed}");
                }
            }
            Action::SetVectorPathFill(id, fill) => {
                project.set_vector_path_fill(id, fill)?;
                self.status = if let Some(color) = fill {
                    format!(
                        "Vector fill applied · #{:02X}{:02X}{:02X} · Ctrl+Z to undo",
                        color[0], color[1], color[2]
                    )
                } else {
                    "Vector fill removed · Ctrl+Z to undo".into()
                };
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_VECTOR_PATH_FILL: {id} {fill:?}");
                }
            }
            Action::MoveVectorPathAnchor(id, index, point) => {
                project.move_vector_path_anchor(id, index, point)?;
                self.vector_node_editor = Some((id, index, point));
                self.test_vector_node_rect_logged = false;
                self.status = format!("Vector anchor {} moved · Ctrl+Z to undo", index + 1);
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_NODE_POSITION_APPLIED: {id} {index} {:.2} {:.2}",
                        point[0],
                        point[1]
                    );
                }
            }
            Action::MoveVectorPathHandle(id, index, handle, point) => {
                project.move_vector_path_handle(id, index, handle, point)?;
                self.vector_handle_editor = Some((id, index, handle));
                self.status = format!("Vector {handle:?} handle moved · Ctrl+Z to undo");
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_HANDLE_POSITION_APPLIED: {id} {index} {handle:?} {:.2} {:.2}",
                        point[0],
                        point[1]
                    );
                }
            }
            Action::ConvertVectorPathSegmentToCubic(id, after_anchor) => {
                project.convert_vector_path_segment_to_cubic(id, after_anchor)?;
                self.selected_vector_path = Some(id);
                self.vector_handle_editor = Some((id, after_anchor, VectorHandle::Outgoing));
                self.test_vector_node_rect_logged = false;
                self.status =
                    "Line converted to an editable Bézier segment · adjust its handles".into();
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_VECTOR_SEGMENT_CURVED: {id} {after_anchor}");
                }
            }
            Action::InsertVectorPathAnchor(id, after_anchor) => {
                let index = project.insert_vector_path_anchor(id, after_anchor)?;
                let point = project
                    .state()
                    .layers
                    .iter()
                    .find_map(|layer| {
                        layer
                            .vector_paths
                            .iter()
                            .find(|path| path.id == id)
                            .and_then(|path| path.anchor_points().get(index).copied())
                    })
                    .ok_or(paint_document::PaintError::Invalid)?;
                self.selected_vector_path = Some(id);
                self.vector_node_editor = Some((id, index, point));
                self.test_vector_node_rect_logged = false;
                self.status = format!("Vector anchor {} inserted · Ctrl+Z to undo", index + 1);
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_ANCHOR_INSERTED: {id} {index} {:.2} {:.2}",
                        point[0],
                        point[1]
                    );
                }
            }
            Action::DeleteVectorPathAnchor(id, anchor) => {
                let index = project.remove_vector_path_anchor(id, anchor)?;
                let point = project
                    .state()
                    .layers
                    .iter()
                    .find_map(|layer| {
                        layer
                            .vector_paths
                            .iter()
                            .find(|path| path.id == id)
                            .and_then(|path| path.anchor_points().get(index).copied())
                    })
                    .ok_or(paint_document::PaintError::Invalid)?;
                self.selected_vector_path = Some(id);
                self.vector_node_editor = Some((id, index, point));
                self.test_vector_node_rect_logged = false;
                self.status = format!("Vector anchor {} deleted · Ctrl+Z to undo", anchor + 1);
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_VECTOR_ANCHOR_DELETED: {id} {anchor} {index} {:.2} {:.2}",
                        point[0],
                        point[1]
                    );
                }
            }
            Action::Clear => project.clear_layer()?,
            Action::Select(id) => project.select(id),
            Action::SelectRasterTarget(id) => {
                project.select(id);
                self.mask_target_layer = None;
                self.mask_editing_layer = None;
                self.selected_vector_path = None;
                self.vector_node_editor = None;
                self.vector_handle_editor = None;
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_SELECTED: {id}");
                    crate::studio_log!("UI_TEST_LAYER_RASTER_TARGET_SELECTED: {id}");
                }
            }
            Action::SelectMaskTarget(id) => {
                let has_mask = project
                    .state()
                    .layers
                    .iter()
                    .find(|layer| layer.id == id)
                    .is_some_and(|layer| layer.mask.is_some());
                if !has_mask {
                    return Err(paint_document::PaintError::Invalid.into());
                }
                project.select(id);
                self.mask_target_layer = Some(id);
                self.mask_editing_layer = None;
                self.selected_vector_path = None;
                self.vector_node_editor = None;
                self.vector_handle_editor = None;
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_MASK_TARGET_SELECTED: {id}");
                }
            }
            Action::SelectVectorPath(id) => {
                let owner = project
                    .state()
                    .layers
                    .iter()
                    .find(|layer| layer.vector_paths.iter().any(|path| path.id == id))
                    .map(|layer| layer.id)
                    .ok_or(paint_document::PaintError::Invalid)?;
                project.select(owner);
                self.mask_target_layer = None;
                self.mask_editing_layer = None;
                self.selected_vector_path = Some(id);
                self.vector_node_editor = None;
                self.vector_handle_editor = None;
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_VECTOR_PATH_SELECTED: {id} {owner}");
                }
            }
            Action::Move(delta) => project.edit(|s| {
                let i = s
                    .layers
                    .iter()
                    .position(|l| l.id == s.selected)
                    .ok_or(paint_document::PaintError::Invalid)?;
                let j = (i as i32 + delta).clamp(0, s.layers.len() as i32 - 1) as usize;
                s.layers.swap(i, j);
                Ok(())
            })?,
            Action::MoveLayer(id, delta) => {
                project.edit(|s| {
                    let i = s
                        .layers
                        .iter()
                        .position(|layer| layer.id == id)
                        .ok_or(paint_document::PaintError::Invalid)?;
                    let j = (i as i32 + delta).clamp(0, s.layers.len() as i32 - 1) as usize;
                    s.selected = id;
                    s.layers.swap(i, j);
                    Ok(())
                })?;
                if self.test_path_dialog {
                    let index = project
                        .state()
                        .layers
                        .iter()
                        .position(|layer| layer.id == id)
                        .unwrap_or(usize::MAX);
                    crate::studio_log!("UI_TEST_LAYER_CONTEXT_MOVED: {id} {index}");
                }
            }
            Action::MoveLayerTo(id, target_index) => {
                project.edit(|state| {
                    let source_index = state
                        .layers
                        .iter()
                        .position(|layer| layer.id == id)
                        .ok_or(paint_document::PaintError::Invalid)?;
                    let layer = state.layers.remove(source_index);
                    let target_index = target_index.min(state.layers.len());
                    state.layers.insert(target_index, layer);
                    state.selected = id;
                    Ok(())
                })?;
                if self.test_path_dialog {
                    let final_index = project
                        .state()
                        .layers
                        .iter()
                        .position(|layer| layer.id == id)
                        .unwrap_or(usize::MAX);
                    crate::studio_log!(
                        "UI_TEST_LAYER_DRAG_REORDERED: {id} {target_index} {final_index}"
                    );
                }
            }
            Action::Layer(id, name, visible, locked, opacity, blend) => {
                project.edit(|s| {
                    let l = s
                        .layers
                        .iter_mut()
                        .find(|l| l.id == id)
                        .ok_or(paint_document::PaintError::Invalid)?;
                    l.name = name;
                    l.visible = visible;
                    l.locked = locked;
                    l.opacity = opacity;
                    l.blend = blend;
                    Ok(())
                })?;
                if self.test_path_dialog
                    && let Some(layer) = project.state().layers.iter().find(|layer| layer.id == id)
                {
                    crate::studio_log!(
                        "UI_TEST_LAYER_STATE_APPLIED: {} visible={} locked={}",
                        id,
                        layer.visible,
                        layer.locked
                    );
                    crate::studio_log!(
                        "UI_TEST_LAYER_COMPOSITING_APPLIED: {} opacity={} blend={:?}",
                        id,
                        layer.opacity,
                        layer.blend
                    );
                }
            }
            Action::AddLayerMask(id) => {
                project.add_layer_mask(id)?;
                self.status = "White layer mask added · artwork remains non-destructive".into();
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_MASK_ADDED: {id}");
                }
            }
            Action::SetLayerMaskEnabled(id, enabled) => {
                project.set_layer_mask_enabled(id, enabled)?;
                self.status = if enabled {
                    "Layer mask enabled".into()
                } else {
                    "Layer mask disabled · source mask retained".into()
                };
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_MASK_ENABLED: {id} {enabled}");
                }
            }
            Action::InvertLayerMask(id) => {
                project.invert_layer_mask(id)?;
                self.status = "Layer mask inverted · Ctrl+Z to restore".into();
                if self.test_path_dialog {
                    let inverted = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == id)
                        .and_then(|layer| layer.mask.as_ref())
                        .is_some_and(|mask| mask.inverted);
                    crate::studio_log!("UI_TEST_LAYER_MASK_INVERTED: {id} {inverted}");
                }
            }
            Action::ClearLayerMask(id) => {
                project.clear_layer_mask(id)?;
                self.status = "Layer mask cleared to white · Ctrl+Z to restore".into();
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_MASK_CLEARED: {id}");
                }
            }
            Action::RemoveLayerMask(id) => {
                project.remove_layer_mask(id)?;
                if self.mask_editing_layer == Some(id) {
                    self.mask_editing_layer = None;
                }
                if self.mask_target_layer == Some(id) {
                    self.mask_target_layer = None;
                }
                self.status = "Layer mask removed · Ctrl+Z to restore".into();
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_MASK_REMOVED: {id}");
                }
            }
            Action::EditLayerMask(id, editing) => {
                if editing {
                    let (has_mask, enabled, locked, visible) = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == id)
                        .map(|layer| {
                            (
                                layer.mask.is_some(),
                                layer.mask.as_ref().is_some_and(|mask| mask.enabled),
                                layer.locked,
                                layer.visible,
                            )
                        })
                        .ok_or(paint_document::PaintError::Invalid)?;
                    if !has_mask {
                        return Err(paint_document::PaintError::Invalid.into());
                    }
                    if locked || !visible {
                        return Err(paint_document::PaintError::Locked.into());
                    }
                    if !enabled {
                        project.set_layer_mask_enabled(id, true)?;
                    }
                    project.select(id);
                    self.mask_editing_layer = Some(id);
                    self.mask_target_layer = Some(id);
                    self.tool = EditTool::Brush;
                    self.status = "Editing layer mask · black hides, white reveals".into();
                } else {
                    self.mask_editing_layer = None;
                    if self.mask_target_layer == Some(id) {
                        self.mask_target_layer = None;
                    }
                    self.status = "Layer mask editing ended".into();
                }
                if self.test_path_dialog {
                    crate::studio_log!("UI_TEST_LAYER_MASK_EDITING: {id} {editing}");
                }
            }
            Action::New => {
                self.placed_image = None;
                self.placement_drag = None;
                self.mask_editing_layer = None;
                self.mask_target_layer = None;
                // Each document keeps its own recovery lineage. Never replace the
                // previous document checkpoint with the next document snapshot.
                let state = crate::document_setup::build_state(
                    self.new_width,
                    self.new_height,
                    self.new_unit,
                    self.new_dpi,
                    self.new_background,
                    self.new_transparent,
                )?;
                let width = state.width;
                let height = state.height;
                let recent_size = crate::workspace::RecentDocumentSize {
                    width_px: width,
                    height_px: height,
                    dpi: self.new_dpi,
                };
                self.recent_document_sizes
                    .retain(|size| *size != recent_size);
                self.recent_document_sizes.insert(0, recent_size);
                self.recent_document_sizes
                    .truncate(crate::workspace::MAX_RECENT_DOCUMENT_SIZES);
                let next = Recovery::start(&paint_document::recovery::directory()?)?;
                self.reset_document_edit_state();
                self.recovery = Some(next);
                self.invalidate_document_thumbnail_cache();
                *project = Engine::from_state(state)?;
                self.store = None;
                self.path = format!(
                    "{}.rpl",
                    crate::document_setup::sanitized_document_stem(&self.new_name)
                );
                self.last_submitted = u64::MAX;
                self.welcome = false;
                self.status = format!("Created {width} × {height} px at {} DPI", self.new_dpi);
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_DOCUMENT_CREATED: {width} {height} {} {}",
                        self.new_name,
                        project.state().layers.len(),
                    );
                }
                if let Err(error) = self.persist_workspace() {
                    self.status =
                        format!("Document created; setup preference save failed: {error}");
                }
            }
            Action::Recover(path) => {
                self.placed_image = None;
                self.placement_drag = None;
                self.mask_editing_layer = None;
                let (state, fallback) = paint_document::recovery::restore(&path)?;
                let next = Recovery::start(&paint_document::recovery::directory()?)?;
                self.reset_document_edit_state();
                self.invalidate_document_thumbnail_cache();
                *project = Engine::from_state(state)?;
                project.revision = 1;
                self.recovery = Some(next);
                self.path = "recovered-artwork.rpl".into();
                self.store = None;
                self.last_submitted = u64::MAX;
                self.welcome = false;
                self.status = if fallback {
                    "RECOVERED PREVIOUS CHECKPOINT: newest recovery data was invalid; edits after the previous complete checkpoint may be missing. Save As a new native project"
                } else {
                    "Recovery restored into a new unsaved document; Save As a native project"
                }
                .into();
            }
            Action::Open | Action::Recent(_) => {
                self.placed_image = None;
                self.placement_drag = None;
                self.mask_editing_layer = None;
                let path = if let Action::Recent(p) = &a {
                    p.clone()
                } else {
                    PathBuf::from(&self.path)
                };
                let (store, state) = Store::open(path)?;
                let next = Recovery::start(&paint_document::recovery::directory()?)?;
                self.reset_document_edit_state();
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_DOCUMENT_EDIT_RESET: vector_selection={} vector_editor={} handle_editor={}",
                        self.selected_vector_path.is_some(),
                        self.vector_node_editor.is_some(),
                        self.vector_handle_editor.is_some()
                    );
                }
                self.invalidate_document_thumbnail_cache();
                *project = Engine::from_state(state)?;
                self.recovery = Some(next);
                self.path = store.path.to_string_lossy().into();
                let path = store.path.clone();
                self.store = Some(store);
                self.cache_home_thumbnail(&path, project);
                self.remember(&path);
                if self.test_path_dialog {
                    let vector_count: usize = project
                        .state()
                        .layers
                        .iter()
                        .map(|layer| layer.vector_paths.len())
                        .sum();
                    crate::studio_log!(
                        "UI_TEST_PROJECT_OPENED: {} {}",
                        path.display(),
                        vector_count
                    );
                }
                self.last_submitted = u64::MAX;
                self.welcome = false;
            }
            Action::Save | Action::SaveAs => {
                project.sync_brush_settings();
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_PROJECT_SAVE: begin revision={} saved_revision={} dirty={}",
                        project.revision,
                        project.saved_revision,
                        project.dirty()
                    );
                }
                if matches!(a, Action::SaveAs) || self.store.is_none() {
                    let path = native_project_path(std::path::Path::new(&self.path));
                    let mut replacement = Store::new(path.clone());
                    replacement.save(project.state())?;
                    self.store = Some(replacement);
                    self.path = path.to_string_lossy().into_owned();
                } else {
                    self.store.as_mut().unwrap().save(project.state())?;
                }
                project.saved_revision = project.revision;
                self.close_save_error = None;
                if self.close_requested {
                    self.close_ready = true;
                }
                self.status = "Editable project saved; previous valid file retained as .bak".into();
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_PROJECT_SAVE: complete revision={} saved_revision={} dirty={}",
                        project.revision,
                        project.saved_revision,
                        project.dirty()
                    );
                }
                let path = self.store.as_ref().unwrap().path.clone();
                self.cache_home_thumbnail(&path, project);
                self.remember(&path);
            }
            Action::SaveBrush => {
                let path = native_project_path(std::path::Path::new(&self.path))
                    .with_extension("rplbrush");
                storage::save_brush_preset(&path, &project.brush)?;
                self.path = path.to_string_lossy().into_owned();
                self.status =
                    "Versioned brush preset saved without replacing an existing file".into();
            }
            Action::LoadBrush => {
                let path = native_project_path(std::path::Path::new(&self.path))
                    .with_extension("rplbrush");
                project.brush = storage::load_brush_preset(&path)?;
                self.path = path.to_string_lossy().into_owned();
                self.status = "Validated brush preset loaded".into();
            }
            Action::Export => {
                storage::export_png(std::path::Path::new(&self.path), project)?;
                self.status = "PNG exported (flattened 8-bit sRGB RGBA)".into();
            }
            Action::Import => {
                let path = PathBuf::from(&self.path);
                self.load_placed_image(&path, project)?;
            }
            Action::PlaceFile(path) => {
                self.load_placed_image(&path, project)?;
            }
            Action::CommitPlacedImage => {
                let placement = self
                    .placed_image
                    .as_ref()
                    .ok_or(paint_document::PaintError::Invalid)?;
                let id = project.place_rgba_image(
                    placement.width,
                    placement.height,
                    &placement.rgba,
                    placement.transform(),
                    &placement.name,
                )?;
                let name = placement.name.clone();
                self.placed_image = None;
                self.placement_drag = None;
                self.status = format!("Placed {name} as a new editable layer · Ctrl+Z to undo");
                if self.test_path_dialog {
                    let layer = project
                        .state()
                        .layers
                        .iter()
                        .find(|layer| layer.id == id)
                        .unwrap();
                    crate::studio_log!(
                        "UI_TEST_IMAGE_PLACEMENT_COMMITTED: {id} {} {} {}",
                        layer.name,
                        layer.tiles.len(),
                        project.state().layers.len()
                    );
                }
            }
            Action::CancelPlacedImage => {
                self.placed_image = None;
                self.placement_drag = None;
                self.status = "Image placement canceled; document unchanged".into();
                if self.test_path_dialog {
                    crate::studio_log!(
                        "UI_TEST_IMAGE_PLACEMENT_CANCELLED: {} {} {}",
                        project.state().layers.len(),
                        project.state().tile_count(),
                        project.revision
                    );
                }
            }
        }
        let selected = project.state().selected;
        let editing_mask = self.mask_editing_layer.is_some_and(|id| {
            id == selected
                && project.state().layers.iter().any(|layer| {
                    layer.id == id
                        && layer.visible
                        && !layer.locked
                        && layer.mask.as_ref().is_some_and(|mask| mask.enabled)
                })
        });
        if !editing_mask {
            self.mask_editing_layer = None;
        }
        session.live_mut().set_stroke_mode(stroke_mode_for_tool(
            self.tool,
            self.color_mix_strength,
            editing_mask,
        ));
        Ok(())
    }
    pub fn paint(
        &mut self,
        g: &Renderer,
        view: &wgpu::TextureView,
        output: egui::FullOutput,
        size: [u32; 2],
    ) {
        let jobs = self
            .context
            .tessellate(output.shapes, output.pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: size,
            pixels_per_point: output.pixels_per_point,
        };
        for (id, delta) in &output.textures_delta.set {
            self.painter.update_texture(&g.device, &g.queue, *id, delta);
        }
        let mut encoder = g.device.create_command_encoder(&Default::default());
        let extra = self
            .painter
            .update_buffers(&g.device, &g.queue, &mut encoder, &jobs, &screen);
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("painting controls"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            self.painter
                .render(&mut pass.forget_lifetime(), &jobs, &screen);
        }
        g.queue.submit(extra.into_iter().chain([encoder.finish()]));
        for id in &output.textures_delta.free {
            self.painter.free_texture(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CanvasMapping, FormatIllustration, LassoAppend, LayerMenuTarget, Selection,
        SelectionTransformKind, ShapeKind, activate_brush_preset, append_lasso_point,
        brush_size_after_shortcut, document_format_card_height, document_format_grid,
        fit_paper_to_box, format_illustration, home_hero_height, home_horizontal_section_widths,
        home_open_card_needed, home_sections_stacked, layer_actions_menu, native_project_path,
        quick_document_card_layout, recent_artwork_preview_height, recent_gallery_layout,
        recent_project_matches, recognize_quick_shape, recovery_checkpoint_label,
        recovery_source_label, selected_layer_settings, selection_move_offset,
        selection_transform_handle_at, selection_transform_handles, selection_transform_matrix,
        symmetry_origin_from_client, transform_selection_outline,
    };
    use paint_document::Engine;
    use paint_document::brush::{Brush, BrushKind};
    use std::path::{Path, PathBuf};

    #[test]
    fn direct_toolbar_selection_distinguishes_brush_and_eraser_states() {
        let catalog = crate::studio_toolbar::TOOL_CATALOG;
        let brush = catalog[0];
        let eraser = catalog[1];

        assert!(super::Studio::toolbar_entry_selected(
            brush,
            super::EditTool::Brush,
            BrushKind::Round,
        ));
        assert!(!super::Studio::toolbar_entry_selected(
            brush,
            super::EditTool::Brush,
            BrushKind::Eraser,
        ));
        assert!(super::Studio::toolbar_entry_selected(
            eraser,
            super::EditTool::Brush,
            BrushKind::Eraser,
        ));
        assert!(!super::Studio::toolbar_entry_selected(
            eraser,
            super::EditTool::Brush,
            BrushKind::Round,
        ));
        assert!(super::Studio::toolbar_entry_selected(
            catalog[3],
            super::EditTool::Smudge,
            BrushKind::Round,
        ));
        assert!(!super::Studio::toolbar_entry_selected(
            catalog[3],
            super::EditTool::Brush,
            BrushKind::Round,
        ));
    }

    #[test]
    fn compact_create_path_keeps_a_closed_inspector_from_covering_the_rail() {
        assert!(!super::Studio::path_tool_should_show_inspector(true, false));
        assert!(super::Studio::path_tool_should_show_inspector(true, true));
        assert!(super::Studio::path_tool_should_show_inspector(false, false));
    }

    #[test]
    fn floating_tool_rail_reflows_visibly_when_the_viewport_grows() {
        let context = egui::Context::default();
        let area_id = egui::Id::new("test reflowing tool rail");
        let render = |viewport: egui::Vec2| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                ..Default::default()
            };
            context.run(input, |ctx| {
                let palette_height = (viewport.y - 200.0).max(180.0);
                egui::Area::new(area_id)
                    .constrain_to(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport))
                    .default_size(egui::vec2(72.0, palette_height))
                    .current_pos(egui::pos2(8.0, 8.0))
                    .show(ctx, |ui| {
                        super::show_area_contents_with_size(
                            ui,
                            egui::vec2(72.0, palette_height),
                            |ui| {
                                crate::ui_tokens::tool_palette_frame(ui.visuals()).show(ui, |ui| {
                                    ui.set_width(56.0);
                                    ui.add_sized([44.0, 44.0], egui::Button::new("References"));
                                    ui.add_sized([44.0, 44.0], egui::Button::new("Brush Library"));
                                    egui::ScrollArea::vertical()
                                        .max_height((palette_height - 152.0).max(44.0))
                                        .show(ui, |ui| {
                                            for index in 0..15 {
                                                ui.add_sized(
                                                    [44.0, 44.0],
                                                    egui::Button::new(format!("Tool {index}")),
                                                );
                                            }
                                        });
                                });
                            },
                        );
                    });
            })
        };

        let _first_frame = render(egui::vec2(640.0, 480.0));
        let compact_rect = egui::AreaState::load(&context, area_id)
            .expect("the compact rail stores its first-frame geometry")
            .rect();
        assert!(compact_rect.height() < 440.0);

        let resized_frame = render(egui::vec2(1280.0, 800.0));
        let expanded_rect = egui::AreaState::load(&context, area_id)
            .expect("the resized rail remains in the area stack")
            .rect();
        assert!(
            expanded_rect.height() >= 440.0,
            "the rail should use the expanded viewport without an invisible sizing frame: {expanded_rect:?}"
        );
        assert!(
            !resized_frame.shapes.is_empty(),
            "the reflow frame must paint the tool rail while its bounds change"
        );
    }

    #[test]
    fn scrolled_direct_tool_button_receives_pointer_activation() {
        let context = egui::Context::default();
        crate::ui_tokens::install(&context);
        let area_id = egui::Id::new("test clickable reflowing tool rail");
        let line_rect = std::cell::Cell::new(None);
        let rectangle_rect = std::cell::Cell::new(None);
        let last_tool_rect = std::cell::Cell::new(None);
        let last_tool_id = std::cell::Cell::new(None);
        let tool_viewport = std::cell::Cell::new(None);
        let scroll_offset = std::cell::Cell::new(0.0);
        let clicked_tool = std::cell::Cell::new(None);
        let time = std::cell::Cell::new(0.0);
        let render = |viewport: egui::Vec2, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport)),
                time: Some(time.get()),
                events,
                ..Default::default()
            };
            let output = context.run(input, |ctx| {
                let palette_height = (viewport.y - 200.0).max(180.0);
                egui::Area::new(area_id)
                    .constrain_to(egui::Rect::from_min_size(egui::Pos2::ZERO, viewport))
                    .default_size(egui::vec2(72.0, palette_height))
                    .current_pos(egui::pos2(8.0, 8.0))
                    .show(ctx, |ui| {
                        super::show_area_contents_with_size(
                            ui,
                            egui::vec2(72.0, palette_height),
                            |ui| {
                                crate::ui_tokens::tool_palette_frame(ui.visuals()).show(ui, |ui| {
                                    ui.set_width(56.0);
                                    let _ = crate::studio_icons::action_button(
                                        ui,
                                        crate::studio_icons::Icon::Reference,
                                        "References",
                                        None,
                                        false,
                                        true,
                                        [44.0, 44.0],
                                    );
                                    let _ = crate::studio_icons::action_button(
                                        ui,
                                        crate::studio_icons::Icon::Brush,
                                        "Brush Library",
                                        None,
                                        false,
                                        true,
                                        [44.0, 44.0],
                                    );
                                    let output = egui::ScrollArea::vertical()
                                        .id_salt("test-direct-tool-click-scroll")
                                        .max_height((palette_height - 152.0).max(44.0))
                                        .auto_shrink([false, false])
                                        .show(ui, |tool_ui| {
                                            for entry in crate::studio_toolbar::TOOL_CATALOG {
                                                let response = crate::studio_icons::button(
                                                    tool_ui,
                                                    entry.icon,
                                                    entry.label,
                                                    entry.shortcut,
                                                    false,
                                                    [44.0, 44.0],
                                                );
                                                if entry.label == "Line" {
                                                    line_rect.set(Some(response.rect));
                                                }
                                                if entry.label == "Rectangle" {
                                                    rectangle_rect.set(Some(response.rect));
                                                }
                                                if entry.label == "Create path" {
                                                    last_tool_rect.set(Some(response.rect));
                                                    last_tool_id.set(Some(response.id));
                                                }
                                                if response.has_focus() {
                                                    response
                                                        .scroll_to_me(Some(egui::Align::Center));
                                                }
                                                if response.clicked() {
                                                    clicked_tool.set(Some(entry.label));
                                                }
                                            }
                                            tool_ui.add_space(16.0);
                                        });
                                    tool_viewport.set(Some(output.inner_rect));
                                    scroll_offset.set(output.state.offset.y);
                                });
                            },
                        );
                    });
            });
            time.set(time.get() + 1.0 / 60.0);
            output
        };

        let _ = render(egui::vec2(640.0, 480.0), Vec::new());
        let _ = render(egui::vec2(1280.0, 800.0), Vec::new());
        let mut previous_offset = scroll_offset.get();
        for _ in 0..8 {
            let viewport = tool_viewport
                .get()
                .expect("the rail reports its scroll viewport");
            let line = line_rect
                .get()
                .expect("the catalog renders the Line control");
            if viewport.contains_rect(line) {
                break;
            }
            let point = viewport.center();
            let _ = render(
                egui::vec2(1280.0, 800.0),
                vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -48.0),
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            if (scroll_offset.get() - previous_offset).abs() < 0.01 {
                let _ = render(
                    egui::vec2(1280.0, 800.0),
                    vec![egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, 48.0),
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
            previous_offset = scroll_offset.get();
        }

        let target = line_rect
            .get()
            .expect("the Line control stays in the direct catalog");
        let clip = tool_viewport
            .get()
            .expect("the rail keeps its scroll viewport");
        assert!(
            target.left() >= clip.left() - 1.0
                && target.top() >= clip.top() - 1.0
                && target.right() <= clip.right() + 1.0
                && target.bottom() <= clip.bottom() + 1.0,
            "wheel scrolling must bring Line fully into the rail viewport: target={target:?}, clip={clip:?}, offset={}",
            scroll_offset.get()
        );
        let point = target.center();
        let _pressed = render(
            egui::vec2(1280.0, 800.0),
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        // The real desktop smoke holds the pointer for roughly 120 ms so the
        // OS event queue cannot coalesce the press and release into one frame.
        // Keep rendering during that interval to include any focus-scroll
        // animation triggered by the first pointer-selected tool.
        for _ in 0..7 {
            let _held = render(
                egui::vec2(1280.0, 800.0),
                vec![egui::Event::PointerMoved(point)],
            );
        }
        let _released = render(
            egui::vec2(1280.0, 800.0),
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            clicked_tool.get(),
            Some("Line"),
            "a pointer click on the scrolled Line control must reach its button"
        );
        let rectangle_target = rectangle_rect
            .get()
            .expect("the Rectangle control remains directly accessible");
        let point = rectangle_target.center();
        let _pressed = render(
            egui::vec2(1280.0, 800.0),
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        for _ in 0..7 {
            let _held = render(
                egui::vec2(1280.0, 800.0),
                vec![egui::Event::PointerMoved(point)],
            );
        }
        let _released = render(
            egui::vec2(1280.0, 800.0),
            vec![
                egui::Event::PointerMoved(point),
                egui::Event::PointerButton {
                    pos: point,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(
            clicked_tool.get(),
            Some("Rectangle"),
            "the next visible tool must remain clickable after pointer focus scrolls Line into view"
        );

        context.memory_mut(|memory| {
            memory.request_focus(
                last_tool_id
                    .get()
                    .expect("Create path has a focusable control"),
            );
        });
        for _ in 0..4 {
            let _focused = render(egui::vec2(1280.0, 800.0), Vec::new());
        }
        let last_tool = last_tool_rect
            .get()
            .expect("Create path remains the final direct tool");
        let tool_viewport = tool_viewport
            .get()
            .expect("the rail keeps its scroll viewport");
        assert!(
            last_tool.left() >= tool_viewport.left() - 1.0
                && last_tool.top() >= tool_viewport.top() - 1.0
                && last_tool.right() <= tool_viewport.right() + 1.0
                && last_tool.bottom() <= tool_viewport.bottom() + 1.0,
            "keyboard focus must scroll the final direct tool fully into view: target={last_tool:?}, clip={tool_viewport:?}"
        );
    }

    #[test]
    fn compact_layer_labels_truncate_without_panicking_on_unicode() {
        assert_eq!(super::compact_layer_label("Paint 3", 80.0), "Paint 3");
        assert_eq!(super::compact_layer_label("Paint 3 copy", 42.0), "Pai…");
        assert_eq!(super::compact_layer_label("Paint 3 copy", 8.0), "…");
        let shortened = super::compact_layer_label("彩色 Layer 🌱 copy", 51.0);
        assert!(shortened.ends_with('…'));
        assert!(shortened.chars().count() <= 6);
    }

    #[test]
    fn compact_layer_stack_does_not_size_to_expanded_clip_margin() {
        // egui deliberately expands clips to avoid edge flicker. That margin
        // is not available layout space: a layer stack must not use it to
        // enlarge the resizable Inspector beyond its compact viewport.
        let max_rect = egui::Rect::from_min_max(egui::pos2(23.0, 0.0), egui::pos2(2_240.0, 240.0));
        let expanded_clip =
            egui::Rect::from_min_max(egui::pos2(20.0, 0.0), egui::pos2(611.0, 240.0));
        let width = super::layer_rows_viewport_width(expanded_clip, max_rect, 23.0, 594.0);
        assert_eq!(width, 571.0);
        assert!(23.0 + width <= 594.0);

        let narrow_clip = egui::Rect::from_min_max(egui::pos2(23.0, 0.0), egui::pos2(320.0, 240.0));
        assert_eq!(
            super::layer_rows_viewport_width(narrow_clip, max_rect, 23.0, 500.0),
            297.0
        );
        let tiny = egui::Rect::from_min_max(egui::pos2(23.0, 0.0), egui::pos2(30.0, 240.0));
        assert_eq!(
            super::layer_rows_viewport_width(tiny, max_rect, 23.0, 500.0),
            44.0
        );
    }

    #[test]
    fn lasso_keeps_spacing_and_never_silently_truncates() {
        let mut points = vec![[0.0, 0.0]; 2];
        assert_eq!(
            append_lasso_point(&mut points, [1.0, 0.0]),
            LassoAppend::Unchanged
        );
        assert_eq!(
            append_lasso_point(&mut points, [2.0, 0.0]),
            LassoAppend::Added
        );
        assert_eq!(points, vec![[0.0, 0.0], [0.0, 0.0], [2.0, 0.0]]);

        points.resize(paint_document::editing::MAX_SELECTION_POINTS, [2.0, 0.0]);
        let count = points.len();
        assert_eq!(
            append_lasso_point(&mut points, [4.0, 0.0]),
            LassoAppend::LimitReached
        );
        assert_eq!(points.len(), count);
    }

    #[test]
    fn quick_shape_recognizes_lines_rectangles_and_ellipses() {
        let line = recognize_quick_shape(&[[20.0, 30.0], [40.0, 31.0], [60.0, 29.0], [80.0, 30.0]])
            .unwrap();
        assert_eq!(line.kind, ShapeKind::Line);
        assert_eq!(line.start, [20.0, 30.0]);
        assert_eq!(line.end, [80.0, 30.0]);

        let rectangle = recognize_quick_shape(&[
            [10.0, 10.0],
            [40.0, 10.5],
            [80.0, 10.0],
            [80.0, 40.0],
            [79.5, 80.0],
            [40.0, 80.0],
            [10.0, 80.0],
            [10.0, 40.0],
            [10.0, 10.0],
        ])
        .unwrap();
        assert_eq!(rectangle.kind, ShapeKind::Rectangle);
        assert_eq!(rectangle.start, [10.0, 10.0]);
        assert_eq!(rectangle.end, [80.0, 80.0]);

        let ellipse_points: Vec<_> = (0..=48)
            .map(|index| {
                let angle = index as f64 * std::f64::consts::TAU / 48.0;
                [50.0 + angle.cos() * 30.0, 60.0 + angle.sin() * 20.0]
            })
            .collect();
        let ellipse = recognize_quick_shape(&ellipse_points).unwrap();
        assert_eq!(ellipse.kind, ShapeKind::Ellipse);
        assert_eq!(ellipse.start, [20.0, 40.0]);
        assert_eq!(ellipse.end, [80.0, 80.0]);
    }

    #[test]
    fn quick_shape_rejects_incomplete_small_nonfinite_and_unbounded_gestures() {
        assert!(recognize_quick_shape(&[[10.0, 10.0], [50.0, 12.0]]).is_none());
        assert!(
            recognize_quick_shape(&[
                [0.0, 0.0],
                [40.0, 40.0],
                [0.0, 40.0],
                [40.0, 0.0],
                [0.0, 0.0]
            ])
            .is_none()
        );
        assert!(recognize_quick_shape(&[[1.0, 1.0], [2.0, 1.0], [3.0, 1.0], [4.0, 1.0]]).is_none());
        assert!(recognize_quick_shape(&[[10.0, 10.0], [20.0, 10.0], [30.0, f64::NAN]]).is_none());
        let mut too_many = vec![[10.0, 10.0]; paint_document::editing::MAX_SELECTION_POINTS + 1];
        too_many[1] = [20.0, 10.0];
        assert!(recognize_quick_shape(&too_many).is_none());
    }

    #[test]
    fn brush_size_shortcuts_are_predictable_and_bounded() {
        let initial = 18.0;
        let larger = brush_size_after_shortcut(initial, true, false);
        assert!((larger - 19.8).abs() < 0.001);
        let restored = brush_size_after_shortcut(larger, false, false);
        assert!((restored - initial).abs() < 0.001);
        assert!(brush_size_after_shortcut(initial, true, true) < larger);
        assert_eq!(brush_size_after_shortcut(256.0, true, false), 256.0);
        assert_eq!(brush_size_after_shortcut(1.0, false, false), 1.0);
        assert_eq!(brush_size_after_shortcut(f64::NAN, true, false), 1.1);
        assert_eq!(brush_size_after_shortcut(f64::INFINITY, false, false), 1.0);
    }

    #[test]
    fn symmetry_origin_uses_the_live_zoomed_document_mapping_and_rejects_invalid_points() {
        let mapping =
            CanvasMapping::for_document([1200, 900], [800.0, 400.0], [0.0, 0.0, 1200.0, 900.0])
                .unwrap()
                .navigated(1.75, [37.0, -21.0])
                .unwrap();
        let expected = [0.37, 0.68];
        let client = mapping
            .document_to_client([expected[0] * 800.0, expected[1] * 400.0])
            .unwrap();
        let actual = symmetry_origin_from_client(mapping, client).unwrap();
        assert!((actual[0] - expected[0]).abs() < 1e-10);
        assert!((actual[1] - expected[1]).abs() < 1e-10);
        assert!(symmetry_origin_from_client(mapping, [f64::NAN, 20.0]).is_none());
        assert!(symmetry_origin_from_client(mapping, [-1.0, 20.0]).is_none());
        let beyond_document = mapping.document_to_client([-1.0, 200.0]).unwrap();
        assert!(symmetry_origin_from_client(mapping, beyond_document).is_none());
    }

    #[test]
    fn selection_move_preserves_geometry_and_clamps_the_entire_selection_to_document_bounds() {
        let selection = Selection::new(
            paint_document::editing::SelectionKind::Lasso,
            vec![[10.0, 12.0], [40.0, 15.0], [22.0, 38.0]],
        )
        .unwrap();
        let offset =
            selection_move_offset([20.0, 20.0], [35.0, 7.0], selection.bounds(), [64, 64]).unwrap();
        assert_eq!(offset, [15.0, -12.0]);
        let moved =
            transform_selection_outline(&selection, [1.0, 0.0, 0.0, 1.0, offset[0], offset[1]]);
        assert_eq!(moved, vec![[25.0, 0.0], [55.0, 3.0], [37.0, 26.0]]);

        let right_edge =
            selection_move_offset([20.0, 20.0], [100.0, 20.0], selection.bounds(), [64, 64])
                .unwrap();
        assert_eq!(right_edge[0], 24.0, "the right edge remains on canvas");
        let bottom_edge =
            selection_move_offset([20.0, 20.0], [20.0, 100.0], selection.bounds(), [64, 64])
                .unwrap();
        assert_eq!(bottom_edge[1], 26.0, "the bottom edge remains on canvas");
        assert!(
            selection_move_offset([0.0; 2], [f64::NAN, 0.0], selection.bounds(), [64, 64])
                .is_none()
        );
        assert!(
            selection_transform_matrix(
                SelectionTransformKind::Move,
                &selection,
                [20.0, 20.0],
                [f64::INFINITY, 0.0],
                [64, 64],
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn canvas_scale_rotate_and_move_transforms_are_predictable_and_bounded() {
        let selection = Selection::new(
            paint_document::editing::SelectionKind::Rectangle,
            vec![[10.0, 10.0], [30.0, 30.0]],
        )
        .unwrap();
        let scale = selection_transform_matrix(
            SelectionTransformKind::Scale,
            &selection,
            [30.0, 30.0],
            [40.0, 40.0],
            [64, 64],
            false,
        )
        .unwrap();
        assert_eq!(scale, [1.5, 0.0, 0.0, 1.5, -5.0, -5.0]);
        let scaled = transform_selection_outline(&selection, scale);
        assert_eq!(
            scaled,
            vec![[10.0, 10.0], [40.0, 10.0], [40.0, 40.0], [10.0, 40.0]]
        );

        let rotation = selection_transform_matrix(
            SelectionTransformKind::Rotate,
            &selection,
            [20.0, 0.0],
            [40.0, 20.0],
            [64, 64],
            false,
        )
        .unwrap();
        let rotated = transform_selection_outline(&selection, rotation);
        for (actual, expected) in
            rotated
                .iter()
                .zip([[30.0, 10.0], [30.0, 30.0], [10.0, 30.0], [10.0, 10.0]])
        {
            assert!((actual[0] - expected[0]).abs() < 1e-10);
            assert!((actual[1] - expected[1]).abs() < 1e-10);
        }
        let snapped = selection_transform_matrix(
            SelectionTransformKind::Rotate,
            &selection,
            [20.0, 0.0],
            [30.0, 0.0],
            [64, 64],
            true,
        )
        .unwrap();
        let snapped_points = transform_selection_outline(&selection, snapped);
        assert!(
            snapped_points
                .iter()
                .all(|point| { point.iter().all(|value| (0.0..=64.0).contains(value)) })
        );

        let moved = selection_transform_matrix(
            SelectionTransformKind::Move,
            &selection,
            [20.0, 20.0],
            [100.0, 100.0],
            [64, 64],
            false,
        )
        .unwrap();
        assert_eq!(moved[4..], [34.0, 34.0]);
        assert!(
            selection_transform_matrix(
                SelectionTransformKind::Rotate,
                &selection,
                [20.0, 0.0],
                [f64::NAN, 0.0],
                [64, 64],
                false,
            )
            .is_none()
        );
    }

    #[test]
    fn selection_transform_handles_have_stable_high_dpi_hit_targets() {
        let selection = Selection::new(
            paint_document::editing::SelectionKind::Rectangle,
            vec![[10.0, 12.0], [40.0, 36.0]],
        )
        .unwrap();
        let mapping =
            CanvasMapping::for_document([1200, 900], [64.0, 64.0], [0.0, 0.0, 1200.0, 900.0])
                .unwrap()
                .navigated(1.5, [17.0, -9.0])
                .unwrap();
        let [[scale_x, scale_y], [rotate_x, rotate_y]] =
            selection_transform_handles(mapping, &selection, 2.0).unwrap();
        assert_eq!(
            selection_transform_handle_at(mapping, &selection, [scale_x, scale_y], 2.0),
            Some(SelectionTransformKind::Scale)
        );
        assert_eq!(
            selection_transform_handle_at(mapping, &selection, [rotate_x, rotate_y], 2.0),
            Some(SelectionTransformKind::Rotate)
        );
        assert_eq!(
            selection_transform_handle_at(mapping, &selection, [scale_x + 24.1, scale_y], 2.0,),
            None,
            "high-DPI hit targets are measured in physical pixels"
        );
        assert!(selection_transform_handles(mapping, &selection, f32::NAN).is_none());
    }

    #[test]
    fn selected_artwork_copy_action_is_named_and_selection_gated_in_accesskit() {
        let context = egui::Context::default();
        crate::ui_tokens::install(&context);
        context.enable_accesskit();
        let mut actions = Vec::new();
        let mut focus_rename = false;
        let output = context.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                layer_actions_menu(
                    ui,
                    LayerMenuTarget {
                        id: 7,
                        layer_count: 2,
                        layer_index: 1,
                        emit_test_markers: false,
                        name: "Ink".into(),
                        visible: true,
                        locked: false,
                        selected: true,
                        has_selection: true,
                        opacity: 255,
                        blend: paint_document::Blend::Normal,
                    },
                    &mut actions,
                    &mut focus_rename,
                );
            });
        });
        let tree = output
            .platform_output
            .accesskit_update
            .expect("the layer actions remain exposed to AccessKit");
        let nodes = tree
            .nodes
            .iter()
            .map(|(_, node)| format!("{node:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            nodes.contains("Copy selected pixels to new layer"),
            "selection copy is missing from the keyboard/screen-reader action list: {nodes}"
        );
        assert!(
            nodes.contains("Mask actions are in Selected layer settings."),
            "layer Actions must direct keyboard and screen-reader users to the contextual mask controls: {nodes}"
        );
        assert!(
            nodes.contains("role: Button"),
            "selection copy must be a semantic button: {nodes}"
        );
        assert!(
            actions.is_empty(),
            "rendering the menu must not mutate artwork"
        );
    }

    #[test]
    fn selected_layer_mask_controls_are_named_accesskit_actions() {
        let context = egui::Context::default();
        crate::ui_tokens::install(&context);
        context.style_mut(|style| style.animation_time = 0.0);
        context.enable_accesskit();
        let mut project = Engine::new(32, 32, 300).unwrap();
        let layer_id = project.state().selected;
        let mut actions = Vec::new();
        let output = context.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                selected_layer_settings(ui, &mut project, &mut actions, false, None);
            });
        });
        let labels = output
            .platform_output
            .accesskit_update
            .expect("layer settings emit AccessKit semantics")
            .nodes
            .iter()
            .map(|(_, node)| format!("{node:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(labels.contains("Add white layer mask"), "{labels}");
        assert!(labels.contains("Selected layer name"), "{labels}");
        assert!(
            labels.contains("role: TextInput"),
            "layer renaming must be keyboard editable: {labels}"
        );

        project.add_layer_mask(layer_id).unwrap();
        let output = context.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                selected_layer_settings(ui, &mut project, &mut actions, false, None);
            });
        });
        let labels = output
            .platform_output
            .accesskit_update
            .expect("masked layer settings retain AccessKit semantics")
            .nodes
            .iter()
            .map(|(_, node)| format!("{node:?}"))
            .collect::<Vec<_>>()
            .join("\n");
        for label in [
            "Edit layer mask with brush",
            "Layer mask enabled",
            "Invert layer mask",
            "Clear layer mask to white",
            "Remove layer mask",
        ] {
            assert!(
                labels.contains(label),
                "{label} missing from the tree: {labels}"
            );
        }
        assert!(
            labels.contains("role: CheckBox"),
            "mask enabled state must use checkbox semantics: {labels}"
        );
        assert!(
            actions.is_empty(),
            "rendering mask controls must not mutate artwork"
        );
    }

    #[test]
    fn quick_brush_preset_switch_updates_real_settings_and_keeps_the_color() {
        let mut brush = Brush::preset(BrushKind::Round);
        brush.color = [102, 44, 212];
        activate_brush_preset(&mut brush, BrushKind::Ink);
        assert_eq!(brush.kind, BrushKind::Ink);
        assert_eq!(brush.size, 8.0);
        assert_eq!(brush.hardness, 1.0);
        assert_eq!(brush.color, [102, 44, 212]);
        assert!(brush.validate());

        activate_brush_preset(&mut brush, BrushKind::Eraser);
        assert_eq!(brush.kind, BrushKind::Eraser);
        assert_eq!(brush.color, [102, 44, 212]);
        assert!(brush.validate());
    }

    #[test]
    fn lasso_capacity_does_not_reject_subthreshold_motion() {
        let mut points = vec![[0.0, 0.0]; paint_document::editing::MAX_SELECTION_POINTS];
        assert_eq!(
            append_lasso_point(&mut points, [1.0, 0.0]),
            LassoAppend::Unchanged
        );
        assert_eq!(points.len(), paint_document::editing::MAX_SELECTION_POINTS);
    }

    #[test]
    fn native_save_path_is_not_confused_by_image_export_path() {
        assert_eq!(
            native_project_path(Path::new("artwork.png")),
            PathBuf::from("artwork.rpl")
        );
        assert_eq!(
            native_project_path(Path::new("artwork")),
            PathBuf::from("artwork.rpl")
        );
    }

    #[test]
    fn recent_artwork_search_matches_filenames_case_insensitively_and_trims_query() {
        let path = Path::new("/work/Neon Alley.rpl");
        assert!(recent_project_matches(path, ""));
        assert!(recent_project_matches(path, " neon "));
        assert!(recent_project_matches(path, "RPL"));
        assert!(!recent_project_matches(path, "portrait"));
    }

    #[test]
    fn recent_artwork_gallery_accounts_for_card_insets_at_each_breakpoint() {
        for (available, item_count, expected_columns) in
            [(420.0, 1, 1), (800.0, 2, 2), (1280.0, 3, 3), (1920.0, 4, 4)]
        {
            let (columns, card_width) = recent_gallery_layout(available, item_count);
            assert_eq!(columns, expected_columns, "viewport width {available}");
            assert!((180.0..=476.0).contains(&card_width));
            let total = columns as f32 * (card_width + 24.0) + 14.0 * (columns - 1) as f32;
            assert!(total <= available + 0.1, "cards overflow {available}px");
        }
    }

    #[test]
    fn home_gallery_adds_a_real_open_action_only_to_an_unfiltered_partial_row() {
        assert!(home_open_card_needed(3, 4, true));
        assert!(!home_open_card_needed(4, 4, true));
        assert!(!home_open_card_needed(3, 4, false));
        assert!(!home_open_card_needed(0, 4, true));
        assert_eq!(recent_gallery_layout(1920.0, 3).0, 3);
        assert_eq!(recent_gallery_layout(1920.0, 4).0, 4);
    }

    #[test]
    fn document_format_grid_reflows_without_overflow_from_compact_to_wide_dialogs() {
        for (available, expected_columns) in [(260.0, 1), (480.0, 2), (680.0, 3), (848.0, 4)] {
            let (columns, card_width) = document_format_grid(available);
            assert_eq!(columns, expected_columns, "dialog width {available}");
            assert!((108.0..=190.0).contains(&card_width));
            let total = columns as f32 * card_width + 12.0 * (columns - 1) as f32;
            assert!(total <= available + 0.1, "cards overflow {available}px");
        }
    }

    #[test]
    fn document_format_cards_compact_for_short_viewports() {
        assert_eq!(document_format_card_height(480.0), 112.0);
        assert_eq!(document_format_card_height(560.0), 112.0);
        assert_eq!(document_format_card_height(561.0), 132.0);
        assert_eq!(document_format_card_height(800.0), 132.0);
        assert_eq!(document_format_card_height(f32::NAN), 132.0);

        // The narrow dialog's three rows now fit within its initial viewport,
        // including both row gaps and the short heading/subtitle block.
        let grid_height = 3.0 * document_format_card_height(480.0) + 2.0 * 7.0;
        assert!(grid_height + 88.0 <= 448.0);
    }

    #[test]
    fn format_cards_use_distinct_visual_cues_and_true_page_aspects() {
        let labels = [
            "Portrait",
            "Landscape",
            "Square",
            "A4 Print",
            "Comic Page",
            "Full HD",
            "Custom",
        ];
        let kinds = labels.map(format_illustration);
        for left in 0..kinds.len() {
            for right in left + 1..kinds.len() {
                assert_ne!(
                    kinds[left], kinds[right],
                    "{} and {} need distinct art",
                    labels[left], labels[right]
                );
            }
        }
        let box_size = egui::vec2(72.0, 62.0);
        let portrait = fit_paper_to_box(box_size, 1800.0, 2400.0);
        let landscape = fit_paper_to_box(box_size, 2400.0, 1800.0);
        let square = fit_paper_to_box(box_size, 2048.0, 2048.0);
        assert!(portrait.x < portrait.y);
        assert!(landscape.x > landscape.y);
        assert!((square.x - square.y).abs() < 0.01);
        assert_eq!(
            fit_paper_to_box(box_size, f32::NAN, 0.0),
            egui::vec2(62.0, 62.0)
        );
        assert_eq!(kinds[0], FormatIllustration::Portrait);
    }

    #[test]
    fn recovery_labels_hide_internal_numeric_identifiers() {
        assert_eq!(
            recovery_checkpoint_label(Path::new("recovery-visual-checkpoint.rpl"), 0),
            "Visual checkpoint"
        );
        assert_eq!(
            recovery_checkpoint_label(Path::new("recovery-1792972309-473412.rpl"), 0),
            "Artwork checkpoint · Most recent"
        );
        assert_eq!(
            recovery_checkpoint_label(Path::new("recovery-1792972309-473412.rpl"), 1),
            "Artwork checkpoint · 2"
        );
    }

    #[test]
    fn recovery_manager_identifies_which_durable_source_can_be_restored() {
        assert_eq!(
            recovery_source_label(true, true, true),
            "Snapshot available"
        );
        assert_eq!(
            recovery_source_label(false, true, false),
            "Journal checkpoint · validated on recovery"
        );
        assert_eq!(
            recovery_source_label(false, false, true),
            "Backup checkpoint · validated on recovery"
        );
        assert_eq!(
            recovery_source_label(false, false, false),
            "Recovery data unavailable"
        );
    }

    #[test]
    fn home_stacks_secondary_panel_on_narrow_and_wide_displays() {
        assert!(home_sections_stacked(640.0));
        assert!(!home_sections_stacked(1280.0));
        assert!(home_sections_stacked(1920.0));
    }

    #[test]
    fn medium_home_columns_reserve_space_for_recovery_and_draft_controls() {
        for available in [1018.0, 1248.0, 1568.0] {
            let (recent, support) = home_horizontal_section_widths(available);
            assert!(recent >= 600.0, "recent gallery too narrow at {available}");
            assert!((320.0..=420.0).contains(&support));
            assert!(recent + support + 24.0 <= available - 32.0 + f32::EPSILON);
        }
    }

    #[test]
    fn home_hero_reserves_more_space_for_real_art_and_adapts_to_narrow_windows() {
        assert_eq!(home_hero_height(640.0), 280.0);
        assert_eq!(home_hero_height(1280.0), 340.0);
    }

    #[test]
    fn recent_artwork_previews_leave_room_for_project_details() {
        assert_eq!(recent_artwork_preview_height(180.0), 128.0);
        assert!((recent_artwork_preview_height(360.0) - 172.8).abs() < 0.01);
        assert_eq!(recent_artwork_preview_height(500.0), 176.0);
    }

    #[test]
    fn quick_document_cards_fit_narrow_normal_and_wide_home_layouts() {
        for (width, expected) in [
            (360.0, 1),
            (640.0, 2),
            (1024.0, 3),
            (1280.0, 5),
            (1840.0, 5),
        ] {
            let (columns, card_width) = quick_document_card_layout(width);
            assert_eq!(columns, expected);
            assert!((172.0..=410.0).contains(&card_width));
            assert!(columns as f32 * card_width + 12.0 * (columns - 1) as f32 <= width + 0.1);
        }
    }
}
