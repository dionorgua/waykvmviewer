#!/usr/bin/env python3
"""Compare benchmark JSON runs against pooled baselines or each other."""

import argparse
import bisect
import glob
import json
import math
import os
import re
import subprocess
import sys

from tracking import accepted_sweeps, time_stats


def parse_args():
    parser = argparse.ArgumentParser(
        description="Compare client runs against pooled baselines, or compare baseline runs individually."
    )
    parser.add_argument(
        "inputs",
        nargs="*",
        help="Directory containing benchmark JSON runs (e.g. local/bench), or individual client JSON files",
    )
    parser.add_argument(
        "--baseline",
        action="append",
        default=None,
        help="Reference baseline JSON; repeat to pool selected runs (default: pool all inputs with 'baseline' in their filename)",
    )
    parser.add_argument(
        "-o",
        "--outdir",
        default=None,
        help="Directory to output .dat, .gp, and rendered .svg/.png files (default: <input_dir>/plots)",
    )
    parser.add_argument(
        "--format",
        choices=["svg", "png", "both"],
        default="png",
        help="Output image format for gnuplot (default: png, can be 'both')",
    )
    parser.add_argument(
        "--no-group",
        action="store_true",
        help="Show client runs separately instead of pooling names ending in numbers (e.g. native, native2); use _individual output filenames",
    )
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--compare-baselines", action="store_true",
                       help="Compare baseline runs individually using absolute latency (automatic when there are no client runs)")
    modes.add_argument("--capture-only", action="store_true",
                        help="Plot capture timelines without requiring a baseline or client run")
    parser.add_argument("--capture-selection", choices=["all", "accepted", "rejected"],
                        default="all", help="Capture intervals to plot (default: all, including retries)")
    parser.add_argument("--capture-scenario", help="Only plot this capture scenario, e.g. key, jump_click, move_500")
    parser.add_argument("--capture-per-scenario", action="store_true",
                        help="Also generate individual scenario FPS plots (default: session only)")
    parser.add_argument("--capture-window-s", type=float, default=1.0,
                        help="Capture FPS averaging window in seconds (default: 1, range 0.1..60)")
    parser.add_argument("--tracking-sweeps", type=int, default=3,
                        help="Accepted sweeps per group in sawtooth previews (default: 3; 0: all); bars always use all")
    parser.add_argument("--tracking-offset", type=int, default=0,
                        help="Skip this many accepted sweeps per group in sawtooth previews (default: 0)")
    args = parser.parse_args()
    if not 0 <= args.tracking_sweeps <= 10000 or not 0 <= args.tracking_offset <= 10000:
        parser.error("tracking sweep count and offset must be in 0..10000")
    if not math.isfinite(args.capture_window_s) or not 0.1 <= args.capture_window_s <= 60:
        parser.error("--capture-window-s must be in 0.1..60")
    return args


def load_run(path):
    with open(path) as f:
        data = json.load(f)
    name = os.path.splitext(os.path.basename(path))[0]
    data["_tracking"] = accepted_sweeps(data, name)
    return name, data


def group_key(path):
    base = os.path.splitext(os.path.basename(path))[0]
    clean = re.sub(r"\d+$", "", base)
    return clean if clean else base


def unique_paths(paths):
    """Do not count a run twice when directories and explicit paths overlap."""
    unique = {}
    for path in paths:
        unique.setdefault(os.path.realpath(path), path)
    return list(unique.values())


def merge_runs(run_list):
    """Merges sample pools across multiple attempts of the same device."""
    if len(run_list) == 1:
        return run_list[0]

    combined = {
        "series": {},
        "moves": [],
        "passive_video": None,
        "_tracking": [],
    }
    for d in run_list:
        combined["_tracking"].extend(d.get("_tracking", []))
        for k in ("key", "click", "jump", "move"):
            s = d.get("series", {}).get(k)
            if s:
                if k not in combined["series"]:
                    combined["series"][k] = {"samples_ms": []}
                combined["series"][k]["samples_ms"].extend(s.get("samples_ms", []))

        moves = d.get("moves") or d.get("sweeps") or []
        combined["moves"].extend(moves)

        pv = d.get("passive_video")
        if pv and pv.get("samples"):
            if combined["passive_video"] is None or len(
                pv.get("samples", [])
            ) > len(combined["passive_video"].get("samples", [])):
                combined["passive_video"] = pv

    return combined


