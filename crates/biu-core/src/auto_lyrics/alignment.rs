use super::AudioFeatures;

#[derive(Debug, Clone, Copy, Default)]
pub struct GlobalOffset {
    pub offset_secs: f64,
    pub confidence: f64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LineAlignment {
    pub time: f64,
    pub confidence: f64,
    pub uncertain: bool,
}

#[inline(always)]
fn dot(a: &[f32; 12], b: &[f32; 12]) -> f32 {
    a[0] * b[0]
        + a[1] * b[1]
        + a[2] * b[2]
        + a[3] * b[3]
        + a[4] * b[4]
        + a[5] * b[5]
        + a[6] * b[6]
        + a[7] * b[7]
        + a[8] * b[8]
        + a[9] * b[9]
        + a[10] * b[10]
        + a[11] * b[11]
}

pub fn estimate_global_offset(
    reference: &AudioFeatures,
    target: &AudioFeatures,
    max_search_secs: Option<f64>,
    anchors: &[f64],
) -> GlobalOffset {
    let frame_rate = reference.fps;
    let window = (reference.duration_secs.mul_add(0.25, 0.0).min(12.0) * frame_rate) as usize;
    let max_target = max_search_secs.map_or(target.cens.len(), |seconds| {
        ((seconds * frame_rate) as usize).min(target.cens.len())
    });
    if window < 2
        || reference.cens.len() < window
        || max_target < window
        || target.fps != reference.fps
    {
        return GlobalOffset::default();
    }
    let scan = |start_secs: f64, earliest| {
        let reference_frame =
            ((start_secs * frame_rate) as usize).min(reference.cens.len() - window);
        let reference_window = &reference.cens[reference_frame..reference_frame + window];
        let (frame, similarity) =
            scan_window(reference_window, &target.cens[..max_target], earliest);
        GlobalOffset {
            offset_secs: (frame as f64 - reference_frame as f64) / frame_rate,
            confidence: f64::from(similarity.clamp(0.0, 1.0)),
        }
    };
    let intro = scan(1.0, true);
    let votes = std::iter::once(intro)
        .chain(anchors.iter().take(3).map(|sec| scan(sec - 0.5, false)))
        .collect::<Vec<_>>();
    let mut best_count = 1;
    let mut best_sum = 0.0;
    let mut best = intro;
    for vote in &votes {
        let (count, score, offset) = votes
            .iter()
            .filter(|other| (vote.offset_secs - other.offset_secs).abs() < 0.3)
            .fold((0, 0.0, 0.0), |(count, score, offset), other| {
                (
                    count + 1,
                    score + other.confidence,
                    offset + other.offset_secs,
                )
            });
        if count > best_count || (count >= 2 && count == best_count && score > best_sum) {
            best_count = count;
            best_sum = score;
            best = GlobalOffset {
                offset_secs: offset / f64::from(count),
                confidence: score / f64::from(count),
            };
        }
    }
    best
}

fn scan_window(reference: &[[f32; 12]], target: &[[f32; 12]], earliest: bool) -> (usize, f32) {
    let max_frame = target.len() - reference.len();
    // Coarse pass at stride 4 (both outer position and inner frame stride) cuts work by ~4x,
    // followed by a fine pass at stride 2 around the best candidate(s).
    if max_frame >= 16 && reference.len() >= 16 {
        let mut best_coarse = (0usize, -1.0f32);
        let mut coarse_scores = if earliest {
            Vec::with_capacity(max_frame / 4 + 1)
        } else {
            Vec::new()
        };
        for frame in (0..=max_frame).step_by(4) {
            let score = similarity_strided(reference, &target[frame..], 4);
            if score > best_coarse.1 {
                best_coarse = (frame, score);
            }
            if earliest {
                coarse_scores.push(score);
            }
        }
        let center = if earliest {
            let peaks = || {
                coarse_scores
                    .windows(3)
                    .enumerate()
                    .filter(|(_, w)| w[1] > 0.62 && w[1] > w[0] && w[1] > w[2])
            };
            if let Some(top) = peaks().map(|(_, w)| w[1]).reduce(f32::max)
                && let Some((index, _)) = peaks().find(|(_, w)| w[1] >= top * 0.88)
            {
                (index + 1) * 4
            } else {
                best_coarse.0
            }
        } else {
            best_coarse.0
        };
        let lo = center.saturating_sub(6);
        let hi = (center + 6).min(max_frame);
        let mut best = (lo, -1.0f32);
        for frame in (lo..=hi).step_by(2) {
            let score = similarity_strided(reference, &target[frame..], 2);
            if score > best.1 {
                best = (frame, score);
            }
        }
        return best;
    }

    let mut best = (0, -1.0);
    let mut scores = Vec::new();
    for frame in (0..=max_frame).step_by(2) {
        let score = similarity_strided(reference, &target[frame..], 2);
        if score > best.1 {
            best = (frame, score);
        }
        if earliest {
            scores.push(score);
        }
    }
    if earliest {
        let peaks = || {
            scores
                .windows(3)
                .enumerate()
                .filter(|(_, w)| w[1] > 0.65 && w[1] > w[0] && w[1] > w[2])
        };
        if let Some(top) = peaks().map(|(_, w)| w[1]).reduce(f32::max)
            && let Some((index, window)) = peaks().find(|(_, w)| w[1] >= top * 0.88)
        {
            return ((index + 1) * 2, window[1]);
        }
    }
    best
}

#[inline]
fn similarity_strided(reference: &[[f32; 12]], target: &[[f32; 12]], step: usize) -> f32 {
    let mut sum = 0.0f32;
    let mut i = 0;
    let len = reference.len();
    while i < len {
        sum += dot(&reference[i], &target[i]);
        i += step;
    }
    sum / len.div_ceil(step) as f32
}

pub(super) fn consensus_pair_matches(reference: &AudioFeatures, other: &AudioFeatures) -> bool {
    let window = (reference.duration_secs.mul_add(0.25, 0.0).min(12.0) * reference.fps) as usize;
    if window < 2 || reference.cens.len() < window || other.cens.len() < window {
        return false;
    }
    let max_frame = other.cens.len() - window;
    // Consensus only accepts lags within +/-0.3s, so searching +/-4s around `start`
    // (with coarse step 2 + fine step 1 refinement) gives identical decisions 25x+ faster.
    let search_radius = (4.0 * other.fps) as usize;
    let mut lags = [0.0; 5];
    let mut scores = 0.0f32;
    for (i, fraction) in [0.1, 0.3, 0.5, 0.7, 0.9].into_iter().enumerate() {
        let start =
            ((reference.cens.len() as f64 * fraction) as usize).min(reference.cens.len() - window);
        let ref_slice = &reference.cens[start..start + window];
        let lo = start.saturating_sub(search_radius).min(max_frame);
        let hi = (start + search_radius).min(max_frame);
        let mut best = (lo, -1.0f32);
        for frame in (lo..=hi).step_by(2) {
            let value = similarity_strided(ref_slice, &other.cens[frame..], 4);
            if value > best.1 {
                best = (frame, value);
            }
        }
        let refine_lo = best.0.saturating_sub(2).max(lo);
        let refine_hi = (best.0 + 2).min(hi);
        best = (refine_lo, -1.0f32);
        for frame in refine_lo..=refine_hi {
            let value = similarity_strided(ref_slice, &other.cens[frame..], 2);
            if value > best.1 {
                best = (frame, value);
            }
        }
        lags[i] = (best.0 as f64 - start as f64) / other.fps;
        scores += best.1;
        if i == 0 && (best.1 < 0.6 || lags[0].abs() > 1.0) {
            return false;
        }
    }
    lags.sort_by(f64::total_cmp);
    lags[2].abs() < 0.3 && lags[4] - lags[0] < 0.3 && scores / 5.0 >= 0.8
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn consensus_reference(studios: &[AudioFeatures]) -> usize {
    for (index, reference) in studios.iter().enumerate() {
        for other in studios.iter().skip(index + 1) {
            if consensus_pair_matches(reference, other) {
                return index;
            }
        }
    }
    0
}

/// Affine gaps allow pauses in live performances without displacing all subsequent lines.
/// Uses an adaptive diagonal band centered on `coarse` when coarse confidence is solid,
/// cutting CPU and memory by 5x–15x while still accommodating long Live intros and MC pauses.
pub(super) fn align_lines(
    reference: &AudioFeatures,
    target: &AudioFeatures,
    times: &[f64],
    coarse: GlobalOffset,
) -> Vec<LineAlignment> {
    const MAX_CELLS: usize = 48_000_000;
    // Pick downsampling step (default 2 = ~21.5 fps / 46.5ms resolution).
    // Automatically step down only for very long tracks so alignment stays bounded and fast.
    let mut step = 2usize;
    let use_band = coarse.confidence >= 0.25 && reference.cens.len() > 200;
    let extra_live_secs = (target.duration_secs - reference.duration_secs).max(0.0);
    let half_band_secs = (35.0 + extra_live_secs).min(150.0);

    let (rows, cols, half_band) = loop {
        let r = reference.cens.len() / step;
        let c = target.cens.len() / step;
        let hb = if use_band {
            ((half_band_secs * reference.fps / step as f64).ceil() as usize).max(64)
        } else {
            c
        };
        let eff_width = if use_band { (hb * 2 + 2).min(c) } else { c };
        if r.saturating_mul(eff_width) <= MAX_CELLS || step >= 8 {
            break (r, c, hb);
        }
        step += 1;
    };

    let eff_width = if use_band {
        (half_band * 2 + 2).min(cols)
    } else {
        cols
    };
    if rows < 2 || cols < 2 || rows.saturating_mul(eff_width) > MAX_CELLS {
        return times
            .iter()
            .map(|time| LineAlignment {
                time: (time + coarse.offset_secs).max(0.0),
                confidence: coarse.confidence.min(0.49),
                uncertain: true,
            })
            .collect();
    }

    let banded = use_band && eff_width * 5 < cols * 4;
    let coarse_shift = (coarse.offset_secs * reference.fps / step as f64).round() as isize;
    let band_width = if banded { eff_width } else { cols };

    const INF: f32 = 1e9;
    let mut traceback = vec![0u8; rows * band_width];
    let mut row_c0 = vec![1usize; rows];
    let mut row_c1 = vec![cols - 1; rows];
    let mut prev = vec![[0.0f32, 0.0, INF]; cols];
    let mut curr = vec![[INF; 3]; cols];

    // Pre-gather strided reference and target frames for cache-friendly sequential access.
    let ref_frames: Vec<[f32; 12]> = reference.cens.iter().step_by(step).take(rows).copied().collect();
    let tgt_frames: Vec<[f32; 12]> = target.cens.iter().step_by(step).take(cols).copied().collect();

    let mut prev_c0 = 0usize;
    let mut prev_c1 = cols - 1;

    for row in 1..rows {
        let (c0, c1) = if banded {
            let center = row as isize + coarse_shift;
            let lo = (center - half_band as isize).clamp(1, (cols - 1) as isize) as usize;
            let hi = (center + half_band as isize)
                .clamp(lo as isize, (cols - 1) as isize) as usize;
            // Ensure span fits in `band_width`.
            let hi = hi.min(lo + band_width - 1).min(cols - 1);
            (lo, hi)
        } else {
            (1, cols - 1)
        };
        row_c0[row] = c0;
        row_c1[row] = c1;

        // Keep out-of-band predecessors at INF so band transitions stay exact.
        if banded {
            if c0 > 1 {
                curr[c0 - 1] = [INF; 3];
            } else {
                curr[0] = [INF, INF, prev[0][2] + 0.4];
            }
            if c1 > prev_c1 {
                for cell in &mut prev[(prev_c1 + 1)..=c1] {
                    *cell = [INF; 3];
                }
            }
            if c0 < prev_c0 {
                let clear_lo = c0.saturating_sub(1);
                for cell in &mut prev[clear_lo..prev_c0] {
                    *cell = [INF; 3];
                }
            }
        } else {
            curr[0] = [INF, INF, prev[0][2] + 0.4];
        }

        let source = &ref_frames[row];
        let tb_row = &mut traceback[row * band_width..(row + 1) * band_width];
        let mut left = curr[c0 - 1];
        for col in c0..=c1 {
            let [m, horizontal, vertical] = prev[col - 1];
            let diag = if horizontal < m && horizontal <= vertical {
                1
            } else if vertical < m {
                2
            } else {
                0
            };
            let live_open = left[0] + 0.25;
            let live_extend = left[1] + 0.015;
            let up = prev[col];
            let studio_open = up[0] + 0.4;
            let studio_extend = up[2] + 0.28;
            let cell = [
                prev[col - 1][diag] + 1.0 - dot(source, &tgt_frames[col]),
                live_open.min(live_extend),
                studio_open.min(studio_extend),
            ];
            curr[col] = cell;
            left = cell;
            tb_row[col - c0] = diag as u8
                | (u8::from(live_extend < live_open) << 2)
                | (u8::from(studio_extend < studio_open) << 3);
        }
        std::mem::swap(&mut curr, &mut prev);
        prev_c0 = c0;
        prev_c1 = c1;
    }

    let mut row = rows - 1;
    // After the last matched source frame, trailing live audio is free.
    let mut col = (row_c0[row]..=row_c1[row])
        .min_by(|&a, &b| {
            prev[a][0]
                .min(prev[a][2])
                .total_cmp(&prev[b][0].min(prev[b][2]))
        })
        .unwrap_or(row_c0[row]);
    let mut mode = if prev[col][2] < prev[col][0] { 2 } else { 0 };
    let mut mapping = vec![None; rows];
    while row > 0 && col > 0 {
        let c0 = row_c0[row];
        let c1 = row_c1[row];
        if col < c0 || col > c1 {
            break;
        }
        let direction = traceback[row * band_width + (col - c0)];
        match mode {
            0 => {
                mapping[row] = Some((col * step, false));
                mode = direction & 3;
                row -= 1;
                col -= 1;
            }
            1 => {
                mode = (direction >> 2) & 1;
                col -= 1;
            }
            _ => {
                mapping[row] = Some((col * step, true));
                mode = 2 * ((direction >> 3) & 1);
                row -= 1;
            }
        }
    }
    let mut aligned = times
        .iter()
        .map(|&time| {
            let index = ((time * reference.fps / step as f64) as usize).min(rows - 1);
            let (frame, in_gap) = mapping[index].unwrap_or((
                ((time + coarse.offset_secs).max(0.0) * target.fps) as usize,
                true,
            ));
            let frame = frame.min(target.cens.len() - 1);
            let ref_idx = (index * step).min(reference.cens.len() - 1);
            let similarity =
                f64::from(dot(&reference.cens[ref_idx], &target.cens[frame])).clamp(0.0, 1.0);
            let confidence = if in_gap {
                (similarity * 0.5).min(0.3)
            } else {
                similarity
            };
            LineAlignment {
                time: frame as f64 / target.fps,
                confidence,
                uncertain: in_gap || confidence < 0.65,
            }
        })
        .collect::<Vec<_>>();
    smooth_outliers(times, &mut aligned);
    aligned
}

fn smooth_outliers(times: &[f64], lines: &mut [LineAlignment]) {
    let offsets = lines
        .iter()
        .zip(times)
        .map(|(line, time)| line.time - time)
        .collect::<Vec<_>>();
    let median = |window: &[f64]| {
        let mut values = [0.0; 3];
        values[..window.len()].copy_from_slice(window);
        let values = &mut values[..window.len()];
        values.sort_by(f64::total_cmp);
        (values[values.len() / 2] + values[(values.len() - 1) / 2]) / 2.0
    };
    for i in 1..lines.len().saturating_sub(1) {
        let before = median(&offsets[i.saturating_sub(3)..i]);
        let after = median(&offsets[i + 1..(i + 4).min(lines.len())]);
        let (left, right) = ((offsets[i] - before).abs(), (offsets[i] - after).abs());
        if left > 0.25 && right > 0.25 {
            lines[i].time = (times[i] + if left < right { before } else { after }).max(0.0);
        }
    }
}

pub(super) fn verify_score(lines: &[LineAlignment]) -> f64 {
    if lines.is_empty() {
        return 0.0;
    }
    let count = lines.len() as f64;
    (lines.iter().map(|line| line.confidence).sum::<f64>() / count)
        * (lines.iter().filter(|line| !line.uncertain).count() as f64 / count)
}
