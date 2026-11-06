"""Regression checks for missing results and passive observation plots."""

import json
import math
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import plot


class PlotTests(unittest.TestCase):
    @classmethod
    def write_run(cls, root, name, samples):
        data = cls.capture_run()
        data.update({
            "series": {"key": {"samples_ms": samples}},
            "moves": [{"duration_ms": 500, "sent": 100,
                       "visual": {"target_moves": samples[0]}, "samples_ms": samples}],
            "passive_video": {"samples": [{"t_ms": 0, "seq": 0}, {"t_ms": 20, "seq": 1}]},
        })
        path = root / f"{name}.json"
        path.write_text(json.dumps(data))
        return path

    @staticmethod
    def run_plot(arguments):
        output = StringIO()
        with patch.object(sys, "argv", ["plot.py", *map(str, arguments)]), \
                patch.object(plot.subprocess, "run") as render, redirect_stdout(output):
            plot.main()
        return output.getvalue(), render

    @staticmethod
    def capture_run():
        def chunk(start, end, status):
            return {"status": status, "capture": {"start_ms": start, "end_ms": end}}
        return {
            "capture": {"timeline": {
                "duration_ms": 5000,
                "samples": [[t, unique, 1.0, 0.1] for t, unique in [
                    (100, False), (500, True), (1000, True), (1499, True),
                    (2000, False), (2500, True), (3000, True), (3500, False)]],
            }},
            "scenarios": [{"name": "key", "selected_attempt": 2, "attempts": [
                {"status": "unstable", "chunks": [chunk(0, 1000, "accepted")]},
                {"status": "complete", "chunks": [chunk(1500, 2500, "accepted"),
                    chunk(2500, 3000, "inconsistent"), chunk(3000, 4000, "accepted")]},
            ]}],
        }

    def test_capture_filter_uses_selected_attempt_and_preserves_real_time_gaps(self):
        data = self.capture_run()
        self.assertEqual(plot.capture_ranges(data, "accepted"), [(1500, 2500), (3000, 4000)])
        self.assertEqual(plot.capture_ranges(data, "rejected"), [(0, 1000), (2500, 3000)])
        self.assertEqual(plot.capture_ranges(data, "all", "key"), [(0, 4000)])
        blocks = plot.capture_fps_windows(data, plot.capture_ranges(data, "accepted"))
        self.assertEqual([block[0][:3] for block in blocks], [(2.0, 1.0, 0.0), (3.5, 2.0, 1.0)])

    def test_capture_binning_keeps_silence_and_normalizes_partial_windows(self):
        data = self.capture_run()
        rows = plot.capture_fps_windows(data, [(0, 5000)])[0]
        self.assertEqual([row[1:3] for row in rows], [(2, 1), (2, 2), (2, 1), (2, 1), (0, 0)])
        self.assertEqual(plot.capture_fps_windows(data, [(2500, 3000)])[0][0][1:3], (2, 2))

    def test_skipped_buffers_count_as_received_without_diluting_pixel_timings(self):
        data = self.capture_run()
        data["capture"]["timeline"]["samples"] = [
            [100, True, 2.0, 1.0, False],
            [200, False, 0.0, 0.0, True],
            [1100, False, 0.0, 0.0, True],
        ]
        rows = plot.capture_fps_windows(data, [(0, 2000)])[0]
        self.assertEqual(rows[0][1:], (2.0, 1.0, 2.0, 1.0))
        self.assertEqual(rows[1][1:3], (1.0, 0.0))
        self.assertTrue(all(math.isnan(value) for value in rows[1][3:]))

    def test_capture_only_plots_baselines_separately_without_merging_sessions(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in ["baseline", "baseline2"]:
                (root / f"{name}.json").write_text(json.dumps(self.capture_run()))
            output = root / "plots"
            with patch.object(sys, "argv", ["plot.py", str(root), "--capture-only", "-o", str(output)]), \
                    patch.object(plot.subprocess, "run"):
                plot.main()
            fps = output / "fps"
            scripts = sorted(fps.glob("capture_*.gp"))
            self.assertEqual([script.stem for script in scripts],
                             ["capture_baseline2_session_all", "capture_baseline_session_all"])
            self.assertTrue((fps / "capture_baseline_session_all.dat").exists())
            self.assertTrue((fps / "capture_baseline2_session_all.dat").exists())
            self.assertEqual(list(output.glob("capture_*")), [])
            script = scripts[0].read_text()
            self.assertIn("#d7eed7", script)
            self.assertIn("#f4d7d7", script)
            self.assertIn("Elapsed capture-session time", script)
            self.assertIn("Distinct valid packets", script)

    def test_detailed_capture_plots_require_explicit_options(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "run.json"
            source.write_text(json.dumps(self.capture_run()))
            for option, expected_views in [
                    (["--capture-per-scenario"], ["key", "session"]),
                    (["--capture-scenario", "key"], ["key"])]:
                with self.subTest(option=option):
                    output = root / option[0].removeprefix("--")
                    with patch.object(sys, "argv", ["plot.py", str(source), "--capture-only",
                                                    "-o", str(output)] + option), \
                            patch.object(plot.subprocess, "run") as render:
                        plot.main()
                    fps = output / "fps"
                    self.assertEqual(sorted(path.stem for path in fps.glob("*.gp")),
                                     [f"capture_run_{view}_all" for view in expected_views])
                    for call in render.call_args_list:
                        self.assertEqual(Path(call.kwargs["cwd"]), fps)

    def test_absent_results_stay_missing_and_zero_is_valid(self):
        for data, key in [({}, "key"), ({}, "move_500"),
                          ({"series": {"key": {"stats": None}}}, "key")]:
            self.assertTrue(all(math.isnan(x) for x in plot.extract_stats(data, key)))
        self.assertEqual(plot.format_stats(plot.extract_delivery_stats({}, 500)),
                         "N/A N/A N/A ")
        self.assertEqual(plot.extract_stats({"series": {"key": {"samples_ms": [0]}}},
                                           "key"), (0, 0, 0))

    def test_retry_history_is_not_pooled_into_plotted_samples(self):
        data = {"version": 2, "series": {"key": {"samples_ms": [100]}},
                "scenarios": [{"name": "key", "selected_attempt": 2,
                               "attempts": [{"series": {"key": {"samples_ms": [999]}}}]}]}
        self.assertEqual(plot.extract_stats(data, "key"), (100, 100, 100))
        self.assertEqual(plot.extract_stats(plot.merge_runs([data, data]), "key"),
                         (100, 100, 100))
        data["series"] = {}
        self.assertTrue(all(math.isnan(x) for x in plot.extract_stats(data, "key")))

    def test_sequence_gaps_duplicates_and_wrap(self):
        samples = [{"seq": x} for x in [65534, 65534, 0, 1]]
        self.assertEqual(plot.passive_sequences(samples), ([0, 0, 2, 3], 1, 1))
        with self.assertRaises(ValueError):
            plot.passive_sequences([{"seq": 2}, {"seq": 1}])

    def test_grouping_still_recognizes_only_numbers_at_the_end(self):
        self.assertEqual(plot.group_key("client2.json"), "client")
        self.assertEqual(plot.group_key("baseline5-dmabuf.json"), "baseline5-dmabuf")
        self.assertEqual(plot.group_key("baseline6-dmabuf.json"), "baseline6-dmabuf")

    def test_all_baselines_pool_raw_samples_even_when_clients_are_ungrouped(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            # Unequal sample counts distinguish pooled statistics from averaging
            # two run means: the reference is 16 ms, not 15 ms.
            self.write_run(root, "baseline5-dmabuf", [10, 10])
            self.write_run(root, "baseline6-dmabuf", [20, 20, 20])
            self.write_run(root, "client", [50])
            self.write_run(root, "client2", [70])
            for mode, options, expected in [
                    ("grouped", [], "44.000 35.000 53.000"),
                    ("individual", ["--no-group"], "34.000 34.000 34.000 54.000 54.000 54.000")]:
                with self.subTest(mode=mode):
                    output = root / mode
                    console, _ = self.run_plot([root, "-o", output, *options])
                    self.assertIn("Selected baselines (2)", console)
                    lines = (output / f"latency_{mode}.dat").read_text().splitlines()
                    self.assertEqual(lines[1].strip(), '"Key Press" ' + expected)
                    header = (output / f"delivery_{mode}.dat").read_text().splitlines()[0]
                    self.assertIn("merged_baseline_tmean", header)
                    self.assertNotIn("baseline5-dmabuf_tmean", header)
                    self.assertEqual(len(list((output / "fps").glob("*.gp"))), 4)
                    self.assertTrue((output / "fps/capture_baseline5-dmabuf_session_all.dat").exists())
                    self.assertTrue((output / "fps/capture_baseline6-dmabuf_session_all.dat").exists())

    def test_explicit_reference_selection_overrides_detection_and_deduplicates_paths(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            first = self.write_run(root, "reference", [10, 10])
            second = self.write_run(root, "baseline2", [20, 20, 20])
            self.write_run(root, "baseline-ignored", [90])
            self.write_run(root, "client", [50])
            for name, options, difference, count in [
                    ("one", ["--baseline", first], 40, 1),
                    ("pooled", ["--baseline", first, "--baseline", f"{root}/./reference.json",
                                "--baseline", second], 34, 2)]:
                with self.subTest(selection=name):
                    output = root / name
                    console, _ = self.run_plot([root, "-o", output, "--no-group", *options])
                    self.assertIn(f"Selected baselines ({count})", console)
                    lines = (output / "latency_individual.dat").read_text().splitlines()
                    self.assertEqual(lines[1].strip(), '"Key Press" ' + " ".join([f"{difference:.3f}"] * 3))
                    self.assertEqual(len(list((output / "fps").glob("*.gp"))), count + 1)
                    self.assertFalse((output / "fps/capture_baseline-ignored_session_all.dat").exists())

    def test_only_baselines_automatically_plot_each_run_with_absolute_latency(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            paths = [self.write_run(root, name, [value]) for name, value in
                     [("baseline", 10), ("baseline2", 20), ("baseline3", 30)]]
            for inputs, options in [([root], []), (paths, ["--no-group"])]:
                with self.subTest(inputs=inputs):
                    output = root / "plots"
                    self.run_plot([*inputs, *options, "-o", output])
                    lines = (output / "baselines_latency.dat").read_text().splitlines()
                    self.assertEqual(lines[0].split()[2::3],
                                     ["baseline_tmean", "baseline2_tmean", "baseline3_tmean"])
                    expected = '"Key Press" ' + " ".join(f"{value:.3f}" for value in [10] * 3 + [20] * 3 + [30] * 3)
                    self.assertEqual(lines[1].strip(), expected)
                    script = (output / "baselines_latency.gp").read_text()
                    self.assertIn("set ylabel 'Latency (ms)", script)
                    self.assertIn("set yrange [0:*]", script)
                    self.assertNotIn("Net KVM", script)
                    self.assertTrue((output / "baselines_delivery.gp").exists())
                    for path in paths:
                        self.assertTrue((output / f"baselines_drift_{path.stem}.dat").exists())
                    self.assertEqual(len(list((output / "fps").glob("*.gp"))), 3)
                    self.assertFalse((output / "latency_grouped.dat").exists())

    def test_forced_baseline_comparison_ignores_clients_and_preserves_relative_charts(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_run(root, "baseline", [10])
            self.write_run(root, "baseline2", [20])
            self.write_run(root, "client", [80])
            output = root / "plots"
            self.run_plot([root, "--no-group", "-o", output])
            existing = {path: path.read_text() for path in output.glob("*individual*")}
            _, render = self.run_plot([root, "--compare-baselines", "-o", output, "--format", "both"])
            for path, contents in existing.items():
                self.assertEqual(path.read_text(), contents)
            header = (output / "baselines_latency.dat").read_text().splitlines()[0]
            self.assertNotIn("client", header)
            self.assertEqual(len(header.split()[2:]), 6)
            scripts = [call.args[0][1] for call in render.call_args_list]
            self.assertNotIn("capture_client_session_all.gp", scripts)
            self.assertEqual(scripts.count("baselines_latency.gp"), 2)
            self.assertEqual(scripts.count("baselines_delivery.gp"), 2)
            self.assertEqual(scripts.count("baselines_drift.gp"), 2)

    def test_missing_baselines_give_an_actionable_error(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.write_run(root, "client", [10])
            with self.assertRaisesRegex(SystemExit, "Use --baseline"):
                self.run_plot([root, "-o", root / "plots"])

    def test_explicit_baseline_comparison_needs_no_positional_inputs_or_default_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            first = self.write_run(root, "reference-a", [10])
            second = self.write_run(root, "reference-b", [20])
            output = root / "plots"
            isdir = plot.os.path.isdir
            with patch.object(plot.os.path, "isdir", side_effect=lambda path: False if path == "local/bench" else isdir(path)):
                self.run_plot(["--baseline", first, "--baseline", second,
                               "--compare-baselines", "-o", output])
            header = (output / "baselines_latency.dat").read_text().splitlines()[0]
            self.assertEqual(header.split()[2::3], ["reference-a_tmean", "reference-b_tmean"])

    def test_grouped_and_individual_comparisons_coexist_and_use_separate_samples(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline = root / "baseline.json"
            baseline.write_text(json.dumps({"series": {"key": {"samples_ms": [10]}}}))
            clients = [root / "client.json", root / "client2.json"]
            for path, value in zip(clients, [20, 40]):
                path.write_text(json.dumps({
                    "series": {"key": {"samples_ms": [value]}},
                    "moves": [{"duration_ms": 500, "sent": 100,
                               "visual": {"target_moves": value}}],
                    "passive_video": {"samples": [{"t_ms": 0, "seq": 0},
                                                   {"t_ms": value, "seq": 1}]},
                }))
            output = root / "plots"
            previous_files = {}
            for mode, options, names, expected_values in [
                    ("grouped", [], ["client"], "20.000 11.000 29.000"),
                    ("individual", ["--no-group"], ["client", "client2"],
                     "10.000 10.000 10.000 30.000 30.000 30.000")]:
                with self.subTest(mode=mode):
                    argv = ["plot.py", "--baseline", str(baseline),
                            *map(str, clients), "-o", str(output), *options]
                    with patch.object(sys, "argv", argv), patch.object(plot.subprocess, "run") as render:
                        plot.main()
                    for path, contents in previous_files.items():
                        self.assertEqual(path.read_text(), contents)
                    lines = (output / f"latency_{mode}.dat").read_text().splitlines()
                    self.assertEqual(lines[0].split()[2::3], [f"{name}_rel_tmean" for name in names])
                    self.assertEqual(lines[1].strip(), '"Key Press" ' + expected_values)
                    delivery = (output / f"delivery_{mode}.dat").read_text()
                    self.assertEqual("client2_tmean" in delivery, mode == "individual")
                    self.assertEqual([call.args[0][1] for call in render.call_args_list],
                                     [f"{chart}_{mode}.gp" for chart in ["latency", "delivery", "drift"]])
                    for chart in ["latency", "delivery", "drift"]:
                        script = (output / f"{chart}_{mode}.gp").read_text()
                        self.assertIn(f"set output '{chart}_{mode}.png'", script)
                        self.assertIn(f"{chart}_{mode}", script.split("plot ")[-1])
                    for name in names:
                        self.assertTrue((output / f"drift_{mode}_{name}.dat").exists())
                    previous_files = {path: path.read_text() for path in output.iterdir()}

    def test_generated_plots_label_residuals_and_preserve_missing_results(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline = root / "baseline.json"
            client = root / "client.json"
            baseline_data = self.capture_run()
            baseline_data["series"] = {"key": {"samples_ms": [10]}}
            baseline.write_text(json.dumps(baseline_data))
            client.write_text(json.dumps({
                "series": {"key": {"samples_ms": [5]}},
                "passive_video": {"samples": [
                    {"t_ms": 0, "seq": 0}, {"t_ms": 20, "seq": 1},
                    {"t_ms": 40, "seq": 2}]}}))
            output = root / "plots"
            with patch.object(sys, "argv", ["plot.py", "--baseline", str(baseline),
                                            str(client), "-o", str(output)]), \
                    patch.object(plot.subprocess, "run"):
                plot.main()
            table = (output / "latency_grouped.dat").read_text()
            self.assertIn('-5.000 -5.000 -5.000', table)
            self.assertIn('N/A N/A N/A', table)
            script = (output / "latency_grouped.gp").read_text()
            self.assertIn("set datafile missing 'N/A'", script)
            self.assertIn('set yrange [*:*]', script)
            script = (output / "drift_grouped.gp").read_text()
            self.assertIn('Average Rate Removed', script)
            self.assertNotIn('zero buffer bloat', script)
            self.assertIn('pacing_residual_ms', (output / "drift_grouped_client.dat").read_text())
            self.assertEqual([path.stem for path in (output / "fps").glob("*.gp")],
                             ["capture_baseline_session_all"])


if __name__ == "__main__":
    unittest.main()