def escape_gp(text):
    """Escapes underscores for gnuplot enhanced text mode to avoid unwanted subscripts."""
    return str(text).replace("_", r"\_")


def py_percentile(arr, p):
    """Linear interpolation percentile matching numpy default."""
    if not arr:
        return 0.0
    if len(arr) == 1:
        return float(arr[0])
    k = (len(arr) - 1) * (p / 100.0)
    f = int(k)
    c = min(f + 1, len(arr) - 1)
    d = k - f
    return float(arr[f] + d * (arr[c] - arr[f]))


def trimmed_stats(values, trim_pct=0.05):
    """Returns (5% trimmed mean, p5, p95)."""
    if not values:
        return (math.nan,) * 3
    arr = sorted(float(v) for v in values)
    p5 = py_percentile(arr, trim_pct * 100.0)
    p95 = py_percentile(arr, (1.0 - trim_pct) * 100.0)
    trimmed = [x for x in arr if p5 <= x <= p95]
    tmean = sum(trimmed) / len(trimmed) if trimmed else sum(arr) / len(arr)
    return tmean, p5, p95


def extract_stats(data, key_or_move):
    """Returns (5% trimmed mean, p5, p95) in ms."""
    if key_or_move in ("key", "click", "jump"):
        series = data.get("series", {})
        s = series.get(key_or_move, {})
        if not s and key_or_move == "jump":
            s = series.get("move", {})
        samples = s.get("samples_ms", [])
        if samples:
            return trimmed_stats(samples)
        st = s.get("stats")
        if st:
            return tuple(st.get(key, math.nan) for key in ("median", "min", "max"))
    elif key_or_move.startswith("move_") or key_or_move.startswith("sweep_"):
        dur = int(key_or_move.split("_")[1])
        moves = data.get("moves") or data.get("sweeps") or []
        matching = [m for m in moves if m.get("duration_ms") == dur]
        if matching:
            lat_samples = []
            for m in matching:
                lat_samples.extend(m.get("samples_ms", []))
            if lat_samples:
                return trimmed_stats(lat_samples)
            meds = [
                m["latency_stats"]["median"]
                for m in matching
                if m.get("latency_stats")
            ]
            if meds:
                return trimmed_stats(meds)
    return (math.nan,) * 3


def extract_delivery_stats(data, dur):
    """Returns (5% trimmed mean, p5, p95) target move delivery percentage."""
    moves = data.get("moves") or data.get("sweeps") or []
    matching = [m for m in moves if m.get("duration_ms") == dur]
    if not matching:
        return (math.nan,) * 3
    pcts = []
    for m in matching:
        vis = m.get("visual") or {}
        sent = m.get("sent", 0)
        target_moves = vis.get("target_moves")
        if target_moves is not None and sent > 0:
            pcts.append((target_moves / sent) * 100.0)
        elif sent > 0:
            pcts.append(((sent - m.get("skipped", 0)) / sent) * 100.0)
    if not pcts:
        return (math.nan,) * 3
    return trimmed_stats(pcts)


def format_stats(values, precision=3):
    """Keep absent values visible in tables and omit their bars in gnuplot."""
    return " ".join(
        f"{value:.{precision}f}" if math.isfinite(value) else "N/A"
        for value in values
    ) + " "


def passive_sequences(samples):
    """Unwrap 16-bit frame IDs and count missing IDs independently of duplicates."""
    sequences = [0]
    missing = duplicates = 0
    for previous, current in zip(samples, samples[1:]):
        delta = (current["seq"] - previous["seq"]) & 0xffff
        if delta >= 0x8000:
            raise ValueError("Target frame sequence moved backwards")
        sequences.append(sequences[-1] + delta)
        missing += max(delta - 1, 0)
        duplicates += delta == 0
    return sequences, missing, duplicates


