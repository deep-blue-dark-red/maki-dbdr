#!/usr/bin/env python3
"""Build a renormalized, weighted aggregate capability score from Epoch AI data.

Method
  1. Renormalize each score from its benchmark's chance baseline to its ceiling,
     so 0 = chance and 1 = achievable ceiling across heterogeneous benchmarks.
  2. Fit u_ij = d_j + a_j * theta_i by alternating least squares over OBSERVED
     cells only. Missing evaluations are never imputed; theta_i is estimated from
     whatever benchmarks that model was actually run on, adjusted for each
     benchmark's difficulty d_j and discrimination a_j.
  3. Weight benchmarks by discrimination, non-saturation and coverage.
  4. Shrink low-coverage models toward the population mean by their precision.
  5. Bootstrap over benchmarks for confidence intervals, and affine-anchor the
     scale to two reference models so scores stay comparable across refreshes.

Source: Epoch AI, 'Capabilities & benchmarking' (CC BY 4.0). Credit Epoch AI
and the original benchmark creators when reusing results.
"""

import argparse
import csv
import json
import math
import random
import statistics
import sys
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

DEFAULT_DATA = Path("/tmp/maki/epoch")
DEFAULT_OUT = Path("/tmp/maki/epoch_aggregate")
EPOCH_SUBDIR = "epoch_capabilities_index"
MATRIX_FILE = "processed_data_for_eci.csv"
METADATA_FILE = "benchmark_metadata.csv"
ECI_FILE = "eci_scores.csv"
ITERATIONS = 30
BOOTSTRAP = 200
SEED = 20261112
SHRINK = 0.25
MIN_BENCHMARKS = 3
MIN_MODELS_PER_BENCHMARK = 3
SATURATION_MARGIN = 0.02
CI_LEVEL = 0.90
EPSILON = 1e-12

ANCHOR_LOW_MODEL = "Claude 3.5 Sonnet"
ANCHOR_LOW_VALUE = 130.0
ANCHOR_HIGH_MODEL = "GPT-5"
ANCHOR_HIGH_VALUE = 150.0

EPILOG = """Attribution: data from Epoch AI, 'Capabilities & benchmarking',
https://epoch.ai/benchmarks (CC BY 4.0). Credit Epoch AI and each benchmark's
original creators. This script is an independent aggregate, not Epoch's ECI."""


def read_csv(path):
    with path.open(newline="", encoding="utf-8") as handle:
        return list(csv.DictReader(handle))


def load_matrix(data_dir, exclude):
    metadata = {row["benchmark"]: row for row in read_csv(data_dir / METADATA_FILE)}
    rows = read_csv(data_dir / EPOCH_SUBDIR / MATRIX_FILE)
    benchmarks = sorted({row["benchmark"] for row in rows})
    models = sorted({row["model"] for row in rows})

    dropped = {}
    active = []
    for benchmark in benchmarks:
        meta = metadata.get(benchmark)
        if benchmark in exclude:
            dropped[benchmark] = "excluded by --exclude"
        elif meta and meta["superseded_by"]:
            dropped[benchmark] = f"superseded by {meta['superseded_by']}"
        elif meta is None:
            dropped[benchmark] = "missing benchmark metadata"
        else:
            active.append(benchmark)

    bench_index = {name: i for i, name in enumerate(active)}
    model_index = {name: i for i, name in enumerate(models)}
    cells_j = [[] for _ in active]
    for row in rows:
        j = bench_index.get(row["benchmark"])
        if j is None:
            continue
        meta = metadata[row["benchmark"]]
        baseline = float(meta["random_baseline"])
        ceiling = float(meta["score_ceiling"])
        raw = float(row["performance"])
        if ceiling <= baseline:
            continue
        normalized = min(1.0, max(0.0, (raw - baseline) / (ceiling - baseline)))
        cells_j[j].append((model_index[row["model"]], normalized))

    thin = [b for b, cells in zip(active, cells_j) if len(cells) < MIN_MODELS_PER_BENCHMARK]
    for benchmark in thin:
        dropped[benchmark] = f"fewer than {MIN_MODELS_PER_BENCHMARK} models"
    keep = [i for i, b in enumerate(active) if b not in thin]
    active = [active[i] for i in keep]
    cells_j = [cells_j[i] for i in keep]

    cells_i = [[] for _ in models]
    for j, cells in enumerate(cells_j):
        for i, value in cells:
            cells_i[i].append((j, value))
    return models, active, cells_j, cells_i, metadata, dropped


