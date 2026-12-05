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

#[inline]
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
    let mut best = (0, -1.0);
    let mut scores = Vec::new();
    for frame in (0..=target.len() - reference.len()).step_by(2) {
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
    let mut lags = [0.0; 5];
    let mut scores = 0.0;
    for (lag, fraction) in lags.iter_mut().zip([0.1, 0.3, 0.5, 0.7, 0.9]) {
        let start =
            ((reference.cens.len() as f64 * fraction) as usize).min(reference.cens.len() - window);
        let slice = &reference.cens[start..start + window];
        let mut best = (0, -1.0);
        for frame in 0..=other.cens.len() - window {
            let value = similarity_strided(slice, &other.cens[frame..], 2);
            if value > best.1 {
                best = (frame, value);
            }
        }
        *lag = (best.0 as f64 - start as f64) / other.fps;
        scores += best.1;
    }
    lags.sort_by(f64::total_cmp);
    lags[2].abs() < 0.3 && lags[4] - lags[0] < 0.3 && scores / 5.0 >= 0.8
}

pub(super) fn consensus_reference(studios: &[AudioFeatures]) -> usize {
    for (index, reference) in studios.iter().enumerate() {
        if studios[index + 1..]
            .iter()
            .any(|other| consensus_pair_matches(reference, other))
        {
            return index;
        }
    }
    0
}