def capture_chunks(data):
    """Resolve final chunk selection while retaining every scenario attempt."""
    chunks = []
    for scenario in data.get("scenarios", []):
        name = scenario["name"]
        if scenario.get("duration_ms") is not None:
            name += f'_{scenario["duration_ms"]}'
        for attempt_id, attempt in enumerate(scenario.get("attempts", []), 1):
            for chunk_id, chunk in enumerate(attempt.get("chunks", []), 1):
                capture = chunk.get("capture") or {}
                start, end = capture.get("start_ms"), capture.get("end_ms")
                if start is None or end is None or end <= start:
                    continue
                chunks.append({
                    "scenario": name, "attempt": attempt_id, "chunk": chunk_id,
                    "status": chunk["status"], "start_ms": start, "end_ms": end,
                    "selected": (scenario.get("selected_attempt") == attempt_id
                                 and chunk["status"] == "accepted"),
                })
    return chunks


def capture_ranges(data, selection="all", scenario=None):
    timeline = (data.get("capture") or {}).get("timeline") or {}
    chunks = [c for c in capture_chunks(data)
              if scenario is None or c["scenario"] == scenario]
    if selection == "all":
        if scenario is None:
            return [(0.0, timeline.get("duration_ms", 0.0))]
        return [(min(c["start_ms"] for c in chunks), max(c["end_ms"] for c in chunks))] if chunks else []
    ranges = sorted((c["start_ms"], c["end_ms"]) for c in chunks
                    if c["selected"] == (selection == "accepted"))
    merged = []
    for start, end in ranges:
        if merged and start <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(end, merged[-1][1]))
        else:
            merged.append((start, end))
    return merged


def capture_fps_windows(data, ranges, window_s=1.0):
    """Rebin raw arrivals using actual exposure; preserve silence and gaps."""
    timeline = data["capture"]["timeline"]
    samples = timeline.get("samples", [])
    times = [sample[0] for sample in samples]
    blocks = []
    for start, end in ranges:
        if not math.isfinite(start) or not math.isfinite(end) or end <= start:
            continue
        if (end - start) / (1000.0 * window_s) > 100_000:
            raise ValueError("Capture interval is too long; increase --capture-window-s")
        rows = []
        while start < end:
            stop = min(start + 1000.0 * window_s, end)
            lo, hi = bisect.bisect_left(times, start), bisect.bisect_left(times, stop)
            count = hi - lo
            seconds = (stop - start) / 1000.0
            unique = sum(bool(sample[1]) for sample in samples[lo:hi])
            readable = [sample for sample in samples[lo:hi]
                        if len(sample) < 5 or not sample[4]]
            mapping = sum(sample[2] for sample in readable) / len(readable) if readable else math.nan
            processing = sum(sample[3] for sample in readable) / len(readable) if readable else math.nan
            rows.append(((start + stop) / 2000.0, count / seconds,
                         unique / seconds, mapping, processing))
            start = stop
        blocks.append(rows)
    return blocks


