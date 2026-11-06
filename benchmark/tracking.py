"""Reconstruct continuous tracking lag from independent raw session clocks."""

import bisect
import math


def accepted_sweeps(data, session):
    """Keep observed positions between frames, including across invalid images.

    Lag is signed along-path error divided by constant trajectory speed. Samples
    at an update have zero duration; the preceding interval uses the old state.
    """
    raw = data.get('raw') or {}
    if not raw or not raw.get('complete'):
        return []
    windows = {w['id']: w for w in raw['windows']}
    chunks = []
    for scenario in data.get('scenarios', []):
        if scenario['name'] != 'move':
            continue
        selected = scenario.get('selected_attempt')
        if selected is None:
            continue
        for chunk in scenario['attempts'][selected - 1]['chunks']:
            if chunk['status'] == 'accepted':
                window = windows.get(chunk.get('raw_window'))
                if window is None or window.get('end_us') is None:
                    raise ValueError(f'{session}: accepted chunk lacks a closed raw window')
                chunks.append(window)
    packet_cols = {name: i for i, name in enumerate(raw['packet_columns'])}
    frame_cols = {name: i for i, name in enumerate(raw['frame_columns'])}
    positions = []
    previous_time = -1
    for row in raw['frames']:
        time = row[frame_cols['t_us']]
        if time < previous_time:
            raise ValueError(f'{session}: raw frame clock moved backwards')
        previous_time = time
        packet = row[frame_cols['packet']]
        if packet is not None and packet[packet_cols['has_pointer']]:
            positions.append((time, (packet[packet_cols['x']], packet[packet_cols['y']])))
    times = [p[0] for p in positions]
    sweeps = []
    for window in raw['windows']:
        if window['kind'] != 'movement':
            continue
        start = window['start_us']
        if not any(c['start_us'] <= start < c['end_us'] for c in chunks):
            continue
        trajectory = window['trajectory']
        duration = trajectory['duration_us']
        end = start + duration
        if duration <= 0 or window.get('end_us', 0) < end:
            raise ValueError(f'{session}: accepted movement is incomplete')
        p0, p1 = trajectory['p0'], trajectory['p1']
        dx, dy = p1[0] - p0[0], p1[1] - p0[1]
        span_sq = dx * dx + dy * dy
        if span_sq <= 0 or trajectory['units'] != 'target_abs4095':
            raise ValueError(f'{session}: invalid movement trajectory')
        index = bisect.bisect_right(times, start)
        if index == 0:
            raise ValueError(f'{session}: no observed initial cursor position')
        position = positions[index - 1][1]
        time = start
        segments, trace = [], []

        def lag(at, pos):
            # Retain small signed errors caused by coordinate rounding rather
            # than inventing a nonnegative floor. Orthogonal error is excluded.
            progress = ((pos[0] - p0[0]) * dx + (pos[1] - p0[1]) * dy) / span_sq
            return ((at - start) - progress * duration) / 1000

        while time < end:
            next_time = min(times[index], end) if index < len(times) else end
            if next_time > time:
                low, high = lag(time, position), lag(next_time, position)
                segments.append((low, high, (next_time - time) / 1000))
                trace.extend([((time - start) / 1000, low),
                              ((next_time - start) / 1000, high)])
            time = next_time
            if time < end:
                position = positions[index][1]
                index += 1
        sweeps.append({'session': session, 'window': window['id'],
                       'duration_ms': duration / 1000, 'segments': segments, 'trace': trace})
    return sweeps


def time_stats(sweeps):
    """Time-weighted mean and exact-distribution p5/p95, without trimming."""
    segments = [s for sweep in sweeps for s in sweep['segments']]
    if not segments:
        return (math.nan,) * 3
    weight = sum(dt for _, _, dt in segments)
    mean = sum((a + b) * 0.5 * dt for a, b, dt in segments) / weight
    minimum = min(min(a, b) for a, b, _ in segments)
    maximum = max(max(a, b) for a, b, _ in segments)

    def percentile(q):
        left, right = minimum, maximum
        for _ in range(60):
            value = (left + right) / 2
            below = 0.0
            for a, b, dt in segments:
                a, b = min(a, b), max(a, b)
                fraction = float(value >= a) if a == b else max(0, min(1, (value - a) / (b - a)))
                below += dt * fraction
            if below < q * weight:
                left = value
            else:
                right = value
        return (left + right) / 2

    return mean, percentile(0.05), percentile(0.95)
