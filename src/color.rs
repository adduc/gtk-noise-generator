// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

//! Dedicated generators for the noise colors: white noise through one filter
//! designed to follow that color's ideal curve, rather than the equalizer's
//! eleven bands. Every slope on the tone slider gets one, and so do grey and
//! green. Each matches its curve within about ±0.4 dB from 20 Hz to 20 kHz,
//! then rolls off below ~10 Hz through the shared infrasound high-pass.

use std::f64::consts::{PI, TAU};

use crate::dsp::{
    self, AUDIBLE_FLOOR_HZ, Cascade, Section, WHITE_VARIANCE, integrate_power, matched_complex,
    matched_real, normalizing_gain,
};
use crate::noise::{MIN_SLOPE, SLOPE_STEP};

/// Positions on the tone slider, from `MIN_SLOPE` to `MAX_SLOPE`.
pub const SLOPE_COUNT: usize = 13;

/// The slope at tone-slider position `index`.
pub fn slope_at(index: usize) -> f32 {
    MIN_SLOPE + index as f32 * SLOPE_STEP
}

/// The tone-slider position nearest `slope`.
pub fn slope_index(slope: f32) -> usize {
    (((slope - MIN_SLOPE) / SLOPE_STEP).round().max(0.0) as usize).min(SLOPE_COUNT - 1)
}

/// The slope network places a pole/zero pair this often...
const PAIRS_PER_OCTAVE: f64 = 2.0;
/// ...from here (well under the infrasound corner, so the slope holds
/// through the audible range)...
const NETWORK_FLOOR_HZ: f64 = 1.0;
/// ...to twice the sample rate (capped), so the slope is steady up to Nyquist.
const NETWORK_CEILING_HZ: f64 = 400_000.0;

/// Grey follows inverse A-weighting down to here, then levels off through a
/// 4th-order Butterworth knee: within 0.7 dB of the curve at 31 Hz, but no
/// endless climb (+57 dB at 16 Hz) into infrasound that would eat headroom.
const GREY_KNEE_HZ: f64 = 25.0;

/// Green is a band-pass on the middle of the spectrum, two octaves wide at
/// −3 dB (250 Hz–1 kHz), falling 6 dB/octave beyond.
const GREEN_CENTER_HZ: f64 = 500.0;
const GREEN_Q: f64 = 2.0 / 3.0;

/// The curve a color generator follows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Curve {
    /// A straight line of this many dB/octave: −6 brown, −3 pink, 0 white,
    /// +3 blue, +6 violet, or anything between on the tone slider.
    Slope(f32),
    Grey,
    Green,
}

impl Curve {
    /// The ideal power response in dB, up to a constant, before the
    /// infrasound high-pass.
    pub fn ideal_db(self, freq: f64) -> f64 {
        match self {
            Curve::Slope(slope) => slope as f64 * freq.log2(),
            Curve::Grey => {
                -a_weighting_db(freq) - 10.0 * (1.0 + (GREY_KNEE_HZ / freq).powi(8)).log10()
            }
            Curve::Green => {
                let x = GREEN_Q * (freq / GREEN_CENTER_HZ - GREEN_CENTER_HZ / freq);
                -10.0 * (1.0 + x * x).log10()
            }
        }
    }

    /// The filter that shapes white noise into this curve, before the
    /// top-end correction and the infrasound high-pass.
    fn design(self, sample_rate: f64) -> Cascade {
        let mut cascade = Cascade::default();
        match self {
            Curve::Slope(slope) => slope_network(slope as f64, sample_rate, &mut cascade),
            Curve::Grey => {
                // Inverse A-weighting: A-weighting's poles become zeros, and its
                // four zeros at DC become the knee's four Butterworth poles.
                let z = |f| matched_real(f, sample_rate);
                cascade.push(Section::real_roots([z(20.6), z(20.6)], [0.0, 0.0]));
                cascade.push(Section::real_roots([z(107.7), z(737.9)], [0.0, 0.0]));
                cascade.push(Section::real_roots([z(12194.0), z(12194.0)], [0.0, 0.0]));
                let w = TAU * GREY_KNEE_HZ;
                for k in 0..2 {
                    let angle = PI * (2 * k + 5) as f64 / 8.0;
                    let pole = (w * angle.cos(), w * angle.sin());
                    cascade.push(Section::pole_pair(matched_complex(pole, sample_rate)));
                }
            }
            Curve::Green => {
                // (ω₀/Q)·s / (s² + (ω₀/Q)·s + ω₀²): a zero at DC and one pole pair.
                let w0 = TAU * GREEN_CENTER_HZ;
                let decay = w0 / (2.0 * GREEN_Q);
                let pole = (-decay, (w0 * w0 - decay * decay).sqrt());
                cascade.push(Section::real_roots([1.0, 0.0], [0.0, 0.0]));
                cascade.push(Section::pole_pair(matched_complex(pole, sample_rate)));
            }
        }
        cascade
    }
}