def plot_capture_runs(runs, args):
    """Each session gets its own clock and plots, even when latency runs merge."""
    formats = ["svg", "png"] if args.format == "both" else [args.format]
    outdir = os.path.join(args.outdir, "fps")
    rendered = 0
    for name, data in runs:
        timeline = (data.get("capture") or {}).get("timeline")
        if not timeline:
            continue
        chunks = capture_chunks(data)
        scenarios = sorted({chunk["scenario"] for chunk in chunks})
        views = ([args.capture_scenario] if args.capture_scenario
                 else [None] + (scenarios if args.capture_per_scenario else []))
        for scenario in views:
            ranges = capture_ranges(data, args.capture_selection, scenario)
            blocks = capture_fps_windows(data, ranges, args.capture_window_s)
            if not blocks:
                continue
            os.makedirs(outdir, exist_ok=True)
            safe_name = re.sub(r"[^a-zA-Z0-9_.-]", "_", name)
            view = re.sub(r"[^a-zA-Z0-9_.-]", "_", scenario or "session")
            stem = f"capture_{safe_name}_{view}_{args.capture_selection}"
            with open(os.path.join(outdir, stem + ".dat"), "w") as out:
                out.write("# session_seconds received_fps unique_packet_fps mapping_mean_ms processing_mean_ms\n")
                for chunk in chunks:
                    out.write("# chunk " + json.dumps(chunk) + "\n")
                for block in blocks:
                    for row in block:
                        out.write(" ".join(f"{v:.6f}" if math.isfinite(v) else "N/A" for v in row) + "\n")
                    out.write("\n\n")
            for fmt in formats:
                with open(os.path.join(outdir, stem + ".gp"), "w") as out:
                    terminal = "svg size 1300,650 dynamic" if fmt == "svg" else "pngcairo size 1300,650"
                    out.write(f"set terminal {terminal} font 'sans,11'\n")
                    out.write(f"set output '{stem}.{fmt}'\n")
                    out.write(f"set title '{escape_gp(safe_name)}: {escape_gp(view)} ({args.capture_selection}, {args.capture_window_s:g}s windows)'\n")
                    out.write("set xlabel 'Elapsed capture-session time (seconds)'\nset ylabel 'Frames / second'\n")
                    out.write("set grid ytics\nset yrange [0:*]\nset datafile missing 'N/A'\nset bmargin 7\nset key at screen 0.5,0.06 center horizontal\n")
                    out.write(f"set xrange [{ranges[0][0] / 1000.0}:{ranges[-1][1] / 1000.0}]\n")
                    # Backgrounds identify selection independently of the plotted filter.
                    for chunk in chunks:
                        if scenario is not None and chunk["scenario"] != scenario:
                            continue
                        color = "#d7eed7" if chunk["selected"] else "#f4d7d7"
                        out.write(f"set object rect from {chunk['start_ms'] / 1000.0}, graph 0 to {chunk['end_ms'] / 1000.0}, graph 1 behind fc rgb '{color}' fs solid 0.45 noborder\n")
                    out.write("set label 'Green: selected chunks; pink: discarded chunks; unshaded: setup / waits / calibration / passive' at screen 0.08,0.02 font ',9'\n")
                    out.write(f"plot '{stem}.dat' using 1:2 with linespoints pt 7 ps 0.25 lw 1.5 title 'Received buffers', \\\n     '' using 1:3 with linespoints pt 7 ps 0.25 dt 2 lw 1.5 title 'Distinct valid packets'\n")
                subprocess.run(["gnuplot", stem + ".gp"], cwd=outdir, check=True)
                print(f"Rendered {os.path.join(outdir, stem + '.' + fmt)}")
            rendered += 1
    return rendered


def render_tracking(script_path, lines):
    with open(script_path, "w") as script:
        script.write("\n".join(lines) + "\n")
    try:
        subprocess.run(["gnuplot", os.path.basename(script_path)],
                       cwd=os.path.dirname(script_path), check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"Warning: could not render tracking graph: {error}", file=sys.stderr)


