//! Regression tests for Phase B1 sparse 256px brush optimizations,
//! zero-allocation sparse compositing, and minimal undo/redo dirty tracking.
use paint_document::{
    Blend, Engine, Layer, StrokeMode, TILE, TILE_BYTES,
    brush::{Brush, BrushKind},
};
use paint_input::{Buttons, Tool};
use paint_stroke::{StrokeCommand as C, StrokeId, StrokeSample, coordinates::DocumentPoint};
use std::sync::Arc;

fn sample(x: f64, y: f64, pressure: f32, time_ms: u64, eraser: bool) -> StrokeSample {
    StrokeSample {
        source_counter: None,
        pointer_id: 1,
        tool: Tool::Pen,
        position_client_px: [x, y],
        position_document: DocumentPoint([x, y]),
        pressure: Some(pressure),
        tilt_degrees: [Some(12.0), Some(-8.0)],
        buttons: Buttons {
            primary: true,
            eraser,
            ..Buttons::default()
        },
        source_time_ms: time_ms,
        time_ms,
    }
}

#[test]
fn sparse_active_paint_and_eraser_composite_into_matches_composite_tile() {
    let mut engine = Engine::new(512, 512, 300).unwrap();
    engine
        .edit(|state| {
            state.background = None;
            let mut lower = vec![0; TILE_BYTES];
            for pixel in lower.chunks_exact_mut(4) {
                pixel.copy_from_slice(&[40, 120, 200, 255]);
            }
            state.layers.push(Layer {
                id: 2,
                name: "Lower".into(),
                visible: true,
                locked: false,
                opacity: 255,
                blend: Blend::Normal,
                mask: None,
                vector_paths: Vec::new(),
                tiles: [((3, 3), Arc::new(lower))].into_iter().collect(),
            });
            Ok(())
        })
        .unwrap();

    for opacity in [1.0, 0.73] {
        let mut brush = Brush::preset(BrushKind::Round);
        brush.size = 256.0;
        brush.opacity = opacity;
        brush.flow = 0.8;
        brush.hardness = 0.85;
        brush.color = [240, 180, 32];
        engine.brush = brush;

        engine
            .apply_with_mode(
                &C::BeginStroke {
                    stroke_id: StrokeId(1),
                    sample: sample(224.0, 224.0, 0.9, 0, false),
                },
                StrokeMode::Paint,
            )
            .unwrap();
        let mut scratch = vec![0xAA; TILE_BYTES];
        for key in [(2, 2), (3, 3), (4, 4)] {
            let expected = engine.composite_tile(key);
            engine.composite_tile_into(key, &mut scratch);
            assert_eq!(scratch, expected, "composite_tile_into mismatch at {key:?}");
        }
        engine.cancel_all();
    }

    // Active Eraser on a sparse empty top layer must not alter the lower layer.
    let mut eraser = Brush::preset(BrushKind::Eraser);
    eraser.size = 256.0;
    engine.brush = eraser;
    let before = engine.composite_tile((3, 3));
    engine
        .apply_with_mode(
            &C::BeginStroke {
                stroke_id: StrokeId(2),
                sample: sample(224.0, 224.0, 1.0, 10, true),
            },
            StrokeMode::Paint,
        )
        .unwrap();
    let during = engine.composite_tile((3, 3));
    assert_eq!(during, before);
    engine.cancel_all();
}

