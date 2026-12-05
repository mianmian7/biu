use std::f32::consts::TAU;

pub const SAMPLE_RATE: u32 = 16_000;
const FFT_SIZE: usize = 2048;
// Keep the original 43 frames per second when decoding at 16 kHz.
const HOP: usize = 372;
const SMOOTH: usize = 41;

pub struct Fft {
    size: usize,
    bits: Vec<usize>,
    roots: Vec<(f32, f32)>,
    window: Vec<f32>,
}

impl Fft {
    pub fn new(size: usize) -> Option<Self> {
        if size < 2 || !size.is_power_of_two() {
            return None;
        }
        let bits = (0..size)
            .map(|i| i.reverse_bits() >> (usize::BITS - size.ilog2()))
            .collect();
        let roots = (0..size / 2)
            .map(|i| {
                let angle = -TAU * i as f32 / size as f32;
                let (sin, cos) = angle.sin_cos();
                (cos, sin)
            })
            .collect();
        let window = (0..size)
            .map(|i| 0.5 * (1.0 - (TAU * i as f32 / (size - 1) as f32).cos()))
            .collect();
        Some(Self {
            size,
            bits,
            roots,
            window,
        })
    }

    /// In-place forward radix-2 FFT on two buffers of the configured length.
    pub fn transform(&self, real: &mut [f32], imag: &mut [f32]) {
        assert_eq!(real.len(), self.size);
        assert_eq!(imag.len(), self.size);
        for (i, &reversed) in self.bits.iter().enumerate() {
            if i < reversed {
                real.swap(i, reversed);
                imag.swap(i, reversed);
            }
        }
        for level in 1..=self.size.ilog2() {
            let width = 1 << level;
            let half = width / 2;
            let step = self.size / width;
            for (real, imag) in real
                .chunks_exact_mut(width)
                .zip(imag.chunks_exact_mut(width))
            {
                for i in 0..half {
                    let (cos, sin) = self.roots[i * step];
                    let j = i + half;
                    let re = real[j] * cos - imag[j] * sin;
                    let im = real[j] * sin + imag[j] * cos;
                    real[j] = real[i] - re;
                    imag[j] = imag[i] - im;
                    real[i] += re;
                    imag[i] += im;
                }
            }
        }
    }
}

#[derive(Debug)]
pub struct AudioFeatures {
    pub fps: f64,
    pub duration_secs: f64,
    pub chroma: Vec<[u8; 12]>,
    pub cens: Vec<[f32; 12]>,
    pub onset: Vec<f32>,
    // Non-overlapping hop energies for the vocal-onset check.
    pub(super) energy: Vec<f32>,
}

pub fn extract_features(samples: &[f32]) -> AudioFeatures {
    let mut extractor = FeatureExtractor::new();
    for chunk in samples.chunks(8192) {
        extractor.push(chunk.iter().copied());
    }
    extractor.finish()
}

struct Bin {
    index: usize,
    pitch: usize,
    next_pitch: usize,
    w0: f32,
    w1: f32,
}

pub(super) struct FeatureExtractor {
    fft: Fft,
    bins: Vec<Bin>,
    real: Vec<f32>,
    imag: Vec<f32>,
    previous: Vec<f32>,
    samples: Vec<f32>,
    sample_count: usize,
    chroma: Vec<[u8; 12]>,
    onset: Vec<f32>,
    energy: Vec<f32>,
}

impl FeatureExtractor {
    pub(super) fn new() -> Self {
        let bins = (1..FFT_SIZE / 2)
            .filter_map(|index| {
                let freq = index as f32 * SAMPLE_RATE as f32 / FFT_SIZE as f32;
                if !(65.0..=3500.0).contains(&freq) {
                    return None;
                }
                let pitch = (12.0 * (freq / 440.0).log2() + 69.0).rem_euclid(12.0);
                let pitch_idx = pitch as usize % 12;
                let fraction = pitch.fract();
                Some(Bin {
                    index,
                    pitch: pitch_idx,
                    next_pitch: (pitch_idx + 1) % 12,
                    w0: 1.0 - fraction,
                    w1: fraction,
                })
            })
            .collect();
        Self {
            fft: Fft::new(FFT_SIZE).unwrap(),
            bins,
            real: vec![0.0; FFT_SIZE],
            imag: vec![0.0; FFT_SIZE],
            previous: vec![0.0; FFT_SIZE / 2],
            samples: Vec::with_capacity(FFT_SIZE + 8192),
            sample_count: 0,
            chroma: Vec::new(),
            onset: Vec::new(),
            energy: Vec::new(),
        }
    }