def plot_tracking_runs(groups, args, stem):
    """Pool time distributions, never join independent session clocks."""
    groups = [(name, data.get("_tracking", [])) for name, data in groups]
    if not any(sweeps for _, sweeps in groups):
        return
    durations = sorted({s["duration_ms"] for _, sweeps in groups for s in sweeps}, reverse=True)
    colors = ["#9467bd", "#1f77b4", "#ff7f0e", "#2ca02c", "#d62728", "#17becf"]
    stats_path = os.path.join(args.outdir, stem + ".dat")
    with open(stats_path, "w") as output:
        output.write("# Absolute tracking lag: time-weighted mean p5 p95 (ms), all accepted sweeps\n")
        output.write("# Groups: " + ", ".join(name for name, _ in groups) + "\n")
        for duration in durations:
            output.write(f'"Move {duration:g}ms" ')
            for name, sweeps in groups:
                selected = [s for s in sweeps if s["duration_ms"] == duration]
                stats = time_stats(selected)
                output.write(format_stats(stats))
                if selected:
                    print(f"Tracking {name} move_{duration:g}: n={len(selected)} "
                          f"mean={stats[0]:.3f} p5={stats[1]:.3f} p95={stats[2]:.3f} ms")
            output.write("\n")
    formats = ["svg", "png"] if args.format == "both" else [args.format]

    def terminal(fmt):
        return ("set terminal svg size 1200,650 dynamic font 'sans,11'" if fmt == "svg" else
                "set terminal pngcairo size 1200,650 font 'sans,11'")

    def title(name):
        return escape_gp(name).replace("'", "\\'")

    for fmt in formats:
        plots = [f"'{os.path.basename(stats_path)}' using {2+3*i}:{3+3*i}:{4+3*i}:xtic(1) "
                 f"lc rgb '{colors[i % len(colors)]}' title '{title(name)}'"
                 for i, (name, _) in enumerate(groups)]
        render_tracking(os.path.join(args.outdir, stem + ".gp"), [
            terminal(fmt), f"set output '{stem}.{fmt}'",
            "set title 'Continuous Tracking Lag (Time-weighted Mean, p5-p95)'",
            "set ylabel 'Absolute tracking lag (ms) [lower is better]'",
            "set xlabel 'Full constant-speed sweep, including startup; baseline shown separately'",
            "set datafile missing 'N/A'", "set grid ytics", "set key outside right top",
            "set style data histograms", "set style histogram errorbars gap 1 lw 1.5",
            "set style fill solid 0.8 border -1", "set boxwidth 0.8",
            "plot " + ", ".join(plots),
        ])
    detail_dir = os.path.join(args.outdir, "tracking")
    os.makedirs(detail_dir, exist_ok=True)
    for duration in durations:
        detail_stem = f"{stem}_move_{duration:g}_sawtooth"
        sources, longest = [], 0
        for i, (name, sweeps) in enumerate(groups):
            selected = [s for s in sweeps if s["duration_ms"] == duration][args.tracking_offset:]
            if args.tracking_sweeps:
                selected = selected[:args.tracking_sweeps]
            if not selected:
                continue
            longest = max(longest, len(selected))
            filename = f"{detail_stem}_{i}.dat"
            with open(os.path.join(detail_dir, filename), "w") as output:
                output.write("# Display x_ms lag_ms; source clocks remain independent\n")
                for ordinal, sweep in enumerate(selected):
                    output.write(f"# sweep={ordinal+args.tracking_offset+1} session={sweep['session']} "
                                 f"raw_window={sweep['window']}\n")
                    offset = ordinal * duration * 1.1
                    for time, lag in sweep["trace"]:
                        output.write(f"{offset+time:.6f} {lag:.6f}\n")
                    output.write("\n\n")
            sources.append(f"'{filename}' using 1:2 with lines lw 1 "
                           f"lc rgb '{colors[i % len(colors)]}' title '{title(name)}'")
        if not sources:
            print(f"No tracking preview sweeps after offset {args.tracking_offset} for move_{duration:g}")
            continue
        for fmt in formats:
            ticks = ", ".join(f"'Sweep {j+args.tracking_offset+1}' {(j*1.1+0.5)*duration}"
                              for j in range(longest))
            render_tracking(os.path.join(detail_dir, detail_stem + ".gp"), [
                terminal(fmt), f"set output '{detail_stem}.{fmt}'",
                f"set title 'Tracking Lag — Move {duration:g}ms (Accepted Sweeps)'",
                "set ylabel 'Absolute tracking lag (ms)'",
                "set xlabel 'Each block starts at sweep time zero; gaps separate sweeps'",
                f"set xtics ({ticks})", "set format y '%g'", "set grid ytics", "set key outside right top",
                "plot " + ", ".join(sources),
            ])