#[test]
fn undo_and_redo_damage_only_changed_tiles_on_large_sparse_canvas() {
    let mut engine = Engine::new(2048, 2048, 300).unwrap();
    engine.take_damage();
    let total_tiles = (2048 / TILE * (2048 / TILE)) as usize;

    let mut brush = Brush::preset(BrushKind::Round);
    brush.size = 256.0;
    brush.pressure_size = false;
    engine.brush = brush;

    engine
        .apply_with_mode(
            &C::BeginStroke {
                stroke_id: StrokeId(10),
                sample: sample(512.0, 512.0, 1.0, 0, false),
            },
            StrokeMode::Paint,
        )
        .unwrap();
    engine
        .apply_with_mode(
            &C::CommitStroke {
                stroke_id: StrokeId(10),
                sample: sample(560.0, 512.0, 1.0, 16, false),
            },
            StrokeMode::Paint,
        )
        .unwrap();
    let stroke_damage = engine.take_damage();
    assert!(!stroke_damage.is_empty());
    assert!(stroke_damage.len() < total_tiles / 10);

    assert!(engine.undo());
    let undo_damage = engine.take_damage();
    assert_eq!(
        undo_damage, stroke_damage,
        "undo should dirty only the tiles changed by the undone stroke"
    );

    assert!(engine.redo());
    let redo_damage = engine.take_damage();
    assert_eq!(
        redo_damage, stroke_damage,
        "redo should dirty only the tiles changed by the redone stroke"
    );
}

#[test]
fn zero_flow_and_zero_opacity_preserve_sparse_canvas_without_damage() {
    let mut engine = Engine::new(512, 512, 300).unwrap();
    engine.take_damage();

    let mut brush = Brush::preset(BrushKind::Round);
    brush.size = 256.0;
    brush.flow = 0.0;
    engine.brush = brush;
    engine
        .apply_with_mode(
            &C::BeginStroke {
                stroke_id: StrokeId(20),
                sample: sample(256.0, 256.0, 1.0, 0, false),
            },
            StrokeMode::Paint,
        )
        .unwrap();
    assert!(engine.take_damage().is_empty());
    engine.cancel_all();

    let mut zero_op = Brush::preset(BrushKind::Round);
    zero_op.size = 256.0;
    zero_op.opacity = 0.0;
    engine.brush = zero_op;
    let before = engine.composite_tile((4, 4));
    engine
        .apply_with_mode(
            &C::BeginStroke {
                stroke_id: StrokeId(21),
                sample: sample(256.0, 256.0, 1.0, 8, false),
            },
            StrokeMode::Paint,
        )
        .unwrap();
    let during = engine.composite_tile((4, 4));
    assert_eq!(during, before);
    engine.cancel_all();
}

#[test]
fn non_normal_layer_blends_and_textured_brushes_match_composite_into() {
    for blend in [Blend::Multiply, Blend::Screen, Blend::Overlay] {
        let mut engine = Engine::new(256, 256, 300).unwrap();
        engine
            .edit(|state| {
                state.background = None;
                state.layers[0].opacity = 180;
                state.layers[0].blend = blend;
                let mut lower = vec![0; TILE_BYTES];
                for pixel in lower.chunks_exact_mut(4) {
                    pixel.copy_from_slice(&[120, 160, 210, 255]);
                }
                state.layers.push(Layer {
                    id: 2,
                    name: "Backdrop".into(),
                    visible: true,
                    locked: false,
                    opacity: 255,
                    blend: Blend::Normal,
                    mask: None,
                    vector_paths: Vec::new(),
                    tiles: [((1, 1), Arc::new(lower))].into_iter().collect(),
                });
                Ok(())
            })
            .unwrap();

        for kind in [
            BrushKind::Calligraphy,
            BrushKind::Pencil,
            BrushKind::Textured,
            BrushKind::Wash,
        ] {
            let mut brush = Brush::preset(kind);
            brush.size = 128.0;
            brush.opacity = 0.72;
            brush.tilt = true;
            brush.color = [220, 90, 40];
            engine.brush = brush;
            engine
                .apply_with_mode(
                    &C::BeginStroke {
                        stroke_id: StrokeId(30),
                        sample: sample(96.0, 96.0, 0.85, 0, false),
                    },
                    StrokeMode::Paint,
                )
                .unwrap();
            let expected = engine.composite_tile((1, 1));
            let mut scratch = vec![0x55; TILE_BYTES];
            engine.composite_tile_into((1, 1), &mut scratch);
            assert_eq!(scratch, expected, "mismatch for {blend:?} / {kind:?}");
            engine.cancel_all();
        }
    }
}
