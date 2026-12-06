// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

//! Building blocks shared by the noise generators: biquad sections and
//! cascades of them, the infrasound high-pass every generator ends with,
//! spectrum integration for loudness normalization, and the random source.

use std::f64::consts::{PI, TAU};

/// Output RMS after normalization, so changing the sound changes its tone
/// but not its loudness. Only content at or above `AUDIBLE_FLOOR_HZ` counts.
pub const TARGET_RMS: f32 = 0.15;

/// Normalization ignores content below this. Infrasound is felt more than
/// heard, so counting it would turn bass-heavy sounds' audible part down.
pub const AUDIBLE_FLOOR_HZ: f64 = 20.0;

/// The most total output RMS, infrasound included, that normalization may
/// produce. Peaks of Gaussian-like noise rarely pass 5.5× RMS, so this keeps
/// full volume clear of clipping. Only sounds heavy in infrasound reach it,
/// and their audible part then sits a little under `TARGET_RMS`.
pub const MAX_TOTAL_RMS: f32 = 0.18;

/// Corner of the infrasound high-pass every generator ends with: 4th-order
/// Butterworth, so −0.5 dB at 12 Hz (about the lowest anyone hears), −1.8 dB
/// at 10 Hz, and −21 dB at 5 Hz. Below that is only rumble that eats headroom.
pub const INFRASOUND_CORNER_HZ: f64 = 9.2;

/// Variance of a uniform [-1, 1) white noise sample.
pub const WHITE_VARIANCE: f64 = 1.0 / 3.0;

/// One biquad section, (b0 + b1·z⁻¹ + b2·z⁻²) / (1 + a1·z⁻¹ + a2·z⁻²). Run
/// in f64: low-frequency poles sit so close to the unit circle that f32
/// coefficients would detune them by a few percent.
#[derive(Clone, Copy, Debug, Default)]
pub struct Section {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Section {
    /// Passes its input through unchanged.
    pub const IDENTITY: Section = Section {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
        z1: 0.0,
        z2: 0.0,
    };