    #[inline]
    fn push_frame_spectrum(&mut self, frame_energy: f32, powers: &[f32]) {
        self.energy.push(frame_energy);
        let mut flux = 0.0f32;
        for (&power, previous) in powers.iter().zip(&mut self.previous).skip(1) {
            let mag = power.sqrt();
            flux += (mag - *previous).max(0.0);
            *previous = mag;
        }
        self.onset.push(flux);

        let mut energy = [0.0f32; 12];
        for bin in &self.bins {
            let value = powers[bin.index];
            energy[bin.pitch] += value * bin.w0;
            energy[bin.next_pitch] += value * bin.w1;
        }
        let sum: f32 = energy.iter().sum();
        self.chroma.push(if sum > 1e-6 {
            let inv_sum = 1.0 / sum;
            energy.map(|v| {
                let r = v * inv_sum;
                u8::from(r >= 0.05) + u8::from(r >= 0.1) + u8::from(r >= 0.2) + u8::from(r >= 0.4)
            })
        } else {
            [0; 12]
        });
    }

    pub(super) fn push(&mut self, samples: impl IntoIterator<Item = f32>) {
        let old_len = self.samples.len();
        self.samples.extend(samples);
        self.sample_count += self.samples.len() - old_len;
        let mut start = 0;
        let mut powers_a = [0.0f32; FFT_SIZE / 2];
        let mut powers_b = [0.0f32; FFT_SIZE / 2];
        let inv_hop = 1.0 / HOP as f32;

        // Pack two consecutive real frames into a single complex FFT (real = frame_a, imag = frame_b)
        // and recover their spectra using conjugate symmetry.
        while start + HOP + FFT_SIZE <= self.samples.len() {
            let frame_a = &self.samples[start..start + FFT_SIZE];
            let frame_b = &self.samples[start + HOP..start + HOP + FFT_SIZE];
            let energy_a = frame_a[..HOP].iter().map(|&s| s * s).sum::<f32>() * inv_hop;
            let energy_b = frame_b[..HOP].iter().map(|&s| s * s).sum::<f32>() * inv_hop;

            for (((re, im), (&sa, &sb)), &gain) in self
                .real
                .iter_mut()
                .zip(&mut self.imag)
                .zip(frame_a.iter().zip(frame_b))
                .zip(&self.fft.window)
            {
                *re = sa * gain;
                *im = sb * gain;
            }
            self.fft.transform(&mut self.real, &mut self.imag);

            for (k, (power_a, power_b)) in
                powers_a.iter_mut().zip(&mut powers_b).enumerate().skip(1)
            {
                let mk = FFT_SIZE - k;
                let zr_k = self.real[k];
                let zi_k = self.imag[k];
                let zr_m = self.real[mk];
                let zi_m = self.imag[mk];

                let xr = 0.5 * (zr_k + zr_m);
                let xi = 0.5 * (zi_k - zi_m);
                let yr = 0.5 * (zi_k + zi_m);
                let yi = 0.5 * (zr_m - zr_k);

                *power_a = xr * xr + xi * xi;
                *power_b = yr * yr + yi * yi;
            }
            self.push_frame_spectrum(energy_a, &powers_a);
            self.push_frame_spectrum(energy_b, &powers_b);
            start += HOP * 2;
        }

        // Trailing single frame (at most one per push).
        if start + FFT_SIZE <= self.samples.len() {
            let frame = &self.samples[start..start + FFT_SIZE];
            let energy = frame[..HOP].iter().map(|&s| s * s).sum::<f32>() * inv_hop;
            for ((real, &sample), &gain) in self.real.iter_mut().zip(frame).zip(&self.fft.window) {
                *real = sample * gain;
            }
            self.imag.fill(0.0);
            self.fft.transform(&mut self.real, &mut self.imag);
            for ((power, &re), &im) in powers_a.iter_mut().zip(&self.real).zip(&self.imag).skip(1) {
                *power = re * re + im * im;
            }
            self.push_frame_spectrum(energy, &powers_a);
            start += HOP;
        }
        self.samples.copy_within(start.., 0);
        self.samples.truncate(self.samples.len() - start);
    }