def initial_theta(cells_i, n_models):
    theta = [0.0] * n_models
    for i, cells in enumerate(cells_i):
        theta[i] = statistics.fmean(value for _, value in cells) if cells else 0.0
    mean = statistics.fmean(theta)
    sd = statistics.pstdev(theta) or 1.0
    return [(value - mean) / sd for value in theta]


def fit(cells_j, weights, iterations, theta):
    n_benchmarks = len(cells_j)
    theta = list(theta)
    slope = [1.0] * n_benchmarks
    difficulty = [0.0] * n_benchmarks

    for _ in range(iterations):
        for j, cells in enumerate(cells_j):
            count = len(cells)
            if count < 2:
                slope[j] = 0.0
                difficulty[j] = statistics.fmean(v for _, v in cells) if cells else 0.0
                continue
            t_mean = statistics.fmean(theta[i] for i, _ in cells)
            u_mean = statistics.fmean(v for _, v in cells)
            sxx = sum((theta[i] - t_mean) ** 2 for i, _ in cells)
            sxy = sum((theta[i] - t_mean) * (v - u_mean) for i, v in cells)
            slope[j] = sxy / sxx if sxx > EPSILON else 0.0
            difficulty[j] = u_mean - slope[j] * t_mean

        mean = statistics.fmean(theta)
        sd = statistics.pstdev(theta) or 1.0
        theta = [(value - mean) / sd for value in theta]
        for j in range(n_benchmarks):
            old = slope[j]
            difficulty[j] += old * mean
            slope[j] = old * sd

        for i, cells in enumerate(build_rows(cells_j, len(theta))):
            numerator = 0.0
            denominator = 0.0
            for j, value in cells:
                if weights[j] <= 0.0 or slope[j] <= 0.0:
                    continue
                numerator += weights[j] * slope[j] * (value - difficulty[j])
                denominator += weights[j] * slope[j] ** 2
            theta[i] = numerator / denominator if denominator > EPSILON else 0.0

    return theta, slope, difficulty


def build_rows(cells_j, n_models):
    rows = [[] for _ in range(n_models)]
    for j, cells in enumerate(cells_j):
        for i, value in cells:
            rows[i].append((j, value))
    return rows


def saturation(cells):
    return sum(1 for _, value in cells if value <= SATURATION_MARGIN or value >= 1.0 - SATURATION_MARGIN) / len(cells)


def compute_weights(cells_j, slope, mode):
    positive = [s for s in slope if s > 0.0]
    mean_slope = statistics.fmean(positive) if positive else 1.0
    max_coverage = max(len(cells) for cells in cells_j)
    weights = []
    for j, cells in enumerate(cells_j):
        relative_slope = max(slope[j], 0.0) / mean_slope
        coverage = len(cells) / max_coverage
        non_saturation = 1.0 - saturation(cells)
        if slope[j] <= 0.0:
            weight = 0.0
        elif mode == "uniform":
            weight = 1.0
        elif mode == "slope":
            weight = relative_slope
        elif mode == "coverage":
            weight = math.sqrt(coverage)
        else:
            weight = relative_slope * non_saturation * math.sqrt(coverage)
        weights.append(weight)
    average = statistics.fmean(w for w in weights if w > 0.0) or 1.0
    return [w / average for w in weights]


def apply_overrides(weights, benchmarks, overrides):
    for name, factor in overrides.items():
        if name in benchmarks:
            weights[benchmarks.index(name)] *= factor
    return weights


