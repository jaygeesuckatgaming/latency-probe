//! Test signal and the maths that finds it again.
//!
//! A linear chirp is used rather than a click: a mixer may EQ or compress the
//! signal, and a broadband sweep still correlates at the same lag while a click
//! smears. Correlation runs on a decimated copy so a 20 s capture is a few
//! tens of millions of multiply-adds, not a second of work.

/// Linear chirp with a Hann window. `ms` is the length in milliseconds.
pub fn chirp(rate: u32, ms: f32, from_hz: f32, to_hz: f32, amplitude: f32) -> Vec<f32> {
    let rate = rate.max(1) as f32;
    let length = ((ms / 1000.0) * rate).round().max(8.0) as usize;
    let duration = length as f32 / rate;
    let mut out = Vec::with_capacity(length);
    for index in 0..length {
        let t = index as f32 / rate;
        let phase = 2.0
            * std::f32::consts::PI
            * (from_hz * t + (to_hz - from_hz) / (2.0 * duration) * t * t);
        // Hann window keeps the sweep from clicking at its edges, which would
        // otherwise correlate like a second, earlier impulse.
        let window = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * index as f32 / length as f32).cos();
        out.push(phase.sin() * window * amplitude);
    }
    out
}

/// Box-average decimation to roughly `target_hz`. Averaging is a crude low-pass,
/// which is fine for a sweep that stays well under the new Nyquist.
pub fn decimate(input: &[f32], source_rate: u32, target_hz: u32) -> (Vec<f32>, u32) {
    let factor = (source_rate / target_hz.max(1)).max(1) as usize;
    if factor == 1 {
        return (input.to_vec(), source_rate);
    }
    let mut out = Vec::with_capacity(input.len() / factor + 1);
    for chunk in input.chunks(factor) {
        if chunk.len() < factor {
            break;
        }
        out.push(chunk.iter().sum::<f32>() / factor as f32);
    }
    (out, source_rate / factor as u32)
}

/// Peak sample amplitude in dBFS.
pub fn peak_dbfs(samples: &[f32]) -> f64 {
    let peak = samples
        .iter()
        .fold(0.0f32, |acc, sample| acc.max(sample.abs()));
    if peak <= 0.0 {
        f64::NEG_INFINITY
    } else {
        20.0 * (peak as f64).log10()
    }
}

/// Normalised cross-correlation peaks. Returns lags (sample indices into
/// `capture`) in ascending order, keeping only local maxima above
/// `threshold_ratio` of the best score and at least one template apart.
pub fn find_peaks(capture: &[f32], template: &[f32], threshold_ratio: f64) -> Vec<(usize, f64)> {
    let n = capture.len();
    let m = template.len();
    if m == 0 || n < m {
        return Vec::new();
    }

    // Prefix sums of squares so the sliding energy is O(1) per lag.
    let mut prefix = vec![0.0f64; n + 1];
    for (index, sample) in capture.iter().enumerate() {
        prefix[index + 1] = prefix[index] + (*sample as f64) * (*sample as f64);
    }
    let template_energy: f64 = template
        .iter()
        .map(|sample| (*sample as f64) * (*sample as f64))
        .sum();
    if template_energy <= 0.0 {
        return Vec::new();
    }

    let mut scores = Vec::with_capacity(n - m + 1);
    let mut best = 0.0f64;
    for lag in 0..=(n - m) {
        let mut dot = 0.0f64;
        for index in 0..m {
            dot += capture[lag + index] as f64 * template[index] as f64;
        }
        let energy = (prefix[lag + m] - prefix[lag]).max(0.0);
        let denominator = (energy * template_energy).sqrt();
        let score = if denominator > 0.0 {
            dot / denominator
        } else {
            0.0
        };
        best = best.max(score);
        scores.push(score);
    }
    if best <= 0.0 {
        return Vec::new();
    }

    let threshold = best * threshold_ratio;
    let mut peaks: Vec<(usize, f64)> = Vec::new();
    for lag in 0..scores.len() {
        let score = scores[lag];
        if score < threshold {
            continue;
        }
        let left = if lag > 0 { scores[lag - 1] } else { f64::NEG_INFINITY };
        let right = if lag + 1 < scores.len() {
            scores[lag + 1]
        } else {
            f64::NEG_INFINITY
        };
        if score >= left && score >= right {
            // Keep the strongest peak within one template length.
            match peaks.last() {
                Some(&(last, last_score)) if lag < last + m => {
                    if score > last_score {
                        peaks.pop();
                        peaks.push((lag, score));
                    }
                }
                _ => peaks.push((lag, score)),
            }
        }
    }
    peaks
}