    pub(super) fn finish(self) -> AudioFeatures {
        let weights: [f32; SMOOTH] =
            std::array::from_fn(|i| 0.5 * (1.0 - (TAU * (i as f32 + 0.5) / SMOOTH as f32).cos()));
        let len = self.chroma.len();
        let chroma_f32: Vec<[f32; 12]> = self
            .chroma
            .iter()
            .map(|c| std::array::from_fn(|j| f32::from(c[j])))
            .collect();
        let half = SMOOTH / 2;
        let cens = (0..len)
            .map(|index| {
                let mut row = [0.0f32; 12];
                if index >= half && index + half < len {
                    let slice = &chroma_f32[index - half..index - half + SMOOTH];
                    for (src, &weight) in slice.iter().zip(&weights) {
                        for (output, value) in row.iter_mut().zip(src) {
                            *output += value * weight;
                        }
                    }
                } else {
                    for (i, &weight) in weights.iter().enumerate() {
                        let frame = (index + i).saturating_sub(half).min(len - 1);
                        let src = &chroma_f32[frame];
                        for (output, value) in row.iter_mut().zip(src) {
                            *output += value * weight;
                        }
                    }
                }
                let norm = row.iter().map(|v| v * v).sum::<f32>().sqrt();
                if norm > 1e-6 {
                    let inv = 1.0 / norm;
                    for v in &mut row {
                        *v *= inv;
                    }
                }
                row
            })
            .collect();
        AudioFeatures {
            fps: f64::from(SAMPLE_RATE) / HOP as f64,
            duration_secs: self.sample_count as f64 / f64::from(SAMPLE_RATE),
            chroma: self.chroma,
            cens,
            onset: self.onset,
            energy: self.energy,
        }
    }
}