/// Affine gaps allow pauses in live performances without displacing all subsequent lines.
pub(super) fn align_lines(
    reference: &AudioFeatures,
    target: &AudioFeatures,
    times: &[f64],
    coarse: GlobalOffset,
) -> Vec<LineAlignment> {
    let use_band = coarse.confidence >= 0.25 && reference.cens.len() > 200;
    let extra_live_secs = (target.duration_secs - reference.duration_secs).max(0.0);
    let half_band_secs = (35.0 + extra_live_secs).min(150.0);
    let layout = (2..=8).find_map(|step| {
        let rows = reference.cens.len() / step;
        let cols = target.cens.len() / step;
        if rows < 2 || cols < 2 {
            return None;
        }
        let radius = ((half_band_secs * target.fps / step as f64).ceil() as usize).max(64);
        let shift = (coarse.offset_secs * target.fps / step as f64).round() as isize;
        let band = (use_band && radius.saturating_mul(2).saturating_add(1) < cols - 1)
            .then_some(Band { radius, shift });
        let width = band.map_or(cols - 1, |band| band.radius * 2 + 1);
        (rows.saturating_mul(width) <= MAX_TRACEBACK_CELLS).then_some((step, band))
    });
    let mapping = layout.and_then(|(step, band)| {
        dtw_mapping(&reference.cens, &target.cens, step, band).map(|mapping| (step, mapping))
    });
    let Some((step, mapping)) = mapping else {
        return times
            .iter()
            .map(|time| LineAlignment {
                time: (time + coarse.offset_secs).max(0.0),
                confidence: coarse.confidence.min(0.49),
                uncertain: true,
            })
            .collect();
    };
    let rows = mapping.len();
    let mut aligned = times
        .iter()
        .map(|&time| {
            let index = ((time * reference.fps / step as f64) as usize).min(rows - 1);
            let (frame, in_gap) = mapping[index].unwrap_or((
                ((time + coarse.offset_secs).max(0.0) * target.fps) as usize,
                true,
            ));
            let frame = frame.min(target.cens.len() - 1);
            let similarity =
                f64::from(dot(&reference.cens[index * step], &target.cens[frame])).clamp(0.0, 1.0);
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

const MAX_TRACEBACK_CELLS: usize = 48_000_000;

#[derive(Clone, Copy)]
struct Band {
    radius: usize,
    shift: isize,
}

impl Band {
    fn bounds(self, row: usize, cols: usize) -> (usize, usize) {
        let center = (row as isize).saturating_add(self.shift);
        let radius = self.radius as isize;
        let edge = (cols - 1) as isize;
        let lo = center.saturating_sub(radius).clamp(1, edge) as usize;
        let hi = center.saturating_add(radius).clamp(1, edge) as usize;
        (lo, hi)
    }
}

type FrameMapping = Vec<Option<(usize, bool)>>;

fn dtw_mapping(
    reference: &[[f32; 12]],
    target: &[[f32; 12]],
    step: usize,
    band: Option<Band>,
) -> Option<FrameMapping> {
    let rows = reference.len() / step;
    let cols = target.len() / step;
    let bounds = |row| band.map_or((1, cols - 1), |band| band.bounds(row, cols));
    let width = band.map_or(cols - 1, |band| band.radius * 2 + 1);
    let cells = rows.checked_mul(width)?;
    if rows < 2 || cols < 2 || cells > MAX_TRACEBACK_CELLS {
        return None;
    }

    const UNREACHABLE: [f32; 3] = [f32::INFINITY; 3];
    const START: [f32; 3] = [0.0, 0.0, f32::INFINITY];
    let mut traceback = vec![0u8; cells];
    // Row zero permits free leading target audio. The remaining rows store only
    // their active columns with one sentinel at either edge for up/diagonal moves.
    let mut prev = vec![START; width + 2];
    let mut curr = vec![UNREACHABLE; width + 2];
    let (mut prev_lo, mut prev_hi) = bounds(1);
    let ref_frames = reference.iter().step_by(step).take(rows);
    let tgt_frames: Vec<_> = target.iter().step_by(step).take(cols).copied().collect();

    for (row, source) in ref_frames.enumerate().skip(1) {
        let (lo, hi) = bounds(row);
        let span = hi - lo + 1;
        let trace = &mut traceback[row * width..row * width + span];
        let mut left = UNREACHABLE;
        curr[0] = UNREACHABLE;
        curr[span + 1] = UNREACHABLE;
        // As the center advances by one column per row, both clipped endpoints
        // either stay put or advance by one. These slices include the sentinels.
        debug_assert!((prev_lo..=prev_lo + 1).contains(&lo));
        debug_assert!((prev_hi..=prev_hi + 1).contains(&hi));
        let diagonal_start = lo - prev_lo;
        for (i, (dest, direction)) in tgt_frames[lo..=hi].iter().zip(trace).enumerate() {
            let diagonal = prev[diagonal_start + i];
            let [m, horizontal, vertical] = diagonal;
            let diag = if horizontal < m && horizontal <= vertical {
                1
            } else if vertical < m {
                2
            } else {
                0
            };
            let live_open = left[0] + 0.25;
            let live_extend = left[1] + 0.015;
            let up = prev[diagonal_start + i + 1];
            let studio_open = up[0] + 0.4;
            let studio_extend = up[2] + 0.28;
            left = [
                diagonal[diag] + 1.0 - dot(source, dest),
                live_open.min(live_extend),
                studio_open.min(studio_extend),
            ];
            curr[i + 1] = left;
            *direction = diag as u8
                | (u8::from(live_extend < live_open) << 2)
                | (u8::from(studio_extend < studio_open) << 3);
        }
        std::mem::swap(&mut curr, &mut prev);
        (prev_lo, prev_hi) = (lo, hi);
    }

    let mut row = rows - 1;
    // Trailing target audio is free after the last matched source frame.
    let (end, costs) = prev[1..=prev_hi - prev_lo + 1]
        .iter()
        .enumerate()
        .filter(|(_, costs)| costs[0].min(costs[2]).is_finite())
        .min_by(|(_, a), (_, b)| a[0].min(a[2]).total_cmp(&b[0].min(b[2])))?;
    let mut col = prev_lo + end;
    let mut mode = if costs[2] < costs[0] { 2 } else { 0 };
    let mut mapping = vec![None; rows];
    while row > 0 {
        let (lo, hi) = bounds(row);
        if !(lo..=hi).contains(&col) {
            return None;
        }
        let direction = traceback[row * width + col - lo];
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
    Some(mapping)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_features(frames: Vec<[f32; 12]>) -> AudioFeatures {
        let fps = 40.0;
        let cens: Vec<_> = frames.into_iter().flat_map(|row| [row; 2]).collect();
        AudioFeatures {
            fps,
            duration_secs: cens.len() as f64 / fps,
            chroma: Vec::new(),
            cens,
            onset: Vec::new(),
            energy: Vec::new(),
        }
    }

    #[test]
    fn banded_dtw_matches_unbanded_for_offset_and_tempo_drift() {
        let mut seed = 11u32;
        let frames: Vec<_> = (0..1920)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let mut row = [0.0; 12];
                row[(seed >> 24) as usize % 12] = 1.0;
                row
            })
            .collect();
        let reference = synthetic_features(frames.clone());
        let times: Vec<_> = (100..1770).step_by(31).map(|i| i as f64 / 20.0).collect();
        for (shift, tempo) in [(74, 1.0), (45, 1.025), (-50, 0.97)] {
            let mut live = vec![[0.0; 12]; shift.max(0) as usize];
            for (i, &frame) in frames.iter().enumerate().skip((-shift).max(0) as usize) {
                let repeats = ((i + 1) as f64 * tempo) as usize - (i as f64 * tempo) as usize;
                live.extend(std::iter::repeat_n(frame, repeats));
            }
            let target = synthetic_features(live);
            let offset_secs = f64::from(shift) / 20.0;
            let banded = align_lines(
                &reference,
                &target,
                &times,
                GlobalOffset {
                    offset_secs,
                    confidence: 1.0,
                },
            );
            let full = align_lines(
                &reference,
                &target,
                &times,
                GlobalOffset {
                    offset_secs,
                    confidence: 0.0,
                },
            );
            let mean_error = banded
                .iter()
                .zip(&full)
                .map(|(a, b)| (a.time - b.time).abs())
                .sum::<f64>()
                / times.len() as f64;
            assert!(
                mean_error < 0.05,
                "shift {shift}, tempo {tempo}, error {mean_error:.6}s"
            );
            assert!(verify_score(&banded) > 0.8);
        }
    }

    #[test]
    fn intro_scan_keeps_the_minimum_peak_threshold() {
        let mut note = [0.0; 12];
        note[0] = 1.0;
        let mut target = [[0.0; 12]; 10];
        target[2][0] = 0.64;
        target[6][0] = 0.71;
        assert_eq!(scan_window(&[note, note], &target, true), (6, 0.71));
    }

    #[test]
    fn traceback_reaches_start_on_clipped_band_edges() {
        let mut frames = [[0.0; 12]; 10];
        for (i, frame) in frames.iter_mut().enumerate() {
            frame[i] = 1.0;
        }
        let target = &frames[2..8];
        let band = Band {
            radius: 0,
            shift: -2,
        };
        let mapping = dtw_mapping(&frames, target, 1, Some(band)).unwrap();
        assert_eq!(mapping[0], None);
        for (row, frame) in mapping.into_iter().enumerate().skip(1) {
            let expected_col = row.saturating_sub(2).clamp(1, target.len() - 1);
            let (col, gap) = frame.unwrap();
            assert_eq!(col, expected_col);
            if (4..=7).contains(&row) {
                assert!(!gap);
            }
        }
    }

    #[test]
    fn short_signals_use_uncertain_coarse_offset() {
        let short = synthetic_features(vec![[0.0; 12]]);
        let long = synthetic_features(vec![[0.0; 12]; 10]);
        let coarse = GlobalOffset {
            offset_secs: 0.5,
            confidence: 0.9,
        };
        for (reference, target) in [(&short, &long), (&long, &short)] {
            let lines = align_lines(reference, target, &[0.125], coarse);
            assert_eq!(lines[0].time, 0.625);
            assert_eq!(lines[0].confidence, 0.49);
            assert!(lines[0].uncertain);
        }
    }
}
