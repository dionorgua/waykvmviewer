"""Tracking math, acceptance filtering, independent clocks and plot regression."""
import copy
import math
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace

import plot
from tracking import accepted_sweeps, time_stats


class TrackingTests(unittest.TestCase):
    @staticmethod
    def recording(updates=(), duration=1000000, offset=0):
        return {
            'raw': {'complete': True, 'frame_columns': ['t_us', 'packet'],
                    'packet_columns': ['has_pointer', 'x', 'y'],
                    'frames': [[offset, [True, 0, 0]]] +
                              [[offset+t, None if pos is None else [True, pos, 0]] for t, pos in updates],
                    'windows': [
                        {'id': 0, 'kind': 'chunk', 'start_us': offset, 'end_us': offset+duration+1},
                        {'id': 1, 'kind': 'movement', 'start_us': offset, 'end_us': offset+duration,
                         'trajectory': {'p0': [0, 0], 'p1': [1000, 0], 'duration_us': duration,
                                        'units': 'target_abs4095'}}]},
            'scenarios': [{'name': 'move', 'selected_attempt': 1, 'attempts': [
                {'chunks': [{'status': 'accepted', 'raw_window': 0}]}]}],
        }

    def test_one_fps_counts_whole_stale_interval_and_final_tail(self):
        sweeps = accepted_sweeps(self.recording([(1000000, 1000)]), 'slow')
        for actual, expected in zip(time_stats(sweeps), [500, 50, 950]):
            self.assertAlmostEqual(actual, expected)
        self.assertEqual(sweeps[0]['trace'], [(0, 0), (1000, 1000)])

    def test_sixty_fps_has_half_frame_mean_without_matching_inputs(self):
        data = self.recording([(i * 1000000 / 60, i * 1000 / 60) for i in range(1, 61)])
        stats = time_stats(accepted_sweeps(data, 'fast'))
        for actual, expected in zip(stats, [1000/120, 1000/60*0.05, 1000/60*0.95]):
            self.assertAlmostEqual(actual, expected)

    def test_duplicates_and_invalid_frames_do_not_refresh_stale_position(self):
        data = self.recording([(250000, 0), (500000, None), (750000, 0)])
        self.assertAlmostEqual(time_stats(accepted_sweeps(data, 'duplicates'))[0], 500)

    def test_irregular_intervals_are_time_weighted_and_have_vertical_drops(self):
        sweeps = accepted_sweeps(self.recording([(250000, 250), (750000, 750)]), 'uneven')
        for actual, expected in zip(time_stats(sweeps), [187.5, 50/3, 450]):
            self.assertAlmostEqual(actual, expected)
        self.assertIn((250, 250), sweeps[0]['trace'])
        self.assertIn((250, 0), sweeps[0]['trace'])

    def test_transport_age_adds_to_frame_waiting(self):
        data = self.recording()
        data['raw']['windows'][1]['trajectory'].update(p0=[1000, 0], p1=[2000, 0])
        data['raw']['frames'][0][1] = [True, 900, 0]
        for actual, expected in zip(time_stats(accepted_sweeps(data, 'delayed')), [600, 150, 1050]):
            self.assertAlmostEqual(actual, expected)

    def test_merge_preserves_clocks_provenance_and_weights_duration(self):
        first = accepted_sweeps(self.recording(), 'a')
        second = accepted_sweeps(self.recording(duration=250000, offset=1000000000), 'b')
        merged = plot.merge_runs([{'_tracking': first}, {'_tracking': second}])['_tracking']
        self.assertEqual([s['session'] for s in merged], ['a', 'b'])
        self.assertAlmostEqual(time_stats(merged)[0], 425)
        self.assertAlmostEqual(time_stats(merged)[2], 937.5)

    def test_rejected_attempts_and_chunks_are_excluded_without_losing_other_sweeps(self):
        data = self.recording()
        rejected = copy.deepcopy(data['scenarios'][0]['attempts'][0])
        data['scenarios'][0]['attempts'].insert(0, rejected)
        data['scenarios'][0]['selected_attempt'] = 2
        self.assertEqual(len(accepted_sweeps(data, 'retry')), 1)
        data['scenarios'][0]['attempts'][1]['chunks'][0]['status'] = 'inconsistent'
        self.assertEqual(accepted_sweeps(data, 'retry'), [])
        self.assertTrue(all(math.isnan(x) for x in time_stats([])))

    def test_missing_initial_state_incomplete_scope_and_backwards_clock_are_errors(self):
        for change in ['initial', 'scope', 'clock']:
            data = self.recording()
            if change == 'initial': data['raw']['frames'] = []
            if change == 'scope': data['raw']['windows'][1]['end_us'] = 1
            if change == 'clock': data['raw']['frames'].append([-1, [True, 0, 0]])
            with self.assertRaises(ValueError):
                accepted_sweeps(data, change)
        data = self.recording()
        data['raw']['complete'] = False
        self.assertEqual(accepted_sweeps(data, 'overflow'), [])

    def test_preview_limit_does_not_limit_summary_or_connect_sweeps(self):
        sweeps = accepted_sweeps(self.recording(), 'source') * 3
        with tempfile.TemporaryDirectory() as directory:
            args = SimpleNamespace(outdir=directory, format='png', tracking_sweeps=2, tracking_offset=1)
            with patch.object(plot.subprocess, 'run'):
                plot.plot_tracking_runs([('test', {'_tracking': sweeps})], args, 'tracking_individual')
            summary = (Path(directory) / 'tracking_individual.dat').read_text()
            self.assertIn('500.000 50.000 950.000', summary)
            trace = next((Path(directory) / 'tracking').glob('*.dat')).read_text()
            self.assertEqual(trace.count('# sweep='), 2)
            self.assertEqual(trace.count('source'), 3)  # Header plus source on each block.
            self.assertIn('Sweep 2', next((Path(directory) / 'tracking').glob('*.gp')).read_text())

    def test_offset_past_last_sweep_keeps_summary_without_empty_plot(self):
        sweeps = accepted_sweeps(self.recording(), 'source')
        with tempfile.TemporaryDirectory() as directory:
            args = SimpleNamespace(outdir=directory, format='png', tracking_sweeps=3, tracking_offset=10)
            with patch.object(plot.subprocess, 'run') as render:
                plot.plot_tracking_runs([('test', {'_tracking': sweeps})], args, 'tracking_grouped')
            self.assertEqual(render.call_count, 1)  # Summary only.
            self.assertFalse(list((Path(directory) / 'tracking').glob('*.gp')))


if __name__ == '__main__':
    unittest.main()