pub(super) fn has_vocal_onset(audio: &AudioFeatures, first_line: f64) -> bool {
    let energy = &audio.energy;
    let fps = audio.fps;
    if first_line < 1.5 {
        let end = (((first_line + 1.5) * fps).ceil() as usize).min(energy.len());
        return end > 0 && energy[..end].iter().sum::<f32>() / end as f32 >= 1e-4;
    }
    [(0.1, 0.01), (0.5, 0.002)]
        .into_iter()
        .any(|(seconds, delta)| {
            let width = (seconds * fps).round().max(1.0) as usize;
            let start = (((first_line - 1.5) * fps) as usize).max(width);
            let end = (((first_line + 1.5) * fps).ceil() as usize)
                .min(energy.len().saturating_sub(width));
            let mean = |i: usize| energy[i..i + width].iter().sum::<f32>() / width as f32;
            (start..=end).step_by((width / 2).max(1)).any(|i| {
                let before = mean(i - width);
                let after = mean(i);
                after >= before * 1.6 && after - before >= delta
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // The original extractor used one FFT per frame, hypot, and clamped smoothing
    // for every frame. Keep that calculation independent of the packed FFT.
    fn reference_features(samples: &[f32]) -> (Vec<[u8; 12]>, Vec<f32>, Vec<f32>) {
        let fft = Fft::new(FFT_SIZE).unwrap();
        let mut real = [0.0; FFT_SIZE];
        let mut imag = [0.0; FFT_SIZE];
        let mut mag = [0.0; FFT_SIZE / 2];
        let mut previous = [0.0; FFT_SIZE / 2];
        let mut onset = Vec::new();
        let mut energies = Vec::new();
        let mut chroma = Vec::new();
        let mut start = 0;
        while start + FFT_SIZE <= samples.len() {
            let frame = &samples[start..start + FFT_SIZE];
            for ((real, &sample), &gain) in real.iter_mut().zip(frame).zip(&fft.window) {
                *real = sample * gain;
            }
            imag.fill(0.0);
            fft.transform(&mut real, &mut imag);
            energies.push(
                frame[..HOP]
                    .iter()
                    .map(|sample| sample * sample)
                    .sum::<f32>()
                    / HOP as f32,
            );
            let mut flux = 0.0;
            for (k, magnitude) in mag.iter_mut().enumerate().skip(1) {
                *magnitude = real[k].hypot(imag[k]);
                flux += (*magnitude - previous[k]).max(0.0);
            }
            onset.push(flux);
            std::mem::swap(&mut mag, &mut previous);
            let mut energy = [0.0; 12];
            for (index, magnitude) in previous.iter().enumerate().skip(1) {
                let freq = index as f32 * SAMPLE_RATE as f32 / FFT_SIZE as f32;
                if !(65.0..=3500.0).contains(&freq) {
                    continue;
                }
                let pitch = (12.0 * (freq / 440.0).log2() + 69.0).rem_euclid(12.0);
                let bin = pitch as usize % 12;
                let value = magnitude.powi(2);
                energy[bin] += value * (1.0 - pitch.fract());
                energy[(bin + 1) % 12] += value * pitch.fract();
            }
            let sum: f32 = energy.iter().sum();
            chroma.push(if sum > 1e-6 {
                energy.map(|v| {
                    [0.05, 0.1, 0.2, 0.4].partition_point(|threshold| v / sum >= *threshold) as u8
                })
            } else {
                [0; 12]
            });
            start += HOP;
        }
        (chroma, onset, energies)
    }

    fn reference_cens(chroma: &[[u8; 12]]) -> Vec<[f32; 12]> {
        let weights: [f32; SMOOTH] =
            std::array::from_fn(|i| 0.5 * (1.0 - (TAU * (i as f32 + 0.5) / SMOOTH as f32).cos()));
        (0..chroma.len())
            .map(|index| {
                let mut row = [0.0; 12];
                for (i, weight) in weights.iter().enumerate() {
                    let frame = (index + i).saturating_sub(SMOOTH / 2).min(chroma.len() - 1);
                    for (output, value) in row.iter_mut().zip(chroma[frame]) {
                        *output += f32::from(value) * weight;
                    }
                }
                let norm = row.iter().map(|v| v * v).sum::<f32>().sqrt();
                if norm > 1e-6 {
                    row.iter_mut().for_each(|value| *value /= norm);
                }
                row
            })
            .collect()
    }

    #[test]
    fn packed_fft_and_cens_match_single_fft_reference() {
        let samples: Vec<_> = (0..SAMPLE_RATE * 25)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                if !(0.5..24.5).contains(&t) {
                    return 0.0;
                }
                0.43 * (TAU * (190.0 + 12.0 * t) * t).sin()
                    + 0.31 * (TAU * 277.18 * t).sin()
                    + 0.13 * (TAU * 659.25 * t).cos()
            })
            .collect();
        let fast = extract_features(&samples);
        let (chroma, onset, energies) = reference_features(&samples);
        let cens = reference_cens(&chroma);
        assert_eq!(fast.chroma.len(), chroma.len());
        let flips = fast
            .chroma
            .iter()
            .zip(&chroma)
            .filter(|(a, b)| a != b)
            .count();
        assert!(flips * 1000 < chroma.len(), "{flips} chroma frames differ");
        for (actual, expected) in fast.cens.iter().flatten().zip(cens.iter().flatten()) {
            assert!((actual - expected).abs() < 1e-3);
        }
        for (actual, expected) in fast.onset.iter().zip(onset) {
            assert!((actual - expected).abs() < 0.002 + expected * 0.001);
        }
        for (actual, expected) in fast.energy.iter().zip(energies) {
            assert!((actual - expected).abs() < 1e-6);
        }
    }
}