/// A-weighting in dB (IEC 61672), 0 dB at 1 kHz.
fn a_weighting_db(freq: f64) -> f64 {
    let f2 = freq * freq;
    let ra = 12194f64.powi(2) * f2 * f2
        / ((f2 + 20.6f64.powi(2))
            * ((f2 + 107.7f64.powi(2)) * (f2 + 737.9f64.powi(2))).sqrt()
            * (f2 + 12194f64.powi(2)));
    20.0 * ra.log10() + 2.0
}

/// A network of real poles and zeros, alternating and evenly spaced in log
/// frequency. Each pole turns the response down 6 dB/octave and each zero
/// turns it back up, so placing every zero |slope|/6 of the way to the next
/// pole averages out to exactly `slope` dB/octave (for a negative slope; a
/// positive one puts the zeros first). Two pairs per octave keep the ripple
/// to a few hundredths of a dB.
fn slope_network(slope: f64, sample_rate: f64, cascade: &mut Cascade) {
    let fraction = slope.abs() / 6.0;
    if fraction == 0.0 {
        return;
    }
    let ratio = 2f64.powf(1.0 / PAIRS_PER_OCTAVE);
    let top = (2.0 * sample_rate).min(NETWORK_CEILING_HZ);
    let mut pairs = Vec::new();
    let mut freq = NETWORK_FLOOR_HZ;
    while freq < top {
        let (first, second) = (freq, freq * ratio.powf(fraction));
        let (zero, pole) = if slope < 0.0 {
            (second, first)
        } else {
            (first, second)
        };
        pairs.push((
            matched_real(zero, sample_rate),
            matched_real(pole, sample_rate),
        ));
        freq *= ratio;
    }
    for chunk in pairs.chunks(2) {
        let (z1, p1) = chunk[0];
        let (z2, p2) = chunk.get(1).copied().unwrap_or((0.0, 0.0));
        cascade.push(Section::real_roots([z1, z2], [p1, p2]));
    }
}

/// How far `cascade` strays from `curve` between 1 kHz and the top of the
/// audible range, as the worst error in dB (levels relative to 1 kHz).
fn top_error(cascade: &Cascade, curve: Curve, sample_rate: f64) -> f64 {
    let high = 20_000f64.min(0.47 * sample_rate);
    let db = |f: f64| 10.0 * cascade.power_response(f, sample_rate).log10() - curve.ideal_db(f);
    let reference = db(1000.0);
    (0..=48)
        .map(|k| (db(1000.0 * (high / 1000.0).powf(k as f64 / 48.0)) - reference).abs())
        .fold(0.0, f64::max)
}

/// A first-order section, fitted per curve, that undoes how the matched-Z
/// transform bends the top octave: a zero at −t trims the highs (t > 0), a
/// pole at −|t| lifts them (t < 0). For brown, this is the difference between
/// integrated white noise, +2.6 dB at 20 kHz, and a true 1/f² curve.
fn top_correction(cascade: &Cascade, curve: Curve, sample_rate: f64) -> Section {
    let section = |t: f64| {
        if t >= 0.0 {
            Section::real_roots([-t, 0.0], [0.0, 0.0])
        } else {
            Section::real_roots([0.0, 0.0], [t, 0.0])
        }
    };
    let error = |t: f64| {
        let mut trial = *cascade;
        trial.push(section(t));
        top_error(&trial, curve, sample_rate)
    };
    // Coarse scan, then golden-section refinement around the best point.
    const SPAN: f64 = 0.6;
    const STEPS: usize = 60;
    let step = 2.0 * SPAN / STEPS as f64;
    let best = (0..=STEPS)
        .map(|k| -SPAN + k as f64 * step)
        .min_by(|a, b| error(*a).total_cmp(&error(*b)))
        .unwrap_or(0.0);
    let (mut lo, mut hi) = (best - step, best + step);
    let golden = (5f64.sqrt() - 1.0) / 2.0;
    for _ in 0..30 {
        let (m1, m2) = (hi - golden * (hi - lo), lo + golden * (hi - lo));
        if error(m1) < error(m2) {
            hi = m2;
        } else {
            lo = m1;
        }
    }
    section((lo + hi) / 2.0)
}

