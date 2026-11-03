#!/usr/bin/env python3
"""Generates gnuplot scripts and rendered plots comparing benchmark JSON runs against a baseline."""

import argparse
import json
import os
import subprocess
import sys


def parse_args():
    parser = argparse.ArgumentParser(
        description="Generate gnuplot charts comparing benchmark runs against a baseline."
    )
    parser.add_argument(
        "--baseline",
        required=True,
        help="Path to baseline JSON file (e.g. local/bench/baseline_chrome.json)",
    )
    parser.add_argument(
        "clients",
        nargs="+",
        help="One or more client benchmark JSON files to compare (e.g. waykvmviewer.json openterface.json)",
    )
    parser.add_argument(
        "-o",
        "--outdir",
        default="local/bench/plots",
        help="Directory to output .dat, .gp, and rendered .svg/.png files (default: local/bench/plots)",
    )
    parser.add_argument(
        "--format",
        choices=["svg", "png"],
        default="svg",
        help="Output image format for gnuplot (default: svg)",
    )
    return parser.parse_args()


def load_run(path):
    with open(path) as f:
        data = json.load(f)
    name = os.path.splitext(os.path.basename(path))[0]
    return name, data


def extract_stats(data, key_or_move):
    # Returns (median, min, max) in ms
    if key_or_move in ("key", "click", "jump"):
        series = data.get("series", {})
        st = series.get(key_or_move, {}).get("stats")
        if not st and key_or_move == "jump":
            # Fallback to legacy "move" in series
            st = series.get("move", {}).get("stats")
        if st:
            return st.get("median", 0.0), st.get("min", 0.0), st.get("max", 0.0)
    elif key_or_move.startswith("move_") or key_or_move.startswith("sweep_"):
        dur = int(key_or_move.split("_")[1])
        moves = data.get("moves") or data.get("sweeps") or []
        matching = [s for s in moves if s.get("duration_ms") == dur]
        if matching:
            meds = [s["latency_stats"]["median"] for s in matching if s.get("latency_stats")]
            mins = [s["latency_stats"]["min"] for s in matching if s.get("latency_stats")]
            maxs = [s["latency_stats"]["max"] for s in matching if s.get("latency_stats")]
            if meds:
                return sum(meds) / len(meds), min(mins), max(maxs)
    return 0.0, 0.0, 0.0


def extract_delivery_stats(data, dur):
    # Returns (average, min, max) target move delivery percentage
    moves = data.get("moves") or data.get("sweeps") or []
    matching = [s for s in moves if s.get("duration_ms") == dur]
    if not matching:
        return 0.0, 0.0, 0.0
    pcts = []
    for s in matching:
        vis = s.get("visual") or {}
        sent = s.get("sent", 0)
        target_moves = vis.get("target_moves")
        if target_moves is not None and sent > 0:
            pcts.append((target_moves / sent) * 100.0)
        elif sent > 0:
            pcts.append(((sent - s.get("skipped", 0)) / sent) * 100.0)
    if not pcts:
        return 0.0, 0.0, 0.0
    return sum(pcts) / len(pcts), min(pcts), max(pcts)


