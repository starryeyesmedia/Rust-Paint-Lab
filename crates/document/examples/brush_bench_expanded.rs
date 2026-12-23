//! Expanded deterministic brush performance and allocation benchmark suite.
//!
//! Run in release mode with:
//! `cargo run --release --locked -p paint-document --example brush_bench_expanded`
//!
//! Covers all currently supported brush sizes (16, 64, 128, and the maximum
//! validated size of 256 px per `Brush::validate()`), empty/sparse/dense
//! canvases, single-layer and multilayer documents, short/long/overlapping/
//! pressure-sensitive strokes, tile-boundary crossings, undo/redo latency and
//! dirty-tile counts, and cold-start vs warmed-cache measurements.
//!
//! Note: 512 px and 1024 px brushes are intentionally not executed here because
//! `Brush::validate()` enforces `1.0..=256.0`; they are documented in the
//! benchmark report as unsupported until the engine cap is raised.
use paint_document::{
    Blend, Engine, Layer, State, StrokeMode, TILE, TILE_BYTES,
    brush::{Brush, BrushKind},
};
use paint_input::{Buttons, Tool};
use paint_stroke::{StrokeCommand as C, StrokeId, StrokeSample, coordinates::DocumentPoint};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const DOC: u32 = 4096;
const WARM_TRIALS: usize = 5;

struct CountingAllocator;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static REQUESTED_BYTES: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static TRACKING: AtomicBool = AtomicBool::new(false);

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