def shrink(theta, cells_i, weights, slope, factor):
    information = [
        sum(weights[j] * slope[j] ** 2 for j, _ in cells) if cells else 0.0
        for cells in cells_i
    ]
    median = statistics.median(i for i in information if i > 0.0) or 1.0
    prior = factor * median
    return [t * i / (i + prior) for t, i in zip(theta, information)], information


def anchor_params(theta, models, low_model, low_value, high_model, high_value):
    index = {name: i for i, name in enumerate(models)}
    if low_model not in index or high_model not in index:
        raise ValueError(f"anchor models missing: {low_model}, {high_model}")
    low_theta = theta[index[low_model]]
    high_theta = theta[index[high_model]]
    if high_theta - low_theta <= EPSILON:
        raise ValueError("anchor models are not ordered by fitted ability")
    return low_theta, low_value, (high_value - low_value) / (high_theta - low_theta)


def apply_scale(theta, params):
    low_theta, low_value, scale = params
    return [low_value + (value - low_theta) * scale for value in theta]


def align_gauge(source, target, active):
    """Map a bootstrap fit's arbitrary scale back onto the full fit's scale."""
    xs = [source[i] for i in active]
    ys = [target[i] for i in active]
    mx, my = statistics.fmean(xs), statistics.fmean(ys)
    denominator = sum((x - mx) ** 2 for x in xs)
    slope = sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / denominator if denominator > EPSILON else 1.0
    return slope, my - slope * mx


def parse_anchors(args):
    low_model, _, low_raw = args.anchor_low.partition("=")
    high_model, _, high_raw = args.anchor_high.partition("=")
    if not low_model or not high_model:
        raise ValueError("anchors must be MODEL=VALUE")
    low_value = float(low_raw) if low_raw else ANCHOR_LOW_VALUE
    high_value = float(high_raw) if high_raw else ANCHOR_HIGH_VALUE
    return low_model, low_value, high_model, high_value


def ranks(values):
    order = sorted(range(len(values)), key=lambda i: values[i])
    result = [0.0] * len(values)
    i = 0
    while i < len(order):
        j = i
        while j + 1 < len(order) and values[order[j + 1]] == values[order[i]]:
            j += 1
        average = (i + j) / 2 + 1
        for k in range(i, j + 1):
            result[order[k]] = average
        i = j + 1
    return result


def spearman(xs, ys):
    if len(xs) < 3:
        return None
    xr, yr = ranks(xs), ranks(ys)
    mx, my = statistics.fmean(xr), statistics.fmean(yr)
    numerator = sum((x - mx) * (y - my) for x, y in zip(xr, yr))
    denominator = math.sqrt(sum((x - mx) ** 2 for x in xr) * sum((y - my) ** 2 for y in yr))
    return numerator / denominator if denominator > EPSILON else None