/// One color's generator: its filter, ready to run, and the gain that
/// normalizes its loudness. Copyable, so the audio thread can take a fresh
/// one from a [`SoundBank`] without allocating.
#[derive(Clone, Copy, Debug)]
pub struct ColorFilter {
    cascade: Cascade,
    gain: f64,
}

impl ColorFilter {
    pub fn new(curve: Curve, sample_rate: f32) -> Self {
        let fs = sample_rate as f64;
        let mut cascade = curve.design(fs);
        cascade.push(top_correction(&cascade, curve, fs));
        for section in dsp::infrasound_highpass(fs) {
            cascade.push(section);
        }
        let power = |f: f64| cascade.power_response(f, fs);
        let total = WHITE_VARIANCE * integrate_power(power, 0.0, fs / 2.0, fs);
        let audible = WHITE_VARIANCE * integrate_power(power, AUDIBLE_FLOOR_HZ, fs / 2.0, fs);
        Self {
            cascade,
            gain: normalizing_gain(audible, total) as f64,
        }
    }

    /// Shapes one white-noise sample.
    pub fn process(&mut self, white: f32) -> f32 {
        (self.cascade.process(white as f64) * self.gain) as f32
    }

    /// Output power response, gain included.
    #[cfg(test)]
    fn power_response(&self, freq: f64, sample_rate: f64) -> f64 {
        self.cascade.power_response(freq, sample_rate) * self.gain * self.gain
    }
}

/// Every color's generator for one sample rate, designed once when the
/// stream opens (designing is too slow for the audio thread).
pub struct SoundBank {
    slopes: [ColorFilter; SLOPE_COUNT],
    grey: ColorFilter,
    green: ColorFilter,
}

