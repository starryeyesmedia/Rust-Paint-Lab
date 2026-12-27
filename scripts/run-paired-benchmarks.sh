#!/usr/bin/env bash
set -euo pipefail

BASELINE_SHA="${1:-d8b9a916a9570a04209c8b2eb3c29f2779315a4b}"
OUT_DIR="${2:-target/bench-results}"
mkdir -p "$OUT_DIR"

rustc -Vv > "$OUT_DIR/env.txt"
(lscpu 2>/dev/null | head -n 20 || uname -a) >> "$OUT_DIR/env.txt"

echo "Running candidate release-mode benchmarks at $(git rev-parse HEAD)..."
cargo run --release --locked -p paint-document --example brush_latency -- --trials 5     > "$OUT_DIR/candidate-brush-latency.txt"
cargo run --release --locked -p paint-document --example brush_bench_expanded     > "$OUT_DIR/candidate-brush-expanded.txt"
BP_BENCH_SAMPLES=15 cargo test -p paint-document --test large_brush_performance --release -- --ignored --nocapture     > "$OUT_DIR/candidate-large-brush-perf.txt"

echo "Running paired baseline release-mode benchmarks at $BASELINE_SHA..."
WORKTREE="$(mktemp -d)"
trap 'git worktree remove --force "$WORKTREE" >/dev/null 2>&1 || true' EXIT
git worktree add --detach "$WORKTREE" "$BASELINE_SHA"
(cd "$WORKTREE" && cargo run --release --locked -p paint-document --example brush_latency -- --trials 5)     > "$OUT_DIR/baseline-brush-latency.txt"

echo "Paired benchmark results written to $OUT_DIR"
