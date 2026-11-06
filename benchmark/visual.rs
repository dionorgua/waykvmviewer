//! Visual HDMI+PipeWire observer for end-to-end HID-to-photon benchmarking.

use crate::{
    capture::{FrameMemory, FrameView, init_gstreamer, run_pipewire_frames},
    capture_timing::{CaptureMetrics, CapturePhase, CaptureReport, RateState},
    detection::{PixelFormat, pixel_rgb32, validate_rgb32_layout},
    hid::{TargetEvent, TargetPayload},
    raw::RawLog,
    visual_wire::{self, BODY_BITS, PACKET_LEN, rotate_body},
};
use evdev::KeyCode;
use std::{
    io,
    os::fd::OwnedFd,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::SyncSender,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(test)]
const PANEL_X_FRAC: f64 = 0.10;
#[cfg(test)]
const PANEL_W_FRAC: f64 = 0.80;
#[cfg(test)]
const PANEL_Y_FRAC: f64 = 0.06;
#[cfg(test)]
const PANEL_H_FRAC: f64 = 0.22;

const GRID_COLS: usize = 20;
const GRID_ROWS: usize = 10;
const DATA_COL_START: usize = 2;
const DATA_COLS: usize = 16;
const FLAG_HAS_POINTER: u8 = 0x01;
const FLAG_HEALTH_SUPPORTED: u8 = 0x02;
const HEALTH_COUNTER_SHIFT: u32 = 2;
const MAX_ABS_COORD: u16 = 4095;
const RING_CAPACITY: usize = 3;
const MIN_REF_CONTRAST: u32 = 40;
const UNLOCKED_SCAN_BACKOFF: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VisualStatsSnapshot {
    pub target_moves: u64,
    pub target_frames: u64,
    pub captured_frames: u64,
    pub rejected_frames: u64,
}

impl VisualStatsSnapshot {
    pub fn delta_since(self, earlier: Self) -> Self {
        Self {
            target_moves: self.target_moves.saturating_sub(earlier.target_moves),
            target_frames: self.target_frames.saturating_sub(earlier.target_frames),
            captured_frames: self.captured_frames.saturating_sub(earlier.captured_frames),
            rejected_frames: self.rejected_frames.saturating_sub(earlier.rejected_frames),
        }
    }
}

#[derive(Default)]
pub struct VisualCounters {
    target_moves: AtomicU64,
    target_frames: AtomicU64,
    captured_frames: AtomicU64,
    rejected_frames: AtomicU64,
}