impl SoundBank {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            slopes: std::array::from_fn(|i| {
                ColorFilter::new(Curve::Slope(slope_at(i)), sample_rate)
            }),
            grey: ColorFilter::new(Curve::Grey, sample_rate),
            green: ColorFilter::new(Curve::Green, sample_rate),
        }
    }

    /// A fresh copy of `curve`'s generator, with clear filter state.
    pub fn filter(&self, curve: Curve) -> ColorFilter {
        match curve {
            Curve::Slope(slope) => self.slopes[slope_index(slope)],
            Curve::Grey => self.grey,
            Curve::Green => self.green,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::{MAX_TOTAL_RMS, TARGET_RMS, XorShift32};
    use crate::noise::MAX_SLOPE;

    const RATES: [f32; 2] = [44_100.0, 48_000.0];

    fn curves() -> Vec<Curve> {
        (0..SLOPE_COUNT)
            .map(|i| Curve::Slope(slope_at(i)))
            .chain([Curve::Grey, Curve::Green])
            .collect()
    }

    #[test]
    fn slope_positions_cover_the_tone_slider() {
        assert_eq!(slope_at(0), MIN_SLOPE);
        assert_eq!(slope_at(SLOPE_COUNT - 1), MAX_SLOPE);
        for i in 0..SLOPE_COUNT {
            assert_eq!(slope_index(slope_at(i)), i);
        }
    }

    /// The headline promise: each color follows its ideal curve across the
    /// audible range. (Below 20 Hz the infrasound high-pass takes over.)
    #[test]
    fn colors_follow_their_curves_from_20_hz_to_20_khz() {
        for sample_rate in RATES {
            let fs = sample_rate as f64;
            for curve in curves() {
                let filter = ColorFilter::new(curve, sample_rate);
                let mut hp = Cascade::default();
                dsp::infrasound_highpass(fs)
                    .into_iter()
                    .for_each(|s| hp.push(s));
                // Compare the color itself, with the shared high-pass divided out.
                let db = |f: f64| {
                    10.0 * (filter.power_response(f, fs) / hp.power_response(f, fs)).log10()
                        - curve.ideal_db(f)
                };
                let reference = db(1000.0);
                let worst = (0..=400)
                    .map(|k| {
                        let f = 20.0 * 1000f64.powf(k as f64 / 400.0);
                        (f, db(f) - reference)
                    })
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                    .unwrap();
                assert!(
                    worst.1.abs() < 0.4,
                    "{sample_rate} {curve:?}: {:+.2} dB at {:.0} Hz",
                    worst.1,
                    worst.0
                );
            }
        }
    }

    #[test]
    fn grey_is_inverse_a_weighting_and_green_is_two_octaves_wide() {
        // Inverse A-weighting, relative to 1 kHz, from the IEC table.
        let grey = |f: f64| Curve::Grey.ideal_db(f) - Curve::Grey.ideal_db(1000.0);
        for (f, want) in [(100.0, 19.1), (250.0, 8.6), (4000.0, -1.0), (10000.0, 2.5)] {
            assert!((grey(f) - want).abs() < 0.1, "{f} Hz: {}", grey(f));
        }
        let green = |f: f64| Curve::Green.ideal_db(f);
        assert!(green(500.0).abs() < 1e-9);
        assert!((green(250.0) + 3.01).abs() < 0.01);
        assert!((green(1000.0) + 3.01).abs() < 0.01);
    }

    #[test]
    fn colors_roll_off_below_hearing() {
        let sample_rate = 48_000.0;
        let curve = Curve::Slope(-6.0);
        let filter = ColorFilter::new(curve, sample_rate);
        let relative = |f: f64| {
            10.0 * filter.power_response(f, sample_rate as f64).log10() - curve.ideal_db(f)
        };
        let at_40 = relative(40.0);
        assert!((relative(12.0) - at_40 + 0.5).abs() < 0.2);
        assert!(relative(5.0) - at_40 < -20.0);
    }

    /// Generated noise has the level the normalization predicts: the audible
    /// part on target (or the total at the ceiling), and no clipping.
    #[test]
    fn colors_are_normalized_and_do_not_clip() {
        for sample_rate in RATES {
            let fs = sample_rate as f64;
            for curve in curves() {
                let mut filter = ColorFilter::new(curve, sample_rate);
                let power = |f: f64| filter.power_response(f, fs);
                let total =
                    (WHITE_VARIANCE * integrate_power(power, 0.0, fs / 2.0, fs)).sqrt() as f32;
                let audible = (WHITE_VARIANCE
                    * integrate_power(power, AUDIBLE_FLOOR_HZ, fs / 2.0, fs))
                .sqrt() as f32;
                if total < MAX_TOTAL_RMS * 0.999 {
                    assert!((audible - TARGET_RMS).abs() < 1e-3, "{curve:?} {audible}");
                } else {
                    assert!((total - MAX_TOTAL_RMS).abs() < 1e-3, "{curve:?} {total}");
                }

                let mut rng = XorShift32::new(1234);
                let n = 20 * sample_rate as usize;
                let (mut sum_sq, mut peak) = (0.0f64, 0.0f32);
                for i in 0..n {
                    let s = filter.process(rng.next_f32());
                    if i >= n / 10 {
                        sum_sq += (s as f64).powi(2); // skip the start-up transient
                        peak = peak.max(s.abs());
                    }
                }
                let rms = (sum_sq / (n - n / 10) as f64).sqrt() as f32;
                println!(
                    "{sample_rate} {curve:?}: audible {audible:.3} total {total:.3} measured {rms:.3} peak {peak:.3}"
                );
                assert!(
                    (rms - total).abs() < 0.05 * total,
                    "{curve:?} rms {rms} vs {total}"
                );
                assert!(peak < 1.0, "{curve:?} peak {peak}");
            }
        }
    }
}