// SAFETY: Delegates directly to `System` with identical pointer/layout contracts.
// Counters use lock-free atomics and never allocate.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` is supplied by Rust's global allocator contract.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            if TRACKING.load(Ordering::Relaxed) {
                ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
                REQUESTED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
            }
            let live = LIVE_BYTES
                .fetch_add(layout.size(), Ordering::Relaxed)
                .saturating_add(layout.size());
            update_peak(live);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` come from this allocator.
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `ptr`, `layout`, and `new_size` satisfy `GlobalAlloc::realloc`.
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            if TRACKING.load(Ordering::Relaxed) {
                ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
                REQUESTED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
            }
            let current = LIVE_BYTES.load(Ordering::Relaxed);
            let updated = current
                .saturating_sub(layout.size())
                .saturating_add(new_size);
            LIVE_BYTES.store(updated, Ordering::Relaxed);
            update_peak(updated);
        }
        next
    }
}

fn update_peak(live: usize) {
    let mut prev = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    while live > prev {
        match PEAK_LIVE_BYTES.compare_exchange_weak(
            prev,
            live,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
}

fn reset_alloc_window() -> usize {
    ALLOCATIONS.store(0, Ordering::Relaxed);
    REQUESTED_BYTES.store(0, Ordering::Relaxed);
    let live = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_LIVE_BYTES.store(live, Ordering::Relaxed);
    TRACKING.store(true, Ordering::Relaxed);
    live
}

fn finish_alloc_window(base_live: usize) -> (u64, u64, usize) {
    TRACKING.store(false, Ordering::Relaxed);
    let allocs = ALLOCATIONS.load(Ordering::Relaxed);
    let bytes = REQUESTED_BYTES.load(Ordering::Relaxed);
    let peak_delta = PEAK_LIVE_BYTES
        .load(Ordering::Relaxed)
        .saturating_sub(base_live);
    (allocs, bytes, peak_delta)
}

#[derive(Clone, Copy)]
enum Density {
    Empty,
    Sparse,
    Dense,
}

impl Density {
    fn name(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Sparse => "sparse",
            Self::Dense => "dense",
        }
    }
}

#[derive(Clone, Copy)]
enum Workload {
    ShortStroke,
    LongStroke,
    OverlappingStrokes,
    TileBoundaryCross,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::ShortStroke => "short",
            Self::LongStroke => "long",
            Self::OverlappingStrokes => "overlapping",
            Self::TileBoundaryCross => "tile_boundary",
        }
    }
}

struct Scenario {
    name: &'static str,
    size: f64,
    kind: BrushKind,
    mode: StrokeMode,
    density: Density,
    layers: usize,
    workload: Workload,
    pressure: bool,
}

fn make_tile(color: [u8; 4]) -> Arc<Vec<u8>> {
    let mut bytes = vec![0; TILE_BYTES];
    for px in bytes.chunks_exact_mut(4) {
        px.copy_from_slice(&color);
    }
    Arc::new(bytes)
}

fn build_state(density: Density, layers: usize) -> Result<State, Box<dyn std::error::Error>> {
    let mut state = State::new(DOC, DOC, 300)?;
    state.background = None;
    for id in 2..=layers {
        state.layers.push(Layer {
            id: id as u64,
            name: format!("Layer {id}"),
            visible: true,
            locked: false,
            opacity: 255,
            blend: Blend::Normal,
            mask: None,
            vector_paths: Vec::new(),
            tiles: Default::default(),
        });
    }
    match density {
        Density::Empty => {}
        Density::Sparse => {
            // One populated tile on a lower layer (or active layer if single-layer)
            let target = if layers > 1 { 1 } else { 0 };
            state.layers[target]
                .tiles
                .insert((32, 32), make_tile([200, 48, 32, 255]));
        }
        Density::Dense => {
            for (idx, layer) in state.layers.iter_mut().enumerate() {
                let tile = make_tile(if idx == 0 {
                    [180, 40, 96, 255]
                } else {
                    [32, 96, 180, 255]
                });
                for ty in 24..40 {
                    for tx in 20..44 {
                        layer.tiles.insert((tx, ty), Arc::clone(&tile));
                    }
                }
            }
        }
    }
    state.validate()?;
    Ok(state)
}

fn make_sample(x: f64, y: f64, idx: usize, pressure: bool, eraser: bool) -> StrokeSample {
    let p = if pressure {
        Some((0.25 + ((idx % 8) as f32) * 0.1).min(1.0))
    } else {
        None
    };
    StrokeSample {
        source_counter: None,
        pointer_id: 1,
        tool: if pressure { Tool::Pen } else { Tool::Mouse },
        position_client_px: [x, y],
        position_document: DocumentPoint([x, y]),
        pressure: p,
        tilt_degrees: if pressure {
            [Some(14.0), Some(-10.0)]
        } else {
            [None, None]
        },
        buttons: Buttons {
            primary: true,
            eraser,
            ..Buttons::default()
        },
        source_time_ms: ((idx as u128 * 1000) / 240) as u64,
        time_ms: ((idx as u128 * 1000) / 240) as u64,
    }
}

fn percentile(values: &[Duration], p: f64) -> Duration {
    if values.is_empty() {
        return Duration::ZERO;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

struct TrialStats {
    apply: Vec<Duration>,
    composite: Vec<Duration>,
    total_stroke: Duration,
    undo_redo: Duration,
    undo_damage_tiles: usize,
    allocs: u64,
    requested_bytes: u64,
    peak_live_delta: usize,
    digest: u64,
}

fn run_once(scenario: &Scenario, state: &State) -> Result<TrialStats, Box<dyn std::error::Error>> {
    let mut engine = Engine::from_state(state.clone())?;
    let mut brush = Brush::preset(scenario.kind);
    brush.size = scenario.size;
    brush.spacing = 0.15;
    brush.pressure_size = scenario.pressure;
    brush.pressure_opacity = scenario.pressure;
    brush.color = [245, 210, 30];
    engine.brush = brush;
    engine.take_damage();

    let (stroke_count, events_per_stroke, step_x, step_y) = match scenario.workload {
        Workload::ShortStroke => (1usize, 16usize, 4.0, 0.0),
        Workload::LongStroke => (1, 128, 4.0, 0.0),
        Workload::OverlappingStrokes => (3, 32, 4.0, 0.0),
        Workload::TileBoundaryCross => (1, 64, 5.5, 5.5),
    };

    let eraser = scenario.kind == BrushKind::Eraser;
    let mut apply = Vec::new();
    let mut composite = Vec::new();
    let mut touched = BTreeSet::new();
    let mut scratch = vec![0; TILE_BYTES];

    let base_live = reset_alloc_window();
    let stroke_start = Instant::now();
    for pass in 0..stroke_count {
        let id = StrokeId((pass + 1) as u64);
        let start_x = 1664.0;
        let start_y = 2048.0 + (pass as f64) * 2.0;
        let first = make_sample(start_x, start_y, 0, scenario.pressure, eraser);
        let t0 = Instant::now();
        engine.apply_with_mode(
            &C::BeginStroke {
                stroke_id: id,
                sample: first,
            },
            scenario.mode,
        )?;
        apply.push(t0.elapsed());
        let damage = engine.take_damage();
        touched.extend(damage.iter().copied());
        let c0 = Instant::now();
        for key in damage {
            engine.composite_tile_into(key, &mut scratch);
        }
        composite.push(c0.elapsed());

        for idx in 1..=events_per_stroke {
            let s = make_sample(
                start_x + step_x * idx as f64,
                start_y + step_y * idx as f64,
                idx,
                scenario.pressure,
                eraser,
            );
            let t0 = Instant::now();
            engine.apply_with_mode(
                &C::UpdateStroke {
                    stroke_id: id,
                    sample: s,
                },
                scenario.mode,
            )?;
            apply.push(t0.elapsed());
            let damage = engine.take_damage();
            touched.extend(damage.iter().copied());
            let c0 = Instant::now();
            for key in damage {
                engine.composite_tile_into(key, &mut scratch);
            }
            composite.push(c0.elapsed());
        }

        let end = make_sample(
            start_x + step_x * (events_per_stroke + 1) as f64,
            start_y + step_y * (events_per_stroke + 1) as f64,
            events_per_stroke + 1,
            scenario.pressure,
            eraser,
        );
        let t0 = Instant::now();
        engine.apply_with_mode(
            &C::CommitStroke {
                stroke_id: id,
                sample: end,
            },
            scenario.mode,
        )?;
        apply.push(t0.elapsed());
        let damage = engine.take_damage();
        touched.extend(damage.iter().copied());
        let c0 = Instant::now();
        for key in damage {
            engine.composite_tile_into(key, &mut scratch);
        }
        composite.push(c0.elapsed());
    }
    let total_stroke = stroke_start.elapsed();
    let (allocs, requested_bytes, peak_live_delta) = finish_alloc_window(base_live);

    let u0 = Instant::now();
    let _ = engine.undo();
    let undo_damage = engine.take_damage();
    let undo_damage_tiles = undo_damage.len();
    for key in undo_damage {
        engine.composite_tile_into(key, &mut scratch);
    }
    let _ = engine.redo();
    for key in engine.take_damage() {
        engine.composite_tile_into(key, &mut scratch);
    }
    let undo_redo = u0.elapsed();

    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for key in &touched {
        engine.composite_tile_into(*key, &mut scratch);
        for &b in &scratch {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    Ok(TrialStats {
        apply,
        composite,
        total_stroke,
        undo_redo,
        undo_damage_tiles,
        allocs,
        requested_bytes,
        peak_live_delta,
        digest: hash,
    })
}

fn run_scenario(scenario: &Scenario) -> Result<(), Box<dyn std::error::Error>> {
    let state = build_state(scenario.density, scenario.layers)?;
    let cold = run_once(scenario, &state)?;
    let mut warm_apply = Vec::new();
    let mut warm_comp = Vec::new();
    let mut warm_total = Vec::new();
    let mut warm_undo = Vec::new();
    for _ in 0..WARM_TRIALS {
        let trial = run_once(scenario, &state)?;
        if trial.digest != cold.digest {
            return Err(format!("non-deterministic digest in {}", scenario.name).into());
        }
        warm_apply.extend(trial.apply);
        warm_comp.extend(trial.composite);
        warm_total.push(trial.total_stroke);
        warm_undo.push(trial.undo_redo);
    }
    println!(
        "bench name={} size={} density={} layers={} workload={} pressure={} cold_total_ms={:.3} warm_total_med_ms={:.3} apply_p50/p95/p99_us={:.2}/{:.2}/{:.2} comp_p50/p95/p99_us={:.2}/{:.2}/{:.2} undo_redo_med_us={:.2} undo_dirty_tiles={} allocs={} req_kib={} peak_delta_kib={} digest={:016x}",
        scenario.name,
        scenario.size,
        scenario.density.name(),
        scenario.layers,
        scenario.workload.name(),
        scenario.pressure,
        cold.total_stroke.as_secs_f64() * 1000.0,
        percentile(&warm_total, 0.50).as_secs_f64() * 1000.0,
        percentile(&warm_apply, 0.50).as_nanos() as f64 / 1000.0,
        percentile(&warm_apply, 0.95).as_nanos() as f64 / 1000.0,
        percentile(&warm_apply, 0.99).as_nanos() as f64 / 1000.0,
        percentile(&warm_comp, 0.50).as_nanos() as f64 / 1000.0,
        percentile(&warm_comp, 0.95).as_nanos() as f64 / 1000.0,
        percentile(&warm_comp, 0.99).as_nanos() as f64 / 1000.0,
        percentile(&warm_undo, 0.50).as_nanos() as f64 / 1000.0,
        cold.undo_damage_tiles,
        cold.allocs,
        cold.requested_bytes / 1024,
        cold.peak_live_delta / 1024,
        cold.digest,
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("brush_bench_expanded max_validated_brush_px=256 canvas={DOC}x{DOC} tile={TILE}");
    for size in [16.0, 64.0, 128.0, 256.0] {
        for density in [Density::Empty, Density::Sparse, Density::Dense] {
            run_scenario(&Scenario {
                name: "paint_matrix",
                size,
                kind: BrushKind::Round,
                mode: StrokeMode::Paint,
                density,
                layers: 4,
                workload: Workload::LongStroke,
                pressure: true,
            })?;
        }
    }
    for (name, kind, mode) in [
        ("sparse_256_eraser", BrushKind::Eraser, StrokeMode::Paint),
        ("sparse_256_smudge", BrushKind::Round, StrokeMode::Smudge),
        (
            "sparse_256_mixer",
            BrushKind::Round,
            StrokeMode::ColorMix { strength: 0.55 },
        ),
    ] {
        run_scenario(&Scenario {
            name,
            size: 256.0,
            kind,
            mode,
            density: Density::Sparse,
            layers: 4,
            workload: Workload::LongStroke,
            pressure: true,
        })?;
    }
    for (name, layers, workload, pressure) in [
        ("single_layer_short", 1, Workload::ShortStroke, false),
        (
            "multilayer_overlapping",
            4,
            Workload::OverlappingStrokes,
            true,
        ),
        ("tile_boundary_diag", 4, Workload::TileBoundaryCross, true),
    ] {
        run_scenario(&Scenario {
            name,
            size: 256.0,
            kind: BrushKind::Round,
            mode: StrokeMode::Paint,
            density: Density::Sparse,
            layers,
            workload,
            pressure,
        })?;
    }
    Ok(())
}