def main():
    args = parse_args()
    os.makedirs(args.outdir, exist_ok=True)

    base_name, base_data = load_run(args.baseline)
    clients = [load_run(p) for p in args.clients]

    # Categories on X-axis:
    # 1: Key, 2: Click, 3: Jump, 4: Move 1000ms, 5: Move 500ms, 6: Move 250ms
    categories = [
        ("key", "Key Press"),
        ("click", "Mouse Click"),
        ("jump", "Pointer Jump"),
        ("move_1000", "Move 1000ms\\n(1x speed)"),
        ("move_500", "Move 500ms\\n(2x speed)"),
        ("move_250", "Move 250ms\\n(4x speed)"),
    ]

    # ----------------------------------------------------
    # 1. Latency Data & Gnuplot Script (Grouped Bars with Whiskers)
    # ----------------------------------------------------
    latency_dat_path = os.path.join(args.outdir, "latency.dat")
    with open(latency_dat_path, "w") as f:
        f.write("# category ")
        for name, _ in clients:
            f.write(f"{name}_rel_med {name}_rel_min {name}_rel_max ")
        f.write("\n")

        for cat_key, cat_label in categories:
            b_med, _, _ = extract_stats(base_data, cat_key)
            # Use escaped newline in quotes for two-line xtic labels in gnuplot
            f.write(f'"{cat_label}" ')
            for name, c_data in clients:
                c_med, c_min, c_max = extract_stats(c_data, cat_key)
                rel_med = c_med - b_med
                rel_min = max(0.0, c_min - b_med)
                rel_max = c_max - b_med
                f.write(f"{rel_med:.3f} {rel_min:.3f} {rel_max:.3f} ")
            f.write("\n")

    latency_gp_path = os.path.join(args.outdir, "latency.gp")
    latency_out_file = f"latency.{args.format}"

    with open(latency_gp_path, "w") as f:
        if args.format == "svg":
            f.write("set terminal svg size 950,550 dynamic font 'sans,11'\n")
        else:
            f.write("set terminal pngcairo size 1000,600 font 'sans,11'\n")
        f.write(f"set output '{latency_out_file}'\n\n")
        f.write("set title 'Net KVM Latency Overhead (Baseline Subtracted)' font 'sans,14'\n")
        f.write("set ylabel 'Added Latency (ms) [lower is better]'\n")
        f.write("set xlabel 'Test Stimulus (Discrete -> Continuous Move)'\n")
        f.write("set grid ytics lc rgb '#e0e0e0' dt 2 lw 1\n")
        f.write("set style data histogram\n")
        f.write("set style histogram errorbars gap 1 lw 1.5\n")
        f.write("set style fill solid 0.8 border -1\n")
        f.write("set boxwidth 0.8\n")
        f.write("set yrange [0:*]\n")
        f.write("set key top left box lc rgb '#cccccc'\n")
        f.write(f"# Baseline: {base_name}\n\n")

        plot_cmds = []
        for i, (name, _) in enumerate(clients):
            col_med = 2 + i * 3
            col_min = col_med + 1
            col_max = col_med + 2
            src = f"'{os.path.basename(latency_dat_path)}'" if i == 0 else "''"
            plot_cmds.append(f"{src} using {col_med}:{col_min}:{col_max}:xtic(1) title '{name}'")
        f.write("plot " + ", \\\n     ".join(plot_cmds) + "\n")

    # ----------------------------------------------------
    # 2. Delivery Rate Data & Gnuplot Script (Grouped Bars with Whiskers)
    # ----------------------------------------------------
    delivery_dat_path = os.path.join(args.outdir, "delivery.dat")
    move_durations = [
        (1000, "Move 1000ms (1x)"),
        (500, "Move 500ms (2x)"),
        (250, "Move 250ms (4x)"),
    ]

    all_series = [(base_name, base_data)] + clients
    with open(delivery_dat_path, "w") as f:
        f.write("# label ")
        for name, _ in all_series:
            f.write(f"{name}_avg {name}_min {name}_max ")
        f.write("\n")
        for dur, lbl in move_durations:
            f.write(f'"{lbl}" ')
            for _, s_data in all_series:
                avg_pct, min_pct, max_pct = extract_delivery_stats(s_data, dur)
                f.write(f"{avg_pct:.1f} {min_pct:.1f} {max_pct:.1f} ")
            f.write("\n")

    delivery_gp_path = os.path.join(args.outdir, "delivery.gp")
    delivery_out_file = f"delivery.{args.format}"
    with open(delivery_gp_path, "w") as f:
        if args.format == "svg":
            f.write("set terminal svg size 900,520 dynamic font 'sans,11'\n")
        else:
            f.write("set terminal pngcairo size 950,550 font 'sans,11'\n")
        f.write(f"set output '{delivery_out_file}'\n\n")
        f.write("set title 'Pointer Movement Delivery Rate across Move Velocities' font 'sans,14'\n")
        f.write("set ylabel 'Target Move Delivery (%) [higher is better]'\n")
        f.write("set xlabel 'Move Speed (Duration)'\n")
        f.write("set grid ytics lc rgb '#e0e0e0' dt 2 lw 1\n")
        f.write("set style data histogram\n")
        f.write("set style histogram errorbars gap 1 lw 1.5\n")
        f.write("set style fill solid 0.8 border -1\n")
        f.write("set boxwidth 0.8\n")
        f.write("set yrange [0:110]\n")
        f.write("set key outside right top box lc rgb '#cccccc'\n\n")

        plot_cmds = []
        for i, (name, _) in enumerate(all_series):
            col_avg = 2 + i * 3
            col_min = col_avg + 1
            col_max = col_avg + 2
            src = f"'{os.path.basename(delivery_dat_path)}'" if i == 0 else "''"
            plot_cmds.append(f"{src} using {col_avg}:{col_min}:{col_max}:xtic(1) title '{name}'")
        f.write("plot " + ", \\\n     ".join(plot_cmds) + "\n")

    print(f"Generated data and gnuplot scripts in {args.outdir}:")
    print(f"  - {latency_dat_path}")
    print(f"  - {latency_gp_path}")
    print(f"  - {delivery_dat_path}")
    print(f"  - {delivery_gp_path}")

    # Render plots using gnuplot if available
    try:
        subprocess.run(["gnuplot", "latency.gp"], cwd=args.outdir, check=True)
        print(f"Rendered {os.path.join(args.outdir, latency_out_file)}")
        subprocess.run(["gnuplot", "delivery.gp"], cwd=args.outdir, check=True)
        print(f"Rendered {os.path.join(args.outdir, delivery_out_file)}")
    except Exception as e:
        print(f"Warning: could not execute gnuplot: {e}", file=sys.stderr)

    # ----------------------------------------------------
    # 3. Video Latency Drift & Buffer Stability (Passive Observation)
    # ----------------------------------------------------
    passive_runs = [
        (name, data["passive_video"])
        for name, data in all_series
        if "passive_video" in data and data["passive_video"].get("samples")
    ]
    if passive_runs:
        drift_gp_path = os.path.join(args.outdir, "drift.gp")
        drift_out_file = f"drift.{args.format}"
        plot_cmds = []

        for name, pv in passive_runs:
            dat_filename = f"drift_{name}.dat"
            dat_path = os.path.join(args.outdir, dat_filename)
            samples = pv.get("samples", [])
            median_interval = pv.get("interval_stats", {}).get("median", 16.667)
            if median_interval <= 0.0:
                median_interval = 16.667
            with open(dat_path, "w") as f:
                f.write("# t_sec drift_ms interval_ms seq\n")
                prev_t = None
                for s in samples:
                    t_ms = s.get("t_ms", 0.0)
                    seq = s.get("seq", 0)
                    drift_ms = t_ms - (seq * median_interval)
                    dt_ms = (t_ms - prev_t) if prev_t is not None else median_interval
                    prev_t = t_ms
                    f.write(f"{t_ms / 1000.0:.4f} {drift_ms:.3f} {dt_ms:.3f} {seq}\n")

            drops = pv.get("dropped_frames", 0)
            fps = 1000.0 / median_interval if median_interval > 0 else 60.0
            plot_cmds.append(
                f"'{dat_filename}' using 1:2 with lines lw 2 title '{name} ({drops} drops, {fps:.1f} fps)'"
            )

        with open(drift_gp_path, "w") as f:
            if args.format == "svg":
                f.write("set terminal svg size 950,550 dynamic font 'sans,11'\n")
            else:
                f.write("set terminal pngcairo size 1000,600 font 'sans,11'\n")
            f.write(f"set output '{drift_out_file}'\n\n")
            f.write(
                "set title 'Video Latency Drift & Buffer Stability (Passive Observation)' font 'sans,14'\n"
            )
            f.write(
                "set ylabel 'Relative Latency Drift (ms) [flat = zero buffer bloat]'\n"
            )
            f.write("set xlabel 'Elapsed Time (seconds)'\n")
            f.write("set grid lc rgb '#e0e0e0' dt 2 lw 1\n")
            f.write("set key outside right top box lc rgb '#cccccc'\n\n")
            f.write("plot " + ", \\\n     ".join(plot_cmds) + "\n")

        print(f"  - {drift_gp_path}")
        try:
            subprocess.run(["gnuplot", "drift.gp"], cwd=args.outdir, check=True)
            print(f"Rendered {os.path.join(args.outdir, drift_out_file)}")
        except Exception as e:
            print(f"Warning: could not execute gnuplot for drift: {e}", file=sys.stderr)


if __name__ == "__main__":
    main()