    /// Digitizes the analog section (n2·s² + n1·s + n0) / (s² + a·s + b)
    /// with the bilinear transform s = k·(1 − z⁻¹)/(1 + z⁻¹), k = 2·sample rate.
    pub fn from_analog([n2, n1, n0]: [f64; 3], a: f64, b: f64, k: f64) -> Self {
        let kk = k * k;
        let d0 = kk + a * k + b;
        Self {
            b0: (n2 * kk + n1 * k + n0) / d0,
            b1: 2.0 * (n0 - n2 * kk) / d0,
            b2: (n2 * kk - n1 * k + n0) / d0,
            a1: 2.0 * (b - kk) / d0,
            a2: (kk - a * k + b) / d0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// (1 − z₁·z⁻¹)(1 − z₂·z⁻¹) / ((1 − p₁·z⁻¹)(1 − p₂·z⁻¹)) for real roots in
    /// the z-plane. A root of 0 contributes nothing.
    pub fn real_roots([z1, z2]: [f64; 2], [p1, p2]: [f64; 2]) -> Self {
        Self {
            b0: 1.0,
            b1: -(z1 + z2),
            b2: z1 * z2,
            a1: -(p1 + p2),
            a2: p1 * p2,
            ..Self::IDENTITY
        }
    }

    /// An all-pole section for the conjugate pair of `pole` (z-plane).
    pub fn pole_pair(pole: Complex) -> Self {
        Self {
            a1: -2.0 * pole.0,
            a2: pole.0 * pole.0 + pole.1 * pole.1,
            ..Self::IDENTITY
        }
    }

    /// True for the all-zero section that silences a band.
    #[cfg(test)]
    pub fn is_silent(&self) -> bool {
        self.b0 == 0.0 && self.b1 == 0.0 && self.b2 == 0.0
    }

    /// Transposed direct form II.
    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    /// Power gain |H|² at `w` radians per sample.
    pub fn power_response(&self, w: f64) -> f64 {
        self.power_at(&Phasor::new(w))
    }

    fn power_at(&self, e: &Phasor) -> f64 {
        let mag_sq = |c0: f64, c1: f64, c2: f64| {
            let re = c0 + c1 * e.cos1 + c2 * e.cos2;
            let im = c1 * e.sin1 + c2 * e.sin2;
            re * re + im * im
        };
        mag_sq(self.b0, self.b1, self.b2) / mag_sq(1.0, self.a1, self.a2)
    }
}

/// cos and sin of w and 2w, shared by every section evaluated at one frequency.
struct Phasor {
    cos1: f64,
    sin1: f64,
    cos2: f64,
    sin2: f64,
}

impl Phasor {
    fn new(w: f64) -> Self {
        let (sin1, cos1) = w.sin_cos();
        let (sin2, cos2) = (2.0 * w).sin_cos();
        Self {
            cos1,
            sin1,
            cos2,
            sin2,
        }
    }
}

/// Most sections any generator needs. The slope network is the longest: two
/// first-order pairs per biquad, two pairs per octave from 1 Hz to twice the
/// sample rate, which is 20 biquads even at 384 kHz, plus three more.
pub const MAX_SECTIONS: usize = 24;

/// Biquads in series, in a fixed-size array so it can be copied onto the
/// audio thread without allocating.
#[derive(Clone, Copy, Debug)]
pub struct Cascade {
    sections: [Section; MAX_SECTIONS],
    len: usize,
}

impl Default for Cascade {
    fn default() -> Self {
        Self {
            sections: [Section::IDENTITY; MAX_SECTIONS],
            len: 0,
        }
    }
}

impl Cascade {
    /// Appends a section. Cascades are built when the stream opens, never on
    /// the audio thread, and every design stays under `MAX_SECTIONS`.
    pub fn push(&mut self, section: Section) {
        assert!(self.len < MAX_SECTIONS, "cascade is full");
        self.sections[self.len] = section;
        self.len += 1;
    }

    pub fn process(&mut self, x: f64) -> f64 {
        self.sections[..self.len]
            .iter_mut()
            .fold(x, |y, s| s.process(y))
    }

    /// Power gain |H(f)|² at `freq` Hz.
    pub fn power_response(&self, freq: f64, sample_rate: f64) -> f64 {
        let e = Phasor::new(TAU * freq / sample_rate);
        self.sections[..self.len]
            .iter()
            .map(|s| s.power_at(&e))
            .product()
    }
}

/// z-plane position of a real analog root at `freq` Hz, by the matched-Z
/// transform (s = −2πf ↦ z = e^(−2πf/fs)).
pub fn matched_real(freq: f64, sample_rate: f64) -> f64 {
    (-TAU * freq / sample_rate).exp()
}

/// z-plane position of the analog root `s` (rad/s), by the matched-Z transform.
pub fn matched_complex(s: Complex, sample_rate: f64) -> Complex {
    let r = (s.0 / sample_rate).exp();
    let (sin, cos) = (s.1 / sample_rate).sin_cos();
    (r * cos, r * sin)
}

/// The two sections of the infrasound high-pass (see `INFRASOUND_CORNER_HZ`).
pub fn infrasound_highpass(sample_rate: f64) -> [Section; 2] {
    let k = 2.0 * sample_rate;
    let corner = k * (PI * INFRASOUND_CORNER_HZ / sample_rate).tan();
    // 4th-order Butterworth: two sections with Q = 1/(2·cos(π/8)) and 1/(2·cos(3π/8)).
    [PI / 8.0, 3.0 * PI / 8.0].map(|angle| {
        let q = 1.0 / (2.0 * angle.cos());
        Section::from_analog([1.0, 0.0, 0.0], corner / q, corner * corner, k)
    })
}

/// Share of white noise's power that passes a filter with power response
/// `power(f)` between `low` and `high` Hz: (2/fs)·∫|H(f)|² df. Over the whole
/// band (0 Hz to Nyquist) this is the filter's noise gain, Σh[n]².
///
/// Simpson's rule, linear below 1 Hz and in log frequency above it, so a
/// few thousand points resolve both the bass and narrow features up high.
pub fn integrate_power(power: impl Fn(f64) -> f64, low: f64, high: f64, sample_rate: f64) -> f64 {
    fn simpson(f: impl Fn(f64) -> f64, a: f64, b: f64, steps: usize) -> f64 {
        let h = (b - a) / steps as f64;
        let sum: f64 = (0..=steps)
            .map(|n| {
                let weight = if n == 0 || n == steps {
                    1.0
                } else if n % 2 == 1 {
                    4.0
                } else {
                    2.0
                };
                weight * f(a + n as f64 * h)
            })
            .sum();
        sum * h / 3.0
    }
    const SPLIT: f64 = 1.0;
    let mut total = 0.0;
    if low < SPLIT {
        total += simpson(&power, low, high.min(SPLIT), 200);
    }
    if high > SPLIT {
        let (a, b) = (low.max(SPLIT).ln(), high.ln());
        // ∫P(f) df = ∫P(eᵘ)·eᵘ du.
        total += simpson(|u| power(u.exp()) * u.exp(), a, b, 6000);
    }
    total * 2.0 / sample_rate
}

/// The linear gain that brings a sound to `TARGET_RMS` (counting only its
/// audible part), without letting its total pass `MAX_TOTAL_RMS`. Both
/// arguments are output variances at unit gain.
pub fn normalizing_gain(audible_variance: f64, total_variance: f64) -> f32 {
    if audible_variance <= 0.0 {
        return 0.0;
    }
    let target = TARGET_RMS as f64 / audible_variance.sqrt();
    let ceiling = MAX_TOTAL_RMS as f64 / total_variance.sqrt();
    target.min(ceiling) as f32
}

/// Complex numbers as (re, im), just enough for pole calculations.
pub type Complex = (f64, f64);

pub fn c_mul(x: Complex, y: Complex) -> Complex {
    (x.0 * y.0 - x.1 * y.1, x.0 * y.1 + x.1 * y.0)
}

pub fn c_sqrt((re, im): Complex) -> Complex {
    let r = re.hypot(im);
    (
        ((r + re) / 2.0).sqrt(),
        ((r - re) / 2.0).sqrt().copysign(im),
    )
}

/// xorshift32: tiny, fast, allocation-free PRNG. Plenty random for audio,
/// and safe to call from the real-time audio thread.
#[derive(Clone, Copy, Debug)]
pub struct XorShift32(u32);

impl XorShift32 {
    pub fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }

    /// Uniform in [-1, 1).
    pub fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        (x as f32 / u32::MAX as f32) * 2.0 - 1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infrasound_highpass_is_a_butterworth_corner() {
        let fs = 48_000.0;
        let mut hp = Cascade::default();
        infrasound_highpass(fs).into_iter().for_each(|s| hp.push(s));
        let db = |f: f64| 10.0 * hp.power_response(f, fs).log10();
        // Analog 4th-order Butterworth: −10·log10(1 + (fc/f)⁸).
        for f in [5.0, 9.2, 12.0, 20.0, 100.0] {
            let want = -10.0 * (1.0 + (INFRASOUND_CORNER_HZ / f).powi(8)).log10();
            assert!((db(f) - want).abs() < 0.02, "{f} Hz: {} vs {want}", db(f));
        }
        assert!((db(12.0) + 0.5).abs() < 0.05);
    }

    #[test]
    fn integration_matches_impulse_response() {
        // A resonant low section and a one-pole low-pass, against Σh².
        let fs = 48_000.0;
        let mut cascade = Cascade::default();
        cascade.push(Section::pole_pair(matched_complex((-60.0, 600.0), fs)));
        cascade.push(Section::real_roots(
            [0.0, 0.0],
            [matched_real(30.0, fs), 0.0],
        ));
        let mut impulse = cascade;
        let mut sum = 0.0;
        for n in 0..2_000_000 {
            let y = impulse.process(if n == 0 { 1.0 } else { 0.0 });
            sum += y * y;
        }
        let integrated = integrate_power(|f| cascade.power_response(f, fs), 0.0, fs / 2.0, fs);
        assert!(
            (integrated / sum - 1.0).abs() < 1e-4,
            "{integrated} vs {sum}"
        );
    }

    #[test]
    fn normalizing_gain_targets_audible_level_under_a_ceiling() {
        // Plenty of headroom: audible part lands on target.
        let g = normalizing_gain(0.01, 0.012) as f64;
        assert!((g * 0.01f64.sqrt() - TARGET_RMS as f64).abs() < 1e-6);
        // Mostly infrasound: the total is held at the ceiling instead.
        let g = normalizing_gain(0.01, 0.04) as f64;
        assert!((g * 0.04f64.sqrt() - MAX_TOTAL_RMS as f64).abs() < 1e-6);
        assert_eq!(normalizing_gain(0.0, 1.0), 0.0);
    }
}