def main():
    args = parse_args()

    inputs = args.inputs
    if not inputs:
        if os.path.isdir("local/bench"):
            inputs = ["local/bench"]
        elif not args.baseline:
            sys.exit("Error: No input files or directory specified.")

    paths = []
    for path in inputs:
        if os.path.isdir(path):
            found = sorted(glob.glob(os.path.join(path, "*.json")))
            if not found:
                sys.exit(f"Error: No .json files found in directory '{path}'")
            paths.extend(found)
        else:
            paths.append(path)
    paths = unique_paths(paths)
    if args.outdir is None:
        if len(inputs) == 1 and os.path.isdir(inputs[0]):
            args.outdir = os.path.join(inputs[0], "plots")
        elif args.capture_only and paths:
            args.outdir = os.path.join(os.path.dirname(paths[0]) or ".", "plots")
        else:
            args.outdir = "local/bench/plots"

    if args.capture_only:
        os.makedirs(args.outdir, exist_ok=True)
        if not plot_capture_runs([load_run(path) for path in paths], args):
            sys.exit("No capture timelines matched. Older reports have no session trace; collect new data with --json.")
        return

    baseline_paths = unique_paths(args.baseline if args.baseline is not None else [
        path for path in paths if "baseline" in os.path.basename(path).lower()
    ])
    if not baseline_paths:
        sys.exit("Error: No baseline JSON files found. Use --baseline or include files with 'baseline' in their names.")
    baseline_ids = {os.path.realpath(path) for path in baseline_paths}
    client_paths = [path for path in paths if os.path.realpath(path) not in baseline_ids
                    and "baseline" not in os.path.basename(path).lower()]
    compare_baselines = args.compare_baselines or not client_paths
    os.makedirs(args.outdir, exist_ok=True)

    raw_baselines = [load_run(path) for path in baseline_paths]
    print(f"Selected baselines ({len(baseline_paths)}): {baseline_paths}")
    if compare_baselines:
        clients = raw_baselines
        base_name, base_data = None, None
        raw_clients = []
        latency_stem, delivery_stem, drift_stem = "baselines_latency", "baselines_delivery", "baselines_drift"
        print(f"Comparing baseline runs individually (absolute latency): {[name for name, _ in clients]}")
    else:
        base_name = raw_baselines[0][0] if len(raw_baselines) == 1 else "merged_baseline"
        base_data = merge_runs([data for _, data in raw_baselines])
        raw_clients = [load_run(path) for path in client_paths]
        if args.no_group:
            clients = raw_clients
        else:
            # Only numbers at the end of the stem identify client reruns.
            grouped = {}
            for path, (_, data) in zip(client_paths, raw_clients):
                grouped.setdefault(group_key(path), []).append(data)
            clients = [(name, merge_runs(runs)) for name, runs in grouped.items()]
        comparison_mode = "individual" if args.no_group else "grouped"
        latency_stem = f"latency_{comparison_mode}"
        delivery_stem = f"delivery_{comparison_mode}"
        drift_stem = f"drift_{comparison_mode}"
        print(f"Comparing against baseline: {base_name}")
        print(f"Client groups ({len(clients)}): {[name for name, _ in clients]}")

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

    formats = ["svg", "png"] if args.format == "both" else [args.format]
    plot_capture_runs(raw_baselines + raw_clients, args)
    tracking_groups = ([(base_name, base_data)] if base_data is not None else []) + clients
    plot_tracking_runs(tracking_groups, args,
                       "baselines_tracking" if compare_baselines else f"tracking_{comparison_mode}")

    # ----------------------------------------------------
    # 1. Latency Data & Gnuplot Script (Grouped Bars with Whiskers)
    # ----------------------------------------------------
    latency_dat_path = os.path.join(args.outdir, latency_stem + ".dat")
    with open(latency_dat_path, "w") as f:
        f.write("# category ")
        for name, _ in clients:
            prefix = "" if compare_baselines else "rel_"
            f.write(f"{name}_{prefix}tmean {name}_{prefix}p5 {name}_{prefix}p95 ")
        f.write("\n")

        for cat_key, cat_label in categories:
            b_mean = 0.0 if compare_baselines else extract_stats(base_data, cat_key)[0]
            # Use escaped newline in quotes for two-line xtic labels in gnuplot
            f.write(f'"{cat_label}" ')
            for name, c_data in clients:
                c_mean, c_p5, c_p95 = extract_stats(c_data, cat_key)
                rel_mean = c_mean - b_mean
                rel_p5 = c_p5 - b_mean
                rel_p95 = c_p95 - b_mean
                f.write(format_stats((rel_mean, rel_p5, rel_p95)))
            f.write("\n")

    for fmt in formats:
        latency_gp_path = os.path.join(args.outdir, latency_stem + ".gp")
        latency_out_file = f"{latency_stem}.{fmt}"

        with open(latency_gp_path, "w") as f:
            if fmt == "svg":
                f.write("set terminal svg size 1150,600 dynamic font 'sans,11'\n")
            else:
                f.write("set terminal pngcairo size 1200,650 font 'sans,11'\n")
            f.write(f"set output '{latency_out_file}'\n\n")
            title = "Baseline Latency" if compare_baselines else "Net KVM Latency Overhead"
            ylabel = "Latency (ms)" if compare_baselines else "Added Latency (ms)"
            f.write(f"set title '{title} (5% Trimmed Mean, p5-p95 Whiskers)' font 'sans,14'\n")
            f.write(f"set ylabel '{ylabel} [lower is better]'\n")
            f.write("set xlabel 'Test Stimulus (Discrete -> Continuous Move)'\n")
            f.write("set grid ytics lc rgb '#e0e0e0' dt 2 lw 1\n")
            f.write("set datafile missing 'N/A'\n")
            f.write("set style data histogram\n")
            f.write("set style histogram errorbars gap 1 lw 1.5\n")
            f.write("set style fill solid 0.8 border -1\n")
            f.write("set boxwidth 0.8\n")
            f.write("set yrange [0:*]\n" if compare_baselines else "set yrange [*:*]\n")
            f.write("set key outside right top box lc rgb '#cccccc'\n")
            f.write(f"# Baseline sources: {baseline_paths}\n\n")

            plot_cmds = []
            for i, (name, _) in enumerate(clients):
                col_med = 2 + i * 3
                col_min = col_med + 1
                col_max = col_med + 2
                src = (
                    f"'{os.path.basename(latency_dat_path)}'" if i == 0 else "''"
                )
                plot_cmds.append(
                    f"{src} using {col_med}:{col_min}:{col_max}:xtic(1) title '{escape_gp(name)}'"
                )
            f.write("plot " + ", \\\n     ".join(plot_cmds) + "\n")

        try:
            subprocess.run(["gnuplot", os.path.basename(latency_gp_path)], cwd=args.outdir, check=True)
            print(f"Rendered {os.path.join(args.outdir, latency_out_file)}")
        except Exception as e:
            print(f"Warning: could not execute gnuplot: {e}", file=sys.stderr)

    # ----------------------------------------------------
    # 2. Delivery Rate Data & Gnuplot Script (Grouped Bars with Whiskers)
    # ----------------------------------------------------
    delivery_dat_path = os.path.join(args.outdir, delivery_stem + ".dat")
    move_durations = [
        (1000, "Move 1000ms (1x)"),
        (500, "Move 500ms (2x)"),
        (250, "Move 250ms (4x)"),
    ]

    all_series = clients if compare_baselines else [(base_name, base_data)] + clients
    with open(delivery_dat_path, "w") as f:
        f.write("# label ")
        for name, _ in all_series:
            f.write(f"{name}_tmean {name}_p5 {name}_p95 ")
        f.write("\n")
        for dur, lbl in move_durations:
            f.write(f'"{lbl}" ')
            for _, s_data in all_series:
                avg_pct, min_pct, max_pct = extract_delivery_stats(s_data, dur)
                f.write(format_stats((avg_pct, min_pct, max_pct), precision=1))
            f.write("\n")

    for fmt in formats:
        delivery_gp_path = os.path.join(args.outdir, delivery_stem + ".gp")
        delivery_out_file = f"{delivery_stem}.{fmt}"
        with open(delivery_gp_path, "w") as f:
            if fmt == "svg":
                f.write("set terminal svg size 1150,580 dynamic font 'sans,11'\n")
            else:
                f.write("set terminal pngcairo size 1200,620 font 'sans,11'\n")
            f.write(f"set output '{delivery_out_file}'\n\n")
            f.write(
                "set title 'Pointer Movement Delivery Rate across Move Velocities (5% Trimmed Mean, p5-p95 Whiskers)' font 'sans,14'\n"
            )
            f.write("set ylabel 'Target Move Delivery (%) [higher is better]'\n")
            f.write("set xlabel 'Move Speed (Duration)'\n")
            f.write("set grid ytics lc rgb '#e0e0e0' dt 2 lw 1\n")
            f.write("set datafile missing 'N/A'\n")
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
                src = (
                    f"'{os.path.basename(delivery_dat_path)}'"
                    if i == 0
                    else "''"
                )
                plot_cmds.append(
                    f"{src} using {col_avg}:{col_min}:{col_max}:xtic(1) title '{escape_gp(name)}'"
                )
            f.write("plot " + ", \\\n     ".join(plot_cmds) + "\n")

        try:
            subprocess.run(["gnuplot", os.path.basename(delivery_gp_path)], cwd=args.outdir, check=True)
            print(f"Rendered {os.path.join(args.outdir, delivery_out_file)}")
        except Exception as e:
            print(f"Warning: could not execute gnuplot: {e}", file=sys.stderr)

    # ----------------------------------------------------
    # 3. Video Frame Pacing (Passive Observation; Average Rate Removed)
    # ----------------------------------------------------
    passive_runs = [
        (name, data["passive_video"])
        for name, data in all_series
        if (data.get("passive_video") or {}).get("samples")
    ]
    if passive_runs:
        plot_cmds = []

        for name, pv in passive_runs:
            dat_filename = f"{drift_stem}_{name}.dat"
            dat_path = os.path.join(args.outdir, dat_filename)
            samples = pv.get("samples", [])
            if not samples:
                continue

            t0 = samples[0].get("t_ms", 0.0)
            sequences, missing, duplicates = passive_sequences(samples)
            dt_total = samples[-1].get("t_ms", 0.0) - t0
            dseq_total = sequences[-1]
            # Fit the observed average rate. This removes sustained drift;
            # residuals describe pacing variation, not latency or buffer growth.
            target_interval = (
                (dt_total / dseq_total) if dseq_total > 0 else 16.667
            )
            actual_fps = (
                1000.0 / target_interval if target_interval > 0 else 60.0
            )

            with open(dat_path, "w") as f:
                f.write("# t_sec pacing_residual_ms interval_ms unwrapped_seq\n")
                prev_t = None
                for s, rel_seq in zip(samples, sequences):
                    t_ms = s.get("t_ms", 0.0)
                    rel_t = t_ms - t0
                    # Arrival-time residual relative to the fitted observed rate
                    residual_ms = rel_t - (rel_seq * target_interval)
                    dt_ms = (
                        (t_ms - prev_t) if prev_t is not None else target_interval
                    )
                    prev_t = t_ms
                    f.write(f"{rel_t / 1000.0:.4f} {residual_ms:.3f} {dt_ms:.3f} {rel_seq}\n")

            plot_cmds.append(
                f"'{dat_filename}' using 1:2 with lines lw 2 title '{escape_gp(name)} ({missing} missing IDs, {duplicates} duplicates, {actual_fps:.1f} IDs/s)'"
            )

        for fmt in formats:
            drift_gp_path = os.path.join(args.outdir, drift_stem + ".gp")
            drift_out_file = f"{drift_stem}.{fmt}"

            with open(drift_gp_path, "w") as f:
                if fmt == "svg":
                    f.write("set terminal svg size 1150,600 dynamic font 'sans,11'\n")
                else:
                    f.write("set terminal pngcairo size 1200,650 font 'sans,11'\n")
                f.write(f"set output '{drift_out_file}'\n\n")
                f.write(
                    "set title 'Video Frame Pacing (Passive Observation; Average Rate Removed)' font 'sans,14'\n"
                )
                f.write(
                    "set ylabel 'Arrival-Time Residual (ms)'\n"
                )
                f.write("set xlabel 'Elapsed Time (seconds)'\n")
                f.write("set grid lc rgb '#e0e0e0' dt 2 lw 1\n")
                f.write("set key outside right top box lc rgb '#cccccc'\n\n")
                f.write("plot " + ", \\\n     ".join(plot_cmds) + "\n")

            try:
                subprocess.run(["gnuplot", os.path.basename(drift_gp_path)], cwd=args.outdir, check=True)
                print(f"Rendered {os.path.join(args.outdir, drift_out_file)}")
            except Exception as e:
                print(f"Warning: could not execute gnuplot for drift: {e}", file=sys.stderr)


if __name__ == "__main__":
    main()