def run(args):
    data_dir = args.data
    models, benchmarks, cells_j, cells_i, metadata, dropped = load_matrix(data_dir, set(args.exclude))
    n_models, n_benchmarks = len(models), len(benchmarks)

    overrides = {}
    for item in args.weight:
        name, _, raw = item.partition("=")
        if not name or not raw:
            raise ValueError(f"--weight expects NAME=FACTOR, got {item!r}")
        overrides[name] = float(raw)

    low_model, low_value, high_model, high_value = parse_anchors(args)
    base_theta = initial_theta(cells_i, n_models)
    theta, slope, difficulty = fit(cells_j, [1.0] * n_benchmarks, args.iterations, base_theta)
    weights = apply_overrides(compute_weights(cells_j, slope, args.weight_mode), benchmarks, overrides)
    theta, slope, difficulty = fit(cells_j, weights, args.iterations, theta)
    weights = apply_overrides(compute_weights(cells_j, slope, args.weight_mode), benchmarks, overrides)
    theta, information = shrink(theta, cells_i, weights, slope, args.shrink)
    params = anchor_params(theta, models, low_model, low_value, high_model, high_value)
    scores = apply_scale(theta, params)

    coverage = [len(cells) for cells in cells_i]
    weight_mass = [sum(weights[j] for j, _ in cells) for cells in cells_i]
    eligible = [i for i in range(n_models) if coverage[i] >= args.min_benchmarks]

    ci_low = [None] * n_models
    ci_high = [None] * n_models
    bootstrap_used = 0
    if args.bootstrap:
        rng = random.Random(args.seed)
        samples = defaultdict(list)
        for _ in range(args.bootstrap):
            counts = [0] * n_benchmarks
            for _ in range(n_benchmarks):
                counts[rng.randrange(n_benchmarks)] += 1
            kept = [j for j, count in enumerate(counts) if count > 0 and weights[j] > 0.0]
            if len(kept) < 2:
                continue
            remap = {j: k for k, j in enumerate(kept)}
            sample_j = [[(i, value) for i, value in cells_j[j]] for j in kept]
            sample_weights = [weights[j] * counts[j] for j in kept]
            sample_i = build_rows(sample_j, n_models)
            sample_theta = initial_theta(sample_i, n_models)
            sample_theta, sample_slope, _ = fit(sample_j, sample_weights, args.iterations, sample_theta)
            sample_theta, _ = shrink(sample_theta, sample_i, sample_weights, sample_slope, args.shrink)
            active_models = [i for i in eligible if sample_i[i]]
            if len(active_models) < 2:
                continue
            gauge_slope, gauge_intercept = align_gauge(sample_theta, theta, active_models)
            sample_scores = apply_scale([gauge_slope * t + gauge_intercept for t in sample_theta], params)
            bootstrap_used += 1
            for i in active_models:
                samples[i].append(sample_scores[i])
        tail = (1.0 - CI_LEVEL) / 2
        for i, values in samples.items():
            values.sort()
            ci_low[i] = values[max(0, int(tail * len(values)))]
            ci_high[i] = values[min(len(values) - 1, int((1.0 - tail) * len(values)))]

    eci = {row["Model"]: float(row["eci"]) for row in read_csv(data_dir / EPOCH_SUBDIR / ECI_FILE)}
    paired = [(scores[i], eci[models[i]]) for i in eligible if models[i] in eci]
    rho = spearman([p[0] for p in paired], [p[1] for p in paired]) if paired else None

    out = args.out
    out.mkdir(parents=True, exist_ok=True)
    order = sorted(eligible, key=lambda i: scores[i], reverse=True)
    with (out / "aggregate_scores.csv").open("w", newline="", encoding="utf-8") as handle:
        writer = csv.writer(handle)
        writer.writerow(["rank", "model", "score", "ci_low", "ci_high", "benchmarks", "weight_mass", "theta", "epoch_eci"])
        for rank, i in enumerate(order, 1):
            writer.writerow([rank, models[i], round(scores[i], 2),
                             round(ci_low[i], 2) if ci_low[i] is not None else "",
                             round(ci_high[i], 2) if ci_high[i] is not None else "",
                             coverage[i], round(weight_mass[i], 3), round(theta[i], 4),
                             eci.get(models[i], "")])

    with (out / "benchmark_weights.csv").open("w", newline="", encoding="utf-8") as handle:
        writer = csv.writer(handle)
        writer.writerow(["benchmark", "models", "difficulty", "slope", "saturation", "weight", "status"])
        for j, benchmark in enumerate(benchmarks):
            status = "active" if weights[j] > 0.0 else "dropped"
            writer.writerow([benchmark, len(cells_j[j]), round(difficulty[j], 4), round(slope[j], 4),
                             round(saturation(cells_j[j]), 3), round(weights[j], 4), status])
        for benchmark, reason in sorted(dropped.items()):
            writer.writerow([benchmark, "", "", "", "", 0.0, f"dropped: {reason}"])

    meta = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "source": "Epoch AI, Capabilities & benchmarking (CC BY 4.0); credit Epoch AI and original creators",
        "data_dir": str(data_dir),
        "models_total": n_models,
        "models_scored": len(eligible),
        "benchmarks_used": sum(1 for w in weights if w > 0.0),
        "benchmarks_dropped": dropped,
        "observed_cells": sum(len(cells) for cells in cells_j),
        "matrix_density": round(sum(len(cells) for cells in cells_j) / (n_models * n_benchmarks), 4),
        "parameters": {
            "iterations": args.iterations, "bootstrap": args.bootstrap, "bootstrap_used": bootstrap_used,
            "seed": args.seed, "shrink": args.shrink, "weight_mode": args.weight_mode,
            "min_benchmarks": args.min_benchmarks, "overrides": overrides,
            "anchor_low": f"{low_model}={low_value}", "anchor_high": f"{high_model}={high_value}",
        },
        "validation": {"spearman_vs_epoch_eci": round(rho, 4) if rho is not None else None,
                       "paired_models": len(paired)},
    }
    (out / "aggregate_meta.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    print(f"models {len(eligible)}/{n_models}  benchmarks {sum(1 for w in weights if w > 0.0)}/{n_benchmarks}  "
          f"density {meta['matrix_density']:.1%}  bootstrap {bootstrap_used}")
    print(f"spearman vs Epoch ECI: {rho:.4f} on {len(paired)} models" if rho is not None else "spearman: n/a")
    for rank, i in enumerate(order[:10], 1):
        ci = f" [{ci_low[i]:.1f}, {ci_high[i]:.1f}]" if ci_low[i] is not None else ""
        print(f"{rank:>3}. {models[i]:<38} {scores[i]:>7.2f}{ci}  n={coverage[i]}")
    print(f"-> {out}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=EPILOG,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--data", type=Path, default=DEFAULT_DATA, help=f"unzipped Epoch data dir (default: {DEFAULT_DATA})")
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT, help=f"output dir (default: {DEFAULT_OUT})")
    parser.add_argument("--iterations", type=int, default=ITERATIONS, help=f"ALS iterations (default: {ITERATIONS})")
    parser.add_argument("--bootstrap", type=int, default=BOOTSTRAP, help=f"benchmark bootstrap samples, 0 disables (default: {BOOTSTRAP})")
    parser.add_argument("--seed", type=int, default=SEED, help=f"bootstrap seed (default: {SEED})")
    parser.add_argument("--shrink", type=float, default=SHRINK, help=f"low-coverage shrinkage prior (default: {SHRINK})")
    parser.add_argument("--weight-mode", choices=["combined", "uniform", "slope", "coverage"], default="combined",
                        help="benchmark weighting (default: combined)")
    parser.add_argument("--weight", action="append", default=[], metavar="NAME=FACTOR",
                        help="multiply a benchmark's weight; repeatable")
    parser.add_argument("--exclude", action="append", default=[], metavar="NAME", help="drop a benchmark; repeatable")
    parser.add_argument("--min-benchmarks", type=int, default=MIN_BENCHMARKS,
                        help=f"minimum observed benchmarks to score a model (default: {MIN_BENCHMARKS})")
    parser.add_argument("--anchor-low", default=f"{ANCHOR_LOW_MODEL}={ANCHOR_LOW_VALUE}",
                        help="low anchor MODEL=VALUE (default: Claude 3.5 Sonnet=130)")
    parser.add_argument("--anchor-high", default=f"{ANCHOR_HIGH_MODEL}={ANCHOR_HIGH_VALUE}",
                        help="high anchor MODEL=VALUE (default: GPT-5=150)")
    parser.add_argument("--list", action="store_true", help="list usable benchmarks and exit")
    args = parser.parse_args()

    if args.list:
        models, benchmarks, cells_j, _, _, dropped = load_matrix(args.data, set())
        for name, cells in zip(benchmarks, cells_j):
            print(f"{name:<48} {len(cells):>4} models")
        print(f"dropped: {len(dropped)}")
        return 0
    try:
        return run(args)
    except (OSError, ValueError, KeyError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