impl VisualCounters {
    pub fn snapshot(&self) -> VisualStatsSnapshot {
        VisualStatsSnapshot {
            target_moves: self.target_moves.load(Ordering::Relaxed),
            target_frames: self.target_frames.load(Ordering::Relaxed),
            captured_frames: self.captured_frames.load(Ordering::Relaxed),
            rejected_frames: self.rejected_frames.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PassiveSample {
    pub t_ms: f64,
    pub seq: u16,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PassiveReport {
    pub duration_s: f64,
    pub target_frames: u64,
    pub captured_frames: u64,
    pub dropped_frames: u64,
    pub duplicate_frames: u64,
    pub rejected_frames: u64,
    pub min_interval_ms: f64,
    pub max_interval_ms: f64,
    pub mean_interval_ms: f64,
    pub median_interval_ms: f64,
    pub p95_interval_ms: f64,
    pub samples: Vec<PassiveSample>,
}

#[derive(Clone, Debug)]
struct PassiveCollector {
    start_time: Instant,
    duration: Duration,
    start_seq: Option<u16>,
    samples: Vec<PassiveSample>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyTransition {
    pub code: u16,
    pub pressed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualPacket {
    pub has_pointer: bool,
    /// None means monitoring is unavailable; Some(0) is a supported counter at zero.
    /// The wire counter wraps modulo 64.
    pub health_counter: Option<u8>,
    pub frame_seq: u16,
    pub move_seq: u16,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub key_seq: u16,
    /// Slot `0` is `key_seq - 1` (newest), slot `1` is `key_seq - 2`, slot `2` is `key_seq - 3`.
    pub ring: [KeyTransition; RING_CAPACITY],
}

impl VisualPacket {
    #[cfg(test)]
    pub fn encode(self) -> [u8; PACKET_LEN] {
        let mut bytes = [0_u8; PACKET_LEN];
        bytes[1] = if self.has_pointer {
            FLAG_HAS_POINTER
        } else {
            0
        };
        if let Some(counter) = self.health_counter {
            bytes[1] |= FLAG_HEALTH_SUPPORTED | ((counter & 0x3f) << HEALTH_COUNTER_SHIFT);
        }
        bytes[2..4].copy_from_slice(&self.frame_seq.to_be_bytes());
        bytes[4..6].copy_from_slice(&self.move_seq.to_be_bytes());
        bytes[6..8].copy_from_slice(&self.cursor_x.to_be_bytes());
        bytes[8..10].copy_from_slice(&self.cursor_y.to_be_bytes());
        bytes[10..12].copy_from_slice(&self.key_seq.to_be_bytes());
        for (index, item) in self.ring.iter().enumerate() {
            let word = (u16::from(item.pressed) << 15) | (item.code & 0x7FFF);
            let offset = 12 + index * 2;
            bytes[offset..offset + 2].copy_from_slice(&word.to_be_bytes());
        }
        let crc = visual_wire::crc16_ccitt(&bytes[1..18]);
        bytes[18..20].copy_from_slice(&crc.to_be_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8; PACKET_LEN]) -> Option<Self> {
        let shift = usize::from(bytes[0]);
        if shift >= BODY_BITS {
            return None;
        }
        let bytes = rotate_body(bytes, BODY_BITS - shift);
        let flags = bytes[1];
        if flags & FLAG_HEALTH_SUPPORTED == 0 && flags >> HEALTH_COUNTER_SHIFT != 0 {
            return None;
        }
        let expected_crc = u16::from_be_bytes([bytes[18], bytes[19]]);
        if visual_wire::crc16_ccitt(&bytes[1..18]) != expected_crc {
            return None;
        }
        let cursor_x = u16::from_be_bytes([bytes[6], bytes[7]]);
        let cursor_y = u16::from_be_bytes([bytes[8], bytes[9]]);
        if cursor_x > MAX_ABS_COORD || cursor_y > MAX_ABS_COORD {
            return None;
        }
        let mut ring = [KeyTransition {
            code: 0,
            pressed: false,
        }; RING_CAPACITY];
        for (index, slot) in ring.iter_mut().enumerate() {
            let offset = 12 + index * 2;
            let word = u16::from_be_bytes([bytes[offset], bytes[offset + 1]]);
            *slot = KeyTransition {
                code: word & 0x7FFF,
                pressed: (word & 0x8000) != 0,
            };
        }
        Some(Self {
            has_pointer: (flags & FLAG_HAS_POINTER) != 0,
            health_counter: (flags & FLAG_HEALTH_SUPPORTED != 0)
                .then_some(flags >> HEALTH_COUNTER_SHIFT),
            frame_seq: u16::from_be_bytes([bytes[2], bytes[3]]),
            move_seq: u16::from_be_bytes([bytes[4], bytes[5]]),
            cursor_x,
            cursor_y,
            key_seq: u16::from_be_bytes([bytes[10], bytes[11]]),
            ring,
        })
    }
}

#[derive(Clone, Debug)]
pub struct LockedGrid {
    frame_width: usize,
    frame_height: usize,
    px0: f64,
    py0: f64,
    pw: f64,
    ph: f64,
    col_centers: [usize; GRID_COLS],
    row_centers: [usize; GRID_ROWS],
}

impl LockedGrid {
    fn from_bounds(
        frame_width: usize,
        frame_height: usize,
        px0: f64,
        py0: f64,
        pw: f64,
        ph: f64,
    ) -> Option<Self> {
        if frame_width < 40 || frame_height < 30 || pw < 100.0 || ph < 30.0 {
            return None;
        }
        let max_x = frame_width.checked_sub(2)?;
        let max_y = frame_height.checked_sub(2)?;
        let mut col_centers = [0_usize; GRID_COLS];
        for (col, slot) in col_centers.iter_mut().enumerate() {
            let cx = (px0 + (col as f64 + 0.5) * (pw / GRID_COLS as f64)).round() as isize;
            if cx < 1 || (cx as usize) > max_x {
                return None;
            }
            *slot = cx as usize;
        }
        let mut row_centers = [0_usize; GRID_ROWS];
        for (row, slot) in row_centers.iter_mut().enumerate() {
            let cy = (py0 + (row as f64 + 0.5) * (ph / GRID_ROWS as f64)).round() as isize;
            if cy < 1 || (cy as usize) > max_y {
                return None;
            }
            *slot = cy as usize;
        }
        Some(Self {
            frame_width,
            frame_height,
            px0,
            py0,
            pw,
            ph,
            col_centers,
            row_centers,
        })
    }

    pub fn decode(
        &self,
        data: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        format: PixelFormat,
    ) -> Option<VisualPacket> {
        if width != self.frame_width || height != self.frame_height {
            return None;
        }
        // Verify left Red finder bar (col 0) and right Green finder bar (col 19).
        let left_x = self.col_centers[0];
        let right_x = self.col_centers[GRID_COLS - 1];
        for &cy in &self.row_centers {
            let (lr, lg, lb) = patch_rgb3x3(data, stride, format, left_x, cy);
            let (rr, rg, rb) = patch_rgb3x3(data, stride, format, right_x, cy);
            if !is_red(lr, lg, lb) || !is_green(rr, rg, rb) {
                return None;
            }
        }

        // Calibrate black/white luminance threshold from alternating ref cols 1 and 18.
        let ref_left_x = self.col_centers[1];
        let ref_right_x = self.col_centers[GRID_COLS - 2];
        let mut min_white = u32::MAX;
        let mut max_black = 0_u32;
        let mut sum_white = 0_u32;
        let mut sum_black = 0_u32;
        for (row, &cy) in self.row_centers.iter().enumerate() {
            let l_luma = luma(patch_rgb3x3(data, stride, format, ref_left_x, cy));
            let r_luma = luma(patch_rgb3x3(data, stride, format, ref_right_x, cy));
            let (white, black) = if row % 2 == 0 {
                (l_luma, r_luma)
            } else {
                (r_luma, l_luma)
            };
            min_white = min_white.min(white);
            max_black = max_black.max(black);
            sum_white += white;
            sum_black += black;
        }
        if min_white < max_black + MIN_REF_CONTRAST {
            return None;
        }
        let threshold = (sum_white / 10 + sum_black / 10) / 2;

        // Decode 16x10 = 160 data bits (2 bytes per row, MSB first).
        let mut bytes = [0_u8; PACKET_LEN];
        for (row, &cy) in self.row_centers.iter().enumerate() {
            for dcol in 0..DATA_COLS {
                let cx = self.col_centers[DATA_COL_START + dcol];
                let cell_luma = luma(patch_rgb3x3(data, stride, format, cx, cy));
                if cell_luma >= threshold {
                    let bit_index = row * DATA_COLS + dcol;
                    bytes[bit_index >> 3] |= 0x80 >> (bit_index & 7);
                }
            }
        }
        VisualPacket::decode(&bytes)
    }
}

pub fn find_grid(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    format: PixelFormat,
) -> io::Result<Option<(LockedGrid, VisualPacket)>> {
    validate_rgb32_layout(data, width, height, stride)?;
    if width < 120 || height < 40 {
        return Ok(None);
    }
    let step_y = (height / 140).clamp(1, 16);
    let mut red_runs = Vec::new();
    let mut green_runs = Vec::new();

    let mut y = step_y / 2;
    while y < height {
        scan_color_runs(
            data,
            width,
            stride,
            format,
            y,
            &mut red_runs,
            &mut green_runs,
        );
        for &(r0, r1) in &red_runs {
            let r_len = (r1 - r0) as f64;
            for &(g0, g1) in &green_runs {
                if g0 <= r1 {
                    continue;
                }
                let span_w = (g1 - r0) as f64;
                let cw = span_w / GRID_COLS as f64;
                if cw < 5.0 {
                    continue;
                }
                let g_len = (g1 - g0) as f64;
                if r_len < 0.40 * cw || r_len > 1.70 * cw || g_len < 0.40 * cw || g_len > 1.70 * cw
                {
                    continue;
                }
                let rx_mid = (r0 + r1) / 2;
                let gx_mid = (g0 + g1) / 2;
                let (ry0, ry1) = vertical_span(data, height, stride, format, rx_mid, y, is_red);
                let (gy0, gy1) = vertical_span(data, height, stride, format, gx_mid, y, is_green);
                let rh = ry1.saturating_sub(ry0);
                let gh = gy1.saturating_sub(gy0);
                if rh < 30 || gh < 30 {
                    continue;
                }
                let v_tol = (rh.max(gh) / 5).max(4);
                if ry0.abs_diff(gy0) > v_tol || ry1.abs_diff(gy1) > v_tol {
                    continue;
                }
                let y_mid = (ry0 + ry1 + gy0 + gy1) / 4;
                let (px0, _) = horizontal_span(data, width, stride, format, rx_mid, y_mid, is_red);
                let (_, px1) =
                    horizontal_span(data, width, stride, format, gx_mid, y_mid, is_green);
                if px1 <= px0 {
                    continue;
                }
                let py0 = (ry0 + gy0) as f64 * 0.5;
                let py1 = (ry1 + gy1) as f64 * 0.5;
                if let Some(grid) = LockedGrid::from_bounds(
                    width,
                    height,
                    px0 as f64,
                    py0,
                    (px1 - px0) as f64,
                    py1 - py0,
                ) && let Some(packet) = grid.decode(data, width, height, stride, format)
                {
                    return Ok(Some((grid, packet)));
                }
            }
        }
        y += step_y;
    }
    Ok(None)
}

fn scan_color_runs(
    data: &[u8],
    width: usize,
    stride: usize,
    format: PixelFormat,
    y: usize,
    red_runs: &mut Vec<(usize, usize)>,
    green_runs: &mut Vec<(usize, usize)>,
) {
    red_runs.clear();
    green_runs.clear();
    let mut red_start = None;
    let mut green_start = None;
    for x in 0..width {
        let (r, g, b) = pixel_rgb32(data, stride, format, x, y);
        if is_red(r, g, b) {
            if red_start.is_none() {
                red_start = Some(x);
            }
        } else if let Some(start) = red_start.take()
            && x - start >= 4
        {
            red_runs.push((start, x));
        }

        if is_green(r, g, b) {
            if green_start.is_none() {
                green_start = Some(x);
            }
        } else if let Some(start) = green_start.take()
            && x - start >= 4
        {
            green_runs.push((start, x));
        }
    }
    if let Some(start) = red_start
        && width - start >= 4
    {
        red_runs.push((start, width));
    }
    if let Some(start) = green_start
        && width - start >= 4
    {
        green_runs.push((start, width));
    }
}

fn vertical_span(
    data: &[u8],
    height: usize,
    stride: usize,
    format: PixelFormat,
    x: usize,
    y: usize,
    predicate: fn(u8, u8, u8) -> bool,
) -> (usize, usize) {
    let mut top = y;
    while top > 0 {
        let (r, g, b) = pixel_rgb32(data, stride, format, x, top - 1);
        if !predicate(r, g, b) {
            break;
        }
        top -= 1;
    }
    let mut bottom = y + 1;
    while bottom < height {
        let (r, g, b) = pixel_rgb32(data, stride, format, x, bottom);
        if !predicate(r, g, b) {
            break;
        }
        bottom += 1;
    }
    (top, bottom)
}

fn horizontal_span(
    data: &[u8],
    width: usize,
    stride: usize,
    format: PixelFormat,
    x: usize,
    y: usize,
    predicate: fn(u8, u8, u8) -> bool,
) -> (usize, usize) {
    let mut left = x;
    while left > 0 {
        let (r, g, b) = pixel_rgb32(data, stride, format, left - 1, y);
        if !predicate(r, g, b) {
            break;
        }
        left -= 1;
    }
    let mut right = (x + 1).min(width);
    while right < width {
        let (r, g, b) = pixel_rgb32(data, stride, format, right, y);
        if !predicate(r, g, b) {
            break;
        }
        right += 1;
    }
    (left, right)
}

#[inline]
fn patch_rgb3x3(
    data: &[u8],
    stride: usize,
    format: PixelFormat,
    cx: usize,
    cy: usize,
) -> (u8, u8, u8) {
    let mut sr = 0_u32;
    let mut sg = 0_u32;
    let mut sb = 0_u32;
    for y in (cy - 1)..=(cy + 1) {
        for x in (cx - 1)..=(cx + 1) {
            let (r, g, b) = pixel_rgb32(data, stride, format, x, y);
            sr += u32::from(r);
            sg += u32::from(g);
            sb += u32::from(b);
        }
    }
    ((sr / 9) as u8, (sg / 9) as u8, (sb / 9) as u8)
}

#[inline]
fn luma((r, g, b): (u8, u8, u8)) -> u32 {
    (u32::from(r) * 77 + u32::from(g) * 150 + u32::from(b) * 29) >> 8
}

#[inline]
fn is_red(r: u8, g: u8, b: u8) -> bool {
    r >= 135 && g <= 105 && b <= 105 && r.saturating_sub(g.max(b)) >= 65
}

#[inline]
fn is_green(r: u8, g: u8, b: u8) -> bool {
    g >= 135 && r <= 105 && b <= 105 && g.saturating_sub(r.max(b)) >= 65
}

/// Last valid visual feedback and cumulative health changes (including support changes).
#[derive(Clone, Copy, Debug, Default)]
pub struct HealthSnapshot {
    pub counter: Option<u8>,
    pub changes: u64,
    pub arrived_at: Option<Instant>,
}

/// Stateful per-frame packet differ that turns 60 Hz visual state snapshots into discrete HID events.
pub struct VisualDecoder {
    raw: RawLog,
    cached_grid: Option<LockedGrid>,
    locked: bool,
    next_scan_at: Option<Instant>,
    prev_frame_seq: Option<u16>,
    last_packet: Option<VisualPacket>,
    prev_move_seq: Option<u16>,
    prev_key_seq: Option<u16>,
    prev_cursor: Option<(u16, u16)>,
    passive: Option<PassiveCollector>,
    health: HealthSnapshot,
}

impl Default for VisualDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VisualDecoder {
    pub fn new() -> Self {
        Self {
            raw: RawLog::default(),
            cached_grid: None,
            locked: false,
            next_scan_at: None,
            prev_frame_seq: None,
            last_packet: None,
            prev_move_seq: None,
            prev_key_seq: None,
            prev_cursor: None,
            passive: None,
            health: HealthSnapshot::default(),
        }
    }

    pub fn lock(&mut self) -> io::Result<()> {
        let grid = self.cached_grid.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Cannot lock visual target geometry before a valid native target frame is observed",
            )
        })?;
        self.locked = true;
        eprintln!(
            "Locked visual target panel ({:.0}x{:.0} at {:.0},{:.0} in {}x{} capture)",
            grid.pw, grid.ph, grid.px0, grid.py0, grid.frame_width, grid.frame_height,
        );
        Ok(())
    }

    pub fn observe_frame(
        &mut self,
        frame: &FrameView<'_>,
        counters: &VisualCounters,
        out: &mut Vec<TargetEvent>,
    ) -> io::Result<()> {
        let decoded = self.decode_panel(frame);
        self.raw
            .frame(frame.arrived_at, decoded.as_ref().ok().copied().flatten())?;
        let Some(packet) = decoded? else {
            if self.locked {
                counters.rejected_frames.fetch_add(1, Ordering::Relaxed);
                log::debug!(
                    "Ignored frame failing locked visual CRC/reference check (pts={:?})",
                    frame.pts
                );
            }
            return Ok(());
        };

        self.observe_packet(frame, packet, counters, out)
    }

    /// Find a CRC-valid panel once, then only sample its fixed cell locations.
    /// A later failure never triggers another full-frame search.
    pub fn decode_fixed_panel(
        &mut self,
        frame: &FrameView<'_>,
    ) -> io::Result<Option<VisualPacket>> {
        let packet = self.decode_panel(frame)?;
        if packet.is_some() && !self.locked {
            self.lock()?;
        }
        Ok(packet)
    }

    fn decode_panel(&mut self, frame: &FrameView<'_>) -> io::Result<Option<VisualPacket>> {
        let width = frame.width as usize;
        let height = frame.height as usize;

        let packet = if self.locked {
            let Some(grid) = self.cached_grid.as_ref() else {
                return Err(io::Error::other(
                    "Visual decoder marked locked without grid",
                ));
            };
            if width != grid.frame_width || height != grid.frame_height {
                return Err(io::Error::other(format!(
                    "Capture stream size changed from {}x{} to {width}x{height} during benchmark",
                    grid.frame_width, grid.frame_height
                )));
            }
            return Ok(grid.decode(frame.data, width, height, frame.stride, frame.format));
        } else {
            let fast = self.cached_grid.as_ref().and_then(|grid| {
                grid.decode(frame.data, width, height, frame.stride, frame.format)
            });
            match fast {
                Some(packet) => packet,
                None => {
                    if let Some(next_at) = self.next_scan_at
                        && frame.arrived_at < next_at
                    {
                        return Ok(None);
                    }
                    match find_grid(frame.data, width, height, frame.stride, frame.format)? {
                        Some((grid, packet)) => {
                            log::debug!(
                                "Discovered visual target panel at ({:.0}, {:.0}) {:.0}x{:.0}",
                                grid.px0,
                                grid.py0,
                                grid.pw,
                                grid.ph
                            );
                            self.cached_grid = Some(grid);
                            self.next_scan_at = None;
                            packet
                        }
                        None => {
                            self.next_scan_at = Some(frame.arrived_at + UNLOCKED_SCAN_BACKOFF);
                            return Ok(None);
                        }
                    }
                }
            }
        };
        Ok(Some(packet))
    }

    fn observe_packet(
        &mut self,
        frame: &FrameView<'_>,
        packet: VisualPacket,
        counters: &VisualCounters,
        out: &mut Vec<TargetEvent>,
    ) -> io::Result<()> {
        self.last_packet = Some(packet);
        if self.health.arrived_at.is_some() && self.health.counter != packet.health_counter {
            self.health.changes = self.health.changes.saturating_add(1);
        }
        self.health.counter = packet.health_counter;
        self.health.arrived_at = Some(frame.arrived_at);
        counters.captured_frames.fetch_add(1, Ordering::Relaxed);
        if let Some(prev) = self.prev_frame_seq {
            let delta = packet.frame_seq.wrapping_sub(prev);
            if delta < 0x8000 {
                counters
                    .target_frames
                    .fetch_add(u64::from(delta), Ordering::Relaxed);
            }
        }
        self.prev_frame_seq = Some(packet.frame_seq);

        if let Some(ref mut collector) = self.passive {
            let elapsed = frame
                .arrived_at
                .saturating_duration_since(collector.start_time);
            if elapsed <= collector.duration {
                let start_seq = *collector.start_seq.get_or_insert(packet.frame_seq);
                let rel_seq = packet.frame_seq.wrapping_sub(start_seq);
                collector.samples.push(PassiveSample {
                    t_ms: elapsed.as_secs_f64() * 1000.0,
                    seq: rel_seq,
                });
            }
        }

        if let Some(prev) = self.prev_move_seq {
            let delta = packet.move_seq.wrapping_sub(prev);
            if delta < 0x8000 {
                counters
                    .target_moves
                    .fetch_add(u64::from(delta), Ordering::Relaxed);
            }
        }
        self.prev_move_seq = Some(packet.move_seq);

        // First valid packet establishes baseline sequence numbers so pre-existing keys/cursor
        // from before capture started are not replayed as new transitions.
        let Some(prev_key_seq) = self.prev_key_seq else {
            self.prev_key_seq = Some(packet.key_seq);
            if packet.has_pointer {
                self.prev_cursor = Some((packet.cursor_x, packet.cursor_y));
            }
            return Ok(());
        };

        let key_delta = packet.key_seq.wrapping_sub(prev_key_seq);
        if key_delta > RING_CAPACITY as u16 {
            return Err(io::Error::other(format!(
                "Visual target dropped key transitions ({key_delta} transitions occurred between two captured frames; max supported is {RING_CAPACITY})"
            )));
        }
        self.prev_key_seq = Some(packet.key_seq);
        for idx in (0..usize::from(key_delta)).rev() {
            let transition = packet.ring[idx];
            if transition.code > 0 {
                out.push(TargetEvent {
                    arrived_at: frame.arrived_at,
                    payload: TargetPayload::Key(
                        KeyCode(transition.code),
                        i32::from(transition.pressed),
                    ),
                });
            }
        }

        if packet.has_pointer {
            let pos = (packet.cursor_x, packet.cursor_y);
            if self.prev_cursor != Some(pos) {
                self.prev_cursor = Some(pos);
                out.push(TargetEvent {
                    arrived_at: frame.arrived_at,
                    payload: TargetPayload::Abs([f64::from(pos.0), f64::from(pos.1)]),
                });
            }
        }
        Ok(())
    }
}

pub struct VisualHandle {
    metrics: Arc<Mutex<CaptureMetrics>>,
    decoder: Arc<Mutex<VisualDecoder>>,
    counters: Arc<VisualCounters>,
}

impl VisualHandle {
    pub fn reset_capture_reference(
        &self,
        drop_pct: u8,
        timing: crate::capture_quality::CaptureTimingOptions,
    ) -> io::Result<()> {
        let mut metrics = self
            .metrics
            .lock()
            .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?;
        let now = Instant::now();
        metrics.reset_reference(now, drop_pct);
        metrics.configure_timing(now, timing);
        Ok(())
    }

    pub fn capture_rate(&self) -> io::Result<RateState> {
        Ok(self
            .metrics
            .lock()
            .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
            .poll(Instant::now()))
    }

    pub fn set_capture_phase(&self, phase: CapturePhase) -> io::Result<()> {
        self.metrics
            .lock()
            .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
            .set_phase(phase, Instant::now());
        Ok(())
    }

    pub fn begin_capture_scope(&self) -> io::Result<()> {
        self.metrics
            .lock()
            .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
            .begin_scope(Instant::now());
        Ok(())
    }

    pub fn end_capture_scope(&self) -> io::Result<Option<CaptureReport>> {
        Ok(self
            .metrics
            .lock()
            .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
            .end_scope(Instant::now()))
    }

    pub fn capture_report(&self) -> io::Result<CaptureReport> {
        Ok(self
            .metrics
            .lock()
            .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
            .report(Instant::now()))
    }

    pub fn health(&self) -> io::Result<HealthSnapshot> {
        self.decoder
            .lock()
            .map(|decoder| decoder.health)
            .map_err(|_| io::Error::other("Visual decoder lock poisoned"))
    }

    pub fn lock_grid(&self) -> io::Result<()> {
        let mut decoder = self
            .decoder
            .lock()
            .map_err(|_| io::Error::other("Visual decoder lock poisoned"))?;
        decoder.lock()
    }

    pub fn stats(&self) -> VisualStatsSnapshot {
        self.counters.snapshot()
    }

    pub fn rejected_frames(&self) -> u64 {
        self.counters.rejected_frames.load(Ordering::Relaxed)
    }

    pub fn start_passive(&self, duration: Duration) -> io::Result<()> {
        let mut decoder = self
            .decoder
            .lock()
            .map_err(|_| io::Error::other("Visual decoder lock poisoned"))?;
        decoder.passive = Some(PassiveCollector {
            start_time: Instant::now(),
            duration,
            start_seq: None,
            samples: Vec::with_capacity(duration.as_secs() as usize * 70),
        });
        Ok(())
    }

    pub fn finish_passive(&self, start_rejected: u64) -> io::Result<Option<PassiveReport>> {
        let mut decoder = self
            .decoder
            .lock()
            .map_err(|_| io::Error::other("Visual decoder lock poisoned"))?;
        let collector = decoder.passive.take();
        let Some(collector) = collector else {
            return Ok(None);
        };
        if collector.samples.is_empty() {
            return Ok(None);
        }
        let captured_frames = collector.samples.len() as u64;
        let mut target_frames = 0_u64;
        let mut dropped_frames = 0_u64;
        let mut duplicate_frames = 0_u64;
        let mut intervals = Vec::with_capacity(collector.samples.len().saturating_sub(1));
        for i in 1..collector.samples.len() {
            let prev = &collector.samples[i - 1];
            let curr = &collector.samples[i];
            let delta_seq = curr.seq.wrapping_sub(prev.seq);
            if delta_seq >= 0x8000 {
                return Err(io::Error::other(
                    "Target frame sequence moved backwards during passive observation",
                ));
            }
            target_frames += u64::from(delta_seq);
            dropped_frames += u64::from(delta_seq.saturating_sub(1));
            duplicate_frames += u64::from(delta_seq == 0);
            let dt = (curr.t_ms - prev.t_ms).max(0.0);
            intervals.push(dt);
        }
        let curr_rejected = self.counters.rejected_frames.load(Ordering::Relaxed);
        let rejected_frames = curr_rejected.saturating_sub(start_rejected);

        let (min, max, mean, median, p95) = if intervals.is_empty() {
            (0.0, 0.0, 0.0, 0.0, 0.0)
        } else {
            intervals.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let min = intervals[0];
            let max = *intervals.last().unwrap_or(&0.0);
            let sum: f64 = intervals.iter().sum();
            let mean = sum / intervals.len() as f64;
            let median = intervals[intervals.len() / 2];
            let p95_idx = ((intervals.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(intervals.len() - 1);
            let p95 = intervals[p95_idx];
            (min, max, mean, median, p95)
        };

        Ok(Some(PassiveReport {
            duration_s: collector.duration.as_secs_f64(),
            target_frames,
            captured_frames,
            dropped_frames,
            duplicate_frames,
            rejected_frames,
            min_interval_ms: min,
            max_interval_ms: max,
            mean_interval_ms: mean,
            median_interval_ms: median,
            p95_interval_ms: p95,
            samples: collector.samples,
        }))
    }
}

pub fn spawn_visual_worker(
    fd: OwnedFd,
    node: u32,
    stop: Arc<AtomicBool>,
    sender: SyncSender<TargetEvent>,
    raw: RawLog,
) -> io::Result<(JoinHandle<io::Result<()>>, VisualHandle)> {
    init_gstreamer()?;
    let mut visual_decoder = VisualDecoder::new();
    visual_decoder.raw = raw.clone();
    let decoder = Arc::new(Mutex::new(visual_decoder));
    let counters = Arc::new(VisualCounters::default());
    let capture_started = Instant::now();
    raw.capture_started(capture_started)?;
    let metrics = Arc::new(Mutex::new(CaptureMetrics::new(capture_started, 30)));
    let worker_metrics = metrics.clone();
    let worker_decoder = decoder.clone();
    let worker_counters = counters.clone();
    let worker = thread::Builder::new()
        .name("benchmark-hid-visual".into())
        .spawn(move || {
            let mut batch = Vec::with_capacity(4);
            run_pipewire_frames(
                fd,
                node,
                &stop,
                FrameMemory::DmaBuf,
                Some(worker_metrics.clone()),
                move |frame| {
                    batch.clear();
                    let unique = {
                        let mut guard = worker_decoder
                            .lock()
                            .map_err(|_| io::Error::other("Visual decoder lock poisoned"))?;
                        let before = guard.last_packet;
                        guard.observe_frame(&frame, &worker_counters, &mut batch)?;
                        guard
                            .last_packet
                            .is_some_and(|packet| Some(packet) != before)
                    };
                    for event in batch.drain(..) {
                        raw.event(event)?;
                        if sender.try_send(event).is_err() {
                            return Err(io::Error::other(
                                "Visual event queue overflowed; results are incomplete",
                            ));
                        }
                    }
                    Ok(unique)
                },
            )
        })?;
    Ok((
        worker,
        VisualHandle {
            decoder,
            counters,
            metrics,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual_wire::crc16_ccitt;
    use gstreamer::ClockTime;

    #[test]
    fn decodes_compact_native_panels_in_full_windows_crops_and_half_scale() {
        let packet = VisualPacket {
            has_pointer: true,
            health_counter: Some(63),
            frame_seq: 0x1234,
            move_seq: 0x6789,
            cursor_x: 1234,
            cursor_y: 2345,
            key_seq: 42,
            ring: [
                KeyTransition {
                    code: 30,
                    pressed: true,
                },
                KeyTransition {
                    code: 272,
                    pressed: false,
                },
                KeyTransition {
                    code: 48,
                    pressed: true,
                },
            ],
        };
        let (source_width, source_height) = (1920, 1080);
        for (case, (cell_size, cropped, scale, limited_range)) in
            [(16, false, 1), (8, true, 1), (16, true, 2), (24, true, 1)]
                .into_iter()
                .flat_map(|(cell, crop, scale)| {
                    [false, true].map(move |limited| (cell, crop, scale, limited))
                })
                .enumerate()
        {
            let mut encoded = packet.encode();
            encoded[0] = [0, 1, 7, 8, 63, 151, 15, 150][case];
            let encoded = rotate_body(&encoded, usize::from(encoded[0]));
            let mut pixels = vec![0x181818; source_width * source_height];
            let panel = crate::native_panel::draw(
                &mut pixels,
                source_width as u32,
                source_height as u32,
                &encoded,
                cell_size,
            )
            .unwrap();
            let (x0, y0, width, height) = if cropped {
                (
                    panel.x - 8,
                    panel.y - 8,
                    panel.width + 16,
                    panel.height + 16,
                )
            } else {
                (0, 0, source_width, source_height)
            };
            let (width, height) = (width / scale, height / scale);
            let stride = width * 4;
            let mut image = Vec::with_capacity(stride * height);
            for y in 0..height {
                for x in 0..width {
                    let pixel = pixels[(y0 + y * scale) * source_width + x0 + x * scale];
                    let mut channels = pixel.to_le_bytes();
                    if limited_range {
                        // Simulate video-range compression of the dimmed palette.
                        for channel in &mut channels[..3] {
                            *channel = (16 + u16::from(*channel) * 219 / 255) as u8;
                        }
                    }
                    image.extend_from_slice(&channels);
                }
            }
            let (_, decoded) = find_grid(&image, width, height, stride, PixelFormat::Bgrx)
                .unwrap()
                .unwrap_or_else(|| {
                    panic!(
                        "cell_size={cell_size} cropped={cropped} scale={scale} limited_range={limited_range}"
                    )
                });
            assert_eq!(decoded, packet);
        }
    }

    fn write_pixel(
        buf: &mut [u8],
        stride: usize,
        format: PixelFormat,
        x: usize,
        y: usize,
        (r, g, b): (u8, u8, u8),
    ) {
        let encoded = match format {
            PixelFormat::Bgrx => [b, g, r, 0xFF],
            PixelFormat::Rgbx => [r, g, b, 0xFF],
            PixelFormat::Xrgb => [0xFF, r, g, b],
            PixelFormat::Xbgr => [0xFF, b, g, r],
        };
        let off = y * stride + x * 4;
        buf[off..off + 4].copy_from_slice(&encoded);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_target_in_desktop(
        desktop_w: usize,
        desktop_h: usize,
        padding_bytes: usize,
        format: PixelFormat,
        vp_x: usize,
        vp_y: usize,
        vp_w: usize,
        vp_h: usize,
        packet: VisualPacket,
        limited_range: bool,
    ) -> (Vec<u8>, usize) {
        let stride = desktop_w * 4 + padding_bytes;
        let mut buf = vec![0_u8; stride * desktop_h];
        // Fill desktop with distractor pattern.
        for y in 0..desktop_h {
            for x in 0..desktop_w {
                write_pixel(&mut buf, stride, format, x, y, (45, 55, 70));
            }
        }
        // Fill target viewport background (#181818).
        for y in vp_y..(vp_y + vp_h) {
            for x in vp_x..(vp_x + vp_w) {
                write_pixel(&mut buf, stride, format, x, y, (24, 24, 24));
            }
        }

        let px0 = vp_x + (PANEL_X_FRAC * vp_w as f64).round() as usize;
        let pw = (PANEL_W_FRAC * vp_w as f64).round() as usize;
        let py0 = vp_y + (PANEL_Y_FRAC * vp_h as f64).round() as usize;
        let ph = (PANEL_H_FRAC * vp_h as f64).round() as usize;

        let (black, white, red, green) = if limited_range {
            ((24, 26, 22), (218, 220, 215), (205, 32, 28), (30, 200, 35))
        } else {
            ((0, 0, 0), (255, 255, 255), (255, 0, 0), (0, 255, 0))
        };
        let bytes = packet.encode();

        for row in 0..GRID_ROWS {
            let y0 = py0 + (row * ph) / GRID_ROWS;
            let y1 = py0 + ((row + 1) * ph) / GRID_ROWS;
            for col in 0..GRID_COLS {
                let x0 = px0 + (col * pw) / GRID_COLS;
                let x1 = px0 + ((col + 1) * pw) / GRID_COLS;
                let rgb = match col {
                    0 => red,
                    1 => {
                        if row % 2 == 0 {
                            white
                        } else {
                            black
                        }
                    }
                    18 => {
                        if row % 2 == 0 {
                            black
                        } else {
                            white
                        }
                    }
                    19 => green,
                    dcol => {
                        let bit_index = row * DATA_COLS + (dcol - DATA_COL_START);
                        let is_one = (bytes[bit_index >> 3] & (0x80 >> (bit_index & 7))) != 0;
                        if is_one { white } else { black }
                    }
                };
                for y in y0..y1 {
                    for x in x0..x1 {
                        write_pixel(&mut buf, stride, format, x, y, rgb);
                    }
                }
            }
        }
        (buf, stride)
    }

    #[test]
    fn passive_counts_missing_ids_duplicates_and_wrap_independently() {
        for (sequences, expected_missing, expected_duplicates) in [
            (vec![0, 0, 2], 1, 1),
            (vec![65534, 65535, 0, 2, 2], 1, 1),
            (vec![0, 1, 2], 0, 0),
            (vec![0], 0, 0),
        ] {
            let mut decoder = VisualDecoder::new();
            decoder.passive = Some(PassiveCollector {
                start_time: Instant::now(),
                duration: Duration::from_secs(1),
                start_seq: sequences.first().copied(),
                samples: sequences
                    .iter()
                    .enumerate()
                    .map(|(index, &seq)| PassiveSample {
                        t_ms: index as f64 * 20.0,
                        seq,
                    })
                    .collect(),
            });
            let handle = VisualHandle {
                metrics: Arc::new(Mutex::new(CaptureMetrics::new(Instant::now(), 30))),
                decoder: Arc::new(Mutex::new(decoder)),
                counters: Arc::new(VisualCounters::default()),
            };
            let report = handle.finish_passive(0).unwrap().unwrap();
            assert_eq!(report.dropped_frames, expected_missing);
            assert_eq!(report.duplicate_frames, expected_duplicates);
            assert_eq!(report.captured_frames, sequences.len() as u64);
            assert_eq!(
                report.target_frames,
                expected_missing + sequences.len() as u64 - 1 - expected_duplicates
            );
        }
    }

    #[test]
    fn decodes_health_packets_with_crc_protected_flags() {
        // Independent CRC-16/CCITT-FALSE vectors: pointer present, other fields zero.
        for (flags, crc, counter) in [
            (0x01, [0xd7, 0x0e], None),
            (0x03, [0xf6, 0xca], Some(0)),
            (0xff, [0x98, 0x5d], Some(63)),
        ] {
            let mut bytes = [0; PACKET_LEN];
            bytes[1] = flags;
            bytes[18..].copy_from_slice(&crc);
            let packet = VisualPacket::decode(&bytes).unwrap();
            assert!(packet.has_pointer);
            assert_eq!(packet.health_counter, counter);
            assert_eq!(packet.encode(), bytes);

            // All support/counter bits must be covered, even when the result
            // would otherwise be a structurally valid packet.
            for bit in 1..8 {
                let mut corrupted = bytes;
                corrupted[1] ^= 1 << bit;
                assert_eq!(VisualPacket::decode(&corrupted), None);
            }
        }
    }

    #[test]
    fn health_counter_is_independent_of_pointer_and_requires_support() {
        let mut bytes = [0; PACKET_LEN];
        for counter in 0..64 {
            for pointer in [false, true] {
                bytes[1] = FLAG_HEALTH_SUPPORTED | (counter << 2) | u8::from(pointer);
                let crc = crc16_ccitt(&bytes[1..18]);
                bytes[18..].copy_from_slice(&crc.to_be_bytes());
                let packet = VisualPacket::decode(&bytes).unwrap();
                assert_eq!(packet.health_counter, Some(counter));
                assert_eq!(packet.has_pointer, pointer);
            }
        }
        bytes[1] = 0x04; // Counter bits without the support flag are malformed.
        let crc = crc16_ccitt(&bytes[1..18]);
        bytes[18..].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(VisualPacket::decode(&bytes), None);
    }

    #[test]
    fn packet_roundtrips_and_rejects_bit_corruptions() {
        let packet = VisualPacket {
            health_counter: None,
            has_pointer: true,
            frame_seq: 1234,
            move_seq: 5678,
            cursor_x: 1365,
            cursor_y: 2730,
            key_seq: 42,
            ring: [
                KeyTransition {
                    code: KeyCode::KEY_A.0,
                    pressed: true,
                },
                KeyTransition {
                    code: KeyCode::KEY_SPACE.0,
                    pressed: false,
                },
                KeyTransition {
                    code: KeyCode::BTN_LEFT.0,
                    pressed: true,
                },
            ],
        };
        for shift in 0..BODY_BITS as u8 {
            let mut encoded = packet.encode();
            encoded[0] = shift;
            let encoded = rotate_body(&encoded, usize::from(shift));
            assert_eq!(VisualPacket::decode(&encoded), Some(packet));

            for bit in 0..PACKET_LEN * 8 {
                let mut corrupted = encoded;
                corrupted[bit / 8] ^= 0x80 >> (bit % 8);
                assert_eq!(
                    VisualPacket::decode(&corrupted),
                    None,
                    "failed to reject flip at bit {bit}, shift {shift}"
                );
            }
        }
        let mut invalid_header = packet.encode();
        for shift in BODY_BITS as u8..=u8::MAX {
            invalid_header[0] = shift;
            assert_eq!(VisualPacket::decode(&invalid_header), None);
        }
    }

    #[test]
    fn fixed_panel_keeps_its_geometry_after_crc_failure_and_does_not_relocate() {
        let packet = VisualPacket {
            health_counter: None,
            has_pointer: false,
            frame_seq: 1,
            move_seq: 0,
            cursor_x: 0,
            cursor_y: 0,
            key_seq: 0,
            ring: [KeyTransition {
                code: 0,
                pressed: false,
            }; RING_CAPACITY],
        };
        let (first, stride) = render_target_in_desktop(
            1280,
            720,
            16,
            PixelFormat::Bgrx,
            160,
            90,
            800,
            500,
            packet,
            false,
        );
        let mut decoder = VisualDecoder::new();
        let decode = |decoder: &mut VisualDecoder, data: &[u8], width| {
            decoder.decode_fixed_panel(&FrameView {
                arrived_at: Instant::now(),
                width,
                height: 720,
                stride,
                format: PixelFormat::Bgrx,
                data,
                pts: None,
            })
        };
        assert_eq!(decode(&mut decoder, &first, 1280).unwrap(), Some(packet));
        assert!(decoder.locked);
        let grid = decoder.cached_grid.clone().unwrap();
        let mut corrupted = first.clone();
        // Flip a frame-counter data bit while preserving all finder/reference cells.
        let cx = grid.col_centers[DATA_COL_START];
        let cy = grid.row_centers[1];
        for y in cy - 1..=cy + 1 {
            for x in cx - 1..=cx + 1 {
                write_pixel(
                    &mut corrupted,
                    stride,
                    PixelFormat::Bgrx,
                    x,
                    y,
                    (255, 255, 255),
                );
            }
        }
        assert!(decode(&mut decoder, &corrupted, 1280).unwrap().is_none());
        assert_eq!(decode(&mut decoder, &first, 1280).unwrap(), Some(packet));

        let (moved, _) = render_target_in_desktop(
            1280,
            720,
            16,
            PixelFormat::Bgrx,
            320,
            180,
            800,
            500,
            packet,
            false,
        );
        assert!(
            find_grid(&moved, 1280, 720, stride, PixelFormat::Bgrx)
                .unwrap()
                .is_some()
        );
        assert!(decode(&mut decoder, &moved, 1280).unwrap().is_none());
        assert_eq!(decoder.cached_grid.as_ref().unwrap().px0, grid.px0);
        assert!(decode(&mut decoder, &first, 1279).is_err());
    }

    #[test]
    fn finds_panel_across_pixel_formats_offsets_and_limited_color_range() {
        let packet = VisualPacket {
            health_counter: Some(63),
            has_pointer: true,
            frame_seq: 99,
            move_seq: 321,
            cursor_x: 2048,
            cursor_y: 1024,
            key_seq: 2,
            ring: [
                KeyTransition {
                    code: KeyCode::KEY_SPACE.0,
                    pressed: false,
                },
                KeyTransition {
                    code: KeyCode::KEY_SPACE.0,
                    pressed: true,
                },
                KeyTransition {
                    code: 0,
                    pressed: false,
                },
            ],
        };
        for format in [
            PixelFormat::Bgrx,
            PixelFormat::Rgbx,
            PixelFormat::Xrgb,
            PixelFormat::Xbgr,
        ] {
            let (buf, stride) =
                render_target_in_desktop(1280, 720, 16, format, 160, 90, 800, 500, packet, true);
            let (grid, decoded) = find_grid(&buf, 1280, 720, stride, format)
                .unwrap()
                .expect("should locate panel");
            assert_eq!(decoded, packet);
            // Panel = viewport (160, 90, 800x500) scaled by the target.html panel fractions.
            assert!((grid.px0 - (160.0 + PANEL_X_FRAC * 800.0)).abs() <= 2.0);
            assert!((grid.py0 - (90.0 + PANEL_Y_FRAC * 500.0)).abs() <= 2.0);
            assert!((grid.pw - PANEL_W_FRAC * 800.0).abs() <= 3.0);
            assert!((grid.ph - PANEL_H_FRAC * 500.0).abs() <= 3.0);
        }
    }

    #[test]
    fn input_driven_packets_are_distinct_even_when_scheduled_frame_id_is_unchanged() {
        let mut decoder = VisualDecoder::new();
        let counters = VisualCounters::default();
        let mut events = Vec::new();
        let start = Instant::now();
        let mut packet = VisualPacket {
            has_pointer: false,
            health_counter: Some(0),
            frame_seq: 1,
            move_seq: 0,
            cursor_x: 0,
            cursor_y: 0,
            key_seq: 0,
            ring: [KeyTransition {
                code: 0,
                pressed: false,
            }; RING_CAPACITY],
        };
        let mut metrics = CaptureMetrics::new(start, 30);
        for index in 0..3 {
            // New input state in the second paint; the third is an exact duplicate.
            if index == 1 {
                packet.move_seq = 1;
            }
            let before = decoder.last_packet;
            let (buffer, stride) = render_target_in_desktop(
                640,
                360,
                0,
                PixelFormat::Bgrx,
                0,
                0,
                640,
                360,
                packet,
                false,
            );
            let arrived_at = start + Duration::from_millis(index * 20);
            decoder
                .observe_frame(
                    &FrameView {
                        arrived_at,
                        width: 640,
                        height: 360,
                        stride,
                        format: PixelFormat::Bgrx,
                        data: &buffer,
                        pts: None,
                    },
                    &counters,
                    &mut events,
                )
                .unwrap();
            metrics
                .observe(
                    arrived_at,
                    decoder.last_packet != before,
                    Duration::ZERO,
                    Duration::ZERO,
                    None,
                )
                .unwrap();
        }
        let report = metrics.report(start + Duration::from_secs(1));
        assert_eq!(report.frames, 3);
        assert_eq!(report.unique_frames, 2);
        assert_eq!(decoder.prev_frame_seq, Some(1));
    }

    #[test]
    fn health_snapshot_counts_wrap_and_intermediate_changes_without_input_events() {
        let mut decoder = VisualDecoder::new();
        let counters = VisualCounters::default();
        let start = Instant::now();
        let mut events = Vec::new();
        for (index, counter) in [Some(63), Some(0), Some(1), Some(63), None]
            .into_iter()
            .enumerate()
        {
            let packet = VisualPacket {
                has_pointer: false,
                health_counter: counter,
                frame_seq: index as u16,
                move_seq: 0,
                cursor_x: 0,
                cursor_y: 0,
                key_seq: 0,
                ring: [KeyTransition {
                    code: 0,
                    pressed: false,
                }; RING_CAPACITY],
            };
            let (buffer, stride) = render_target_in_desktop(
                640,
                360,
                0,
                PixelFormat::Bgrx,
                0,
                0,
                640,
                360,
                packet,
                false,
            );
            let arrived_at = start + Duration::from_millis(index as u64 * 20);
            decoder
                .observe_frame(
                    &FrameView {
                        arrived_at,
                        width: 640,
                        height: 360,
                        stride,
                        format: PixelFormat::Bgrx,
                        data: &buffer,
                        pts: None,
                    },
                    &counters,
                    &mut events,
                )
                .unwrap();
            assert_eq!(decoder.health.counter, counter);
            assert_eq!(decoder.health.changes, index as u64);
            assert_eq!(decoder.health.arrived_at, Some(arrived_at));
            assert!(events.is_empty());
        }
        let expected_changes = decoder.health.changes;
        let handle = VisualHandle {
            metrics: Arc::new(Mutex::new(CaptureMetrics::new(Instant::now(), 30))),
            decoder: Arc::new(Mutex::new(decoder)),
            counters: Arc::new(counters),
        };
        assert_eq!(handle.health().unwrap().changes, expected_changes);
    }

    #[test]
    fn decoder_replays_multi_transition_frames_deduplicates_idle_and_tracks_counters() {
        let mut decoder = VisualDecoder::new();
        let counters = VisualCounters::default();
        let mut events = Vec::new();
        let t0 = Instant::now();

        let empty_ring = [KeyTransition {
            code: 0,
            pressed: false,
        }; RING_CAPACITY];

        // Frame 1: initial baseline (ignored as transitions).
        let p1 = VisualPacket {
            health_counter: None,
            has_pointer: false,
            frame_seq: 10,
            move_seq: 5,
            cursor_x: 0,
            cursor_y: 0,
            key_seq: 3,
            ring: empty_ring,
        };
        let (b1, stride) =
            render_target_in_desktop(640, 360, 0, PixelFormat::Bgrx, 0, 0, 640, 360, p1, false);
        decoder
            .observe_frame(
                &FrameView {
                    arrived_at: t0,
                    width: 640,
                    height: 360,
                    stride,
                    format: PixelFormat::Bgrx,
                    data: &b1,
                    pts: Some(ClockTime::ZERO),
                },
                &counters,
                &mut events,
            )
            .unwrap();
        assert!(events.is_empty());

        // Frame 2: Space press + Space release both landed within a single 60 Hz frame!
        let p2 = VisualPacket {
            health_counter: None,
            has_pointer: true,
            frame_seq: 11,
            move_seq: 7,
            cursor_x: 1365,
            cursor_y: 1365,
            key_seq: 5,
            ring: [
                KeyTransition {
                    code: KeyCode::KEY_SPACE.0,
                    pressed: false,
                },
                KeyTransition {
                    code: KeyCode::KEY_SPACE.0,
                    pressed: true,
                },
                empty_ring[0],
            ],
        };
        let (b2, _) =
            render_target_in_desktop(640, 360, 0, PixelFormat::Bgrx, 0, 0, 640, 360, p2, false);
        let t1 = t0 + Duration::from_millis(16);
        decoder
            .observe_frame(
                &FrameView {
                    arrived_at: t1,
                    width: 640,
                    height: 360,
                    stride,
                    format: PixelFormat::Bgrx,
                    data: &b2,
                    pts: None,
                },
                &counters,
                &mut events,
            )
            .unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].payload, TargetPayload::Key(KeyCode::KEY_SPACE, 1));
        assert_eq!(events[1].payload, TargetPayload::Key(KeyCode::KEY_SPACE, 0));
        assert_eq!(events[2].payload, TargetPayload::Abs([1365.0, 1365.0]));

        // Lock geometry on Space release, then feed an idle 60 Hz frame -> zero events!
        decoder.lock().unwrap();
        events.clear();
        let mut p3 = p2;
        p3.frame_seq = 12;
        let (b3, _) =
            render_target_in_desktop(640, 360, 0, PixelFormat::Bgrx, 0, 0, 640, 360, p3, false);
        decoder
            .observe_frame(
                &FrameView {
                    arrived_at: t1 + Duration::from_millis(16),
                    width: 640,
                    height: 360,
                    stride,
                    format: PixelFormat::Bgrx,
                    data: &b3,
                    pts: None,
                },
                &counters,
                &mut events,
            )
            .unwrap();
        assert!(events.is_empty());

        let snap = counters.snapshot();
        assert_eq!(snap.captured_frames, 3);
        assert_eq!(snap.target_frames, 2);
        assert_eq!(snap.target_moves, 2);
        assert_eq!(snap.rejected_frames, 0);
    }
}
