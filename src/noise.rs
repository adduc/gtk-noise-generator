// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

//! What the app plays, and the custom equalizer.
//!
//! The noise colors and every tone-slider slope have dedicated generators
//! (see `color.rs`). This module defines the [`Sound`] choice between those
//! and a custom EQ, the presets, and the equalizer engine behind "Custom".
//!
//! Equalizer-shaped noise: each octave band gets its own independent white
//! noise source, band-pass filtered and scaled by that band's gain. Because
//! the bands are uncorrelated, their powers simply add, with no phase
//! interaction between bands. Neighbouring filters overlap, though, so each
//! band's gain is solved for such that the *summed* spectrum at every band's
//! center frequency matches its slider.

use crate::color::Curve;
use crate::dsp::{
    self, AUDIBLE_FLOOR_HZ, Section, WHITE_VARIANCE, XorShift32, c_mul, c_sqrt, integrate_power,
    normalizing_gain,
};

/// Center frequencies of the octave bands, in Hz.
pub const BAND_FREQS: [f32; 11] = [
    15.625, 31.25, 62.5, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
pub const BAND_COUNT: usize = BAND_FREQS.len();

/// Index of the 1 kHz band, which presets pivot around (it stays at 0 dB).
const REFERENCE_BAND: usize = 6;

/// Slider range in dB. Wide enough for brown/violet presets (±6 dB/octave)
/// to reach the 16 Hz band, six octaves below the 1 kHz reference.
pub const MIN_DB: f32 = -36.0;
pub const MAX_DB: f32 = 36.0;

/// Tone slider range in dB/octave, from brown to violet, and its step.
pub const MIN_SLOPE: f32 = -6.0;
pub const MAX_SLOPE: f32 = 6.0;
pub const SLOPE_STEP: f32 = 1.0;

/// Each band spans one octave, from center/√2 to center·√2.
const BAND_EDGE: f64 = std::f64::consts::SQRT_2;

/// Bands' upper edges are capped below Nyquist, where the bilinear transform's
/// frequency warping runs off to infinity.
const MAX_EDGE: f64 = 0.47;

/// A straight-line EQ: `slope` dB/octave, pivoting on 1 kHz. Since the bands
/// are an octave apart, the slope is also the step between adjacent sliders.
pub fn slope_band_db(slope: f32) -> [f32; BAND_COUNT] {
    std::array::from_fn(|i| (slope * (i as f32 - REFERENCE_BAND as f32)).clamp(MIN_DB, MAX_DB))
}

/// The tone-slider position closest to these levels: the least-squares
/// straight line through them, snapped to the slider's steps and range.
pub fn nearest_slope(band_db: &[f32; BAND_COUNT]) -> f32 {
    let n = BAND_COUNT as f32;
    let mean_x = (BAND_COUNT - 1) as f32 / 2.0;
    let mean_y = band_db.iter().sum::<f32>() / n;
    let (mut num, mut den) = (0.0, 0.0);
    for (i, db) in band_db.iter().enumerate() {
        let dx = i as f32 - mean_x;
        num += dx * (db - mean_y);
        den += dx * dx;
    }
    ((num / den / SLOPE_STEP).round() * SLOPE_STEP).clamp(MIN_SLOPE, MAX_SLOPE)
}

/// A slope for display, e.g. "−4.5 dB/octave", with a true minus sign.
pub fn format_slope(slope: f32) -> String {
    let sign = if slope < 0.0 {
        "−"
    } else if slope > 0.0 {
        "+"
    } else {
        ""
    };
    format!("{sign}{} dB/octave", slope.abs())
}

pub fn band_label(index: usize) -> String {
    let f = BAND_FREQS[index];
    if f >= 1000.0 {
        format!("{}k", f / 1000.0)
    } else {
        format!("{}", f.round())
    }
}

/// Grey as equalizer settings, where the custom EQ starts from when grey is
/// playing. Grey itself has a dedicated generator; this is the nearest the
/// sliders get. It's inverse A-weighting, levelled off below 31 Hz: the
/// curve wants +40 dB there and +57 dB at 16 Hz, past the slider range and
/// steeper than the band filters can shape.
const GREY_DB: [f32; BAND_COUNT] = [36.0, 36.0, 26.0, 16.0, 9.0, 3.0, 0.0, -1.0, -1.0, 1.0, 7.0];

/// Green as equalizer settings: a broad hump centred on 500 Hz.
const GREEN_DB: [f32; BAND_COUNT] = [
    -27.0, -21.0, -15.0, -9.0, -3.0, 0.0, -3.0, -9.0, -15.0, -21.0, -27.0,
];

/// Classic noise colors, each played by its own dedicated generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    White,
    Pink,
    Brown,
    Blue,
    Violet,
    Grey,
    Green,
}

impl Preset {
    pub const ALL: [Preset; 7] = [
        Preset::White,
        Preset::Pink,
        Preset::Brown,
        Preset::Blue,
        Preset::Violet,
        Preset::Grey,
        Preset::Green,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Preset::White => "White",
            Preset::Pink => "Pink",
            Preset::Brown => "Brown",
            Preset::Blue => "Blue",
            Preset::Violet => "Violet",
            Preset::Grey => "Grey",
            Preset::Green => "Green",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Preset::White => "Equal power at every frequency. Bright, hissy, like TV static.",
            Preset::Pink => "−3 dB/octave. Equal power per octave, like steady rain.",
            Preset::Brown => "−6 dB/octave. Deep, soft rumble, like a waterfall or strong wind.",
            Preset::Blue => "+3 dB/octave. Sharp and high-pitched, like a hissing spray.",
            Preset::Violet => "+6 dB/octave. Very high-pitched hiss, mostly treble.",
            Preset::Grey => "Inverse A-weighting. Every band sounds roughly equally loud.",
            Preset::Green => "A broad hump centred on 500 Hz. Soft, mid-range wash.",
        }
    }

    /// Slope relative to white noise. Since each band is an octave, the
    /// slope in dB/octave is also the step between adjacent sliders.
    /// `None` for presets that aren't a straight line.
    fn slope_db_per_octave(self) -> Option<f32> {
        match self {
            Preset::White => Some(0.0),
            Preset::Pink => Some(-3.0),
            Preset::Brown => Some(-6.0),
            Preset::Blue => Some(3.0),
            Preset::Violet => Some(6.0),
            Preset::Grey | Preset::Green => None,
        }
    }

    /// The preset with this label, as written to the settings file.
    pub fn from_label(label: &str) -> Option<Preset> {
        Preset::ALL.into_iter().find(|p| p.label() == label)
    }

    /// The straight-line preset with this slope, if one has it.
    pub fn from_slope(slope: f32) -> Option<Preset> {
        Preset::ALL
            .into_iter()
            .find(|p| p.slope_db_per_octave() == Some(slope))
    }

    /// Where this preset sits on the tone slider, if it's a straight line.
    pub fn slope(self) -> Option<f32> {
        self.slope_db_per_octave()
    }

    /// What plays when this preset is picked.
    pub fn sound(self) -> Sound {
        match self {
            Preset::Grey => Sound::Grey,
            Preset::Green => Sound::Green,
            _ => Sound::Tone(self.slope_db_per_octave().unwrap_or(0.0)),
        }
    }

    /// The preset's sound with its equalizer approximation.
    pub fn setting(self) -> Setting {
        Setting::new(self.sound(), [0.0; BAND_COUNT])
    }

    /// The nearest equalizer settings to this preset.
    #[cfg(test)]
    pub fn band_db(self) -> [f32; BAND_COUNT] {
        self.setting().band_db
    }
}

/// What the app plays: one of the dedicated generators, or the custom EQ.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sound {
    /// A straight line of this many dB/octave, on the tone slider's steps.
    Tone(f32),
    Grey,
    Green,
    /// The equalizer's bands.
    Custom,
}

impl Sound {
    /// The dedicated generator's curve, or `None` for the custom EQ.
    pub fn curve(self) -> Option<Curve> {
        match self {
            Sound::Tone(slope) => Some(Curve::Slope(slope)),
            Sound::Grey => Some(Curve::Grey),
            Sound::Green => Some(Curve::Green),
            Sound::Custom => None,
        }
    }

    /// The equalizer settings nearest this sound, or `None` for the custom
    /// EQ, whose settings are its own.
    pub fn band_db(self) -> Option<[f32; BAND_COUNT]> {
        match self {
            Sound::Tone(slope) => Some(slope_band_db(slope)),
            Sound::Grey => Some(GREY_DB),
            Sound::Green => Some(GREEN_DB),
            Sound::Custom => None,
        }
    }
}

/// A sound together with the equalizer settings. For the dedicated
/// generators the equalizer just shows the nearest approximation, ready to
/// tweak from; for the custom EQ it's the sound itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Setting {
    pub sound: Sound,
    pub band_db: [f32; BAND_COUNT],
}

impl Setting {
    /// Pairs `sound` with equalizer settings: its own approximation, or
    /// `custom_db` for the custom EQ. Tones are snapped to the slider.
    pub fn new(sound: Sound, custom_db: [f32; BAND_COUNT]) -> Self {
        let sound = match sound {
            Sound::Tone(slope) => {
                Sound::Tone(((slope / SLOPE_STEP).round() * SLOPE_STEP).clamp(MIN_SLOPE, MAX_SLOPE))
            }
            other => other,
        };
        Self {
            sound,
            band_db: sound.band_db().unwrap_or(custom_db),
        }
    }
}

impl Default for Setting {
    fn default() -> Self {
        Preset::White.setting()
    }
}

/// A preset the sliders can be set from: a built-in color or a saved one.
#[derive(Clone, Debug, PartialEq)]
pub enum PresetRef {
    Builtin(Preset),
    User(String),
}

/// One band's filter, two biquads in series. Every band but the lowest is a
/// 4th-order Butterworth band-pass one octave wide: flat across the band,
/// −3 dB at its edges, and falling 12 dB/octave outside it. The lowest band is
/// a low-pass instead, so it reaches all the way down to DC.
#[derive(Clone, Copy, Default)]
struct BandFilter {
    sections: [Section; 2],
}

impl BandFilter {
    fn new(band: usize, sample_rate: f32) -> Self {
        let freq = BAND_FREQS[band];
        // Bands at or near Nyquist can't be represented; leave them silent.
        if freq >= 0.45 * sample_rate {
            return Self::default();
        }
        let fs = sample_rate as f64;
        let k = 2.0 * fs;
        // Pre-warp the edges so they land exactly where asked after the
        // bilinear transform squeezes the frequency axis.
        let warp = |f: f64| k * (std::f64::consts::PI * f / fs).tan();

        if band == 0 {
            // 2nd-order Butterworth low-pass, ω²/(s² + √2·ω·s + ω²), cornered
            // at this band's upper edge: −3 dB right where the next band's
            // lower edge is, and the same 12 dB/octave as the band skirts.
            let corner = warp(freq as f64 * BAND_EDGE);
            let lowpass = Section::from_analog(
                [0.0, 0.0, corner * corner],
                std::f64::consts::SQRT_2 * corner,
                corner * corner,
                k,
            );
            return Self {
                sections: [lowpass, Section::IDENTITY],
            };
        }

        let low = warp(freq as f64 / BAND_EDGE);
        let high = warp((freq as f64 * BAND_EDGE).min(MAX_EDGE * fs));
        let (center_sq, width) = (low * high, high - low);

        // The 2nd-order Butterworth low-pass prototype has poles at
        // (−1 ± j)/√2. Low-pass → band-pass (s → (s² + ω₀²)/(B·s)) turns the
        // upper one, p, into the two roots of s² − p·B·s + ω₀² = 0; the lower
        // one gives their conjugates. Each conjugate pair is one section.
        let p = (
            -std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        );
        let pb = (p.0 * width, p.1 * width);
        let pb_sq = c_mul(pb, pb);
        let root = c_sqrt((pb_sq.0 - 4.0 * center_sq, pb_sq.1));
        let poles = [
            ((pb.0 + root.0) / 2.0, (pb.1 + root.1) / 2.0),
            ((pb.0 - root.0) / 2.0, (pb.1 - root.1) / 2.0),
        ];
        // The full filter is B²·s² over both denominators: B·s per section.
        // Section for poles q, q̄: s² − 2·Re(q)·s + |q|².
        Self {
            sections: poles.map(|q| {
                Section::from_analog([0.0, width, 0.0], -2.0 * q.0, q.0 * q.0 + q.1 * q.1, k)
            }),
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.sections[0].process(x as f64);
        self.sections[1].process(y) as f32
    }

    /// Power gain |H(f)|² at `freq`.
    fn power_response(&self, freq: f32, sample_rate: f32) -> f32 {
        let w = std::f64::consts::TAU * freq as f64 / sample_rate as f64;
        self.sections
            .iter()
            .map(|s| s.power_response(w))
            .product::<f64>() as f32
    }

    /// Output variance for unit-variance white input, Σh[n]², summed from
    /// the impulse response until what's left is negligible. The lowest bands
    /// ring for tens of thousands of samples, so call this off the audio thread.
    #[cfg(test)]
    fn noise_gain(&self) -> f64 {
        if self.sections[0].is_silent() {
            return 0.0;
        }
        const BLOCK: usize = 4096;
        let mut filter = *self;
        let mut x = 1.0;
        let mut total = 0.0f64;
        loop {
            let mut block = 0.0;
            for _ in 0..BLOCK {
                let y = filter.sections[0].process(x);
                let y = filter.sections[1].process(y);
                block += y * y;
                x = 0.0;
            }
            total += block;
            if block < 1e-12 * total {
                return total;
            }
        }
    }
}

/// Where a band's slider sets the spectrum level: its center frequency, except
/// for the lowest band. That one is a low-pass reaching down to DC, already
/// ~1 dB down at its nominal center, so it's measured an octave lower, where
/// it's flat.
fn level_freq(band: usize) -> f32 {
    if band == 0 {
        BAND_FREQS[0] / 2.0
    } else {
        BAND_FREQS[band]
    }
}

/// Iterations of the overlap solve. Each one shrinks the error by at least
/// the filters' total overlap (< 0.15), so this is far past f32 precision.
const SOLVE_ITERATIONS: usize = 40;

/// How the band filters behave at one sample rate. Compute once per stream
/// and pass to [`band_gains`].
pub struct BandModel {
    /// Each band's output variance for white input, through the infrasound
    /// high-pass that ends the chain.
    variances: [f32; BAND_COUNT],
    /// The same, counting only content at or above `AUDIBLE_FLOOR_HZ`.
    audible_variances: [f32; BAND_COUNT],
    /// `overlap[i][j]`: band j's power gain at band i's [`level_freq`].
    /// The diagonal is about 1 (or 0 for a band silenced near Nyquist).
    overlap: [[f32; BAND_COUNT]; BAND_COUNT],
}

impl BandModel {
    pub fn new(sample_rate: f32) -> Self {
        let fs = sample_rate as f64;
        let filters: [BandFilter; BAND_COUNT] =
            std::array::from_fn(|band| BandFilter::new(band, sample_rate));
        let highpass = dsp::infrasound_highpass(fs);
        let variance = |band: &BandFilter, low: f64| {
            let power = |f: f64| {
                let w = std::f64::consts::TAU * f / fs;
                band.power_response(f as f32, sample_rate) as f64
                    * highpass
                        .iter()
                        .map(|s| s.power_response(w))
                        .product::<f64>()
            };
            (WHITE_VARIANCE * integrate_power(power, low, fs / 2.0, fs)) as f32
        };
        Self {
            variances: filters.each_ref().map(|b| variance(b, 0.0)),
            audible_variances: filters.each_ref().map(|b| variance(b, AUDIBLE_FLOOR_HZ)),
            overlap: std::array::from_fn(|i| {
                filters.map(|b| b.power_response(level_freq(i), sample_rate))
            }),
        }
    }
}

/// Converts slider positions (dB) into linear per-band amplitudes, so the
/// summed spectrum at each band's center sits at its slider's level, and the
/// output's audible part lands at `TARGET_RMS` whatever the EQ shape (unless
/// that would push the total past `MAX_TOTAL_RMS`).
/// Allocation-free and bounded, so it can run on the audio thread.
pub fn band_gains(band_db: &[f32; BAND_COUNT], model: &BandModel) -> [f32; BAND_COUNT] {
    // Solve overlap · power = target for non-negative band powers, by projected
    // Gauss–Seidel. The overlap matrix is symmetric and diagonally dominant,
    // so this converges. A target that neighbours already overshoot (a slider
    // far below both its neighbours) can't be met; that band just goes silent.
    let target = band_db.map(|db| 10f32.powf(db / 10.0));
    let mut power = target;
    for _ in 0..SOLVE_ITERATIONS {
        for i in 0..BAND_COUNT {
            let row = &model.overlap[i];
            if row[i] == 0.0 {
                power[i] = 0.0;
                continue;
            }
            let leak: f32 = (0..BAND_COUNT)
                .filter(|&j| j != i)
                .map(|j| row[j] * power[j])
                .sum();
            power[i] = ((target[i] - leak) / row[i]).max(0.0);
        }
    }

    let weighted = |variances: &[f32; BAND_COUNT]| -> f32 {
        power.iter().zip(variances).map(|(p, v)| p * v).sum()
    };
    let (audible, total) = (
        weighted(&model.audible_variances),
        weighted(&model.variances),
    );
    let scale = normalizing_gain(audible as f64, total as f64);
    power.map(|p| p.sqrt() * scale)
}

/// The custom EQ's generator: the band filters, summed, then the
/// infrasound high-pass. Copyable, so the audio thread can start a fresh one
/// without allocating.
#[derive(Clone, Copy)]
pub struct BandVoice {
    bands: [BandFilter; BAND_COUNT],
    highpass: [Section; 2],
}

impl BandVoice {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            bands: std::array::from_fn(|band| BandFilter::new(band, sample_rate)),
            highpass: dsp::infrasound_highpass(sample_rate as f64),
        }
    }

    /// `gains` are linear amplitudes, as produced by [`band_gains`].
    pub fn next(&mut self, rng: &mut XorShift32, gains: &[f32; BAND_COUNT]) -> f32 {
        let mut sum = 0.0;
        for (band, gain) in self.bands.iter_mut().zip(gains) {
            // Fresh random sample per band keeps the bands uncorrelated.
            sum += (band.process(rng.next_f32()) * gain) as f64;
        }
        self.highpass.iter_mut().fold(sum, |y, s| s.process(y)) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::dsp::{MAX_TOTAL_RMS, TARGET_RMS};

    /// Predicted output RMS of these gains, all of it and the audible part.
    fn predicted_rms(gains: &[f32; BAND_COUNT], model: &BandModel) -> (f32, f32) {
        let rms = |variances: &[f32; BAND_COUNT]| {
            (0..BAND_COUNT)
                .map(|b| gains[b] * gains[b] * variances[b])
                .sum::<f32>()
                .sqrt()
        };
        (rms(&model.variances), rms(&model.audible_variances))
    }

    #[test]
    fn custom_eq_is_normalized_and_does_not_clip() {
        for sample_rate in [44_100.0, 48_000.0] {
            let model = BandModel::new(sample_rate);
            for preset in Preset::ALL {
                let gains = band_gains(&preset.band_db(), &model);
                let (total, audible) = predicted_rms(&gains, &model);
                // Audible level on target, unless the headroom ceiling holds it back.
                if total < MAX_TOTAL_RMS * 0.999 {
                    assert!(
                        (audible - TARGET_RMS).abs() < 1e-3 * TARGET_RMS,
                        "{preset:?} {audible}"
                    );
                } else {
                    assert!(
                        (total - MAX_TOTAL_RMS).abs() < 1e-3 * MAX_TOTAL_RMS,
                        "{preset:?}"
                    );
                    assert!(audible < TARGET_RMS, "{preset:?} {audible}");
                }

                // The generator really produces the predicted total level, and
                // the infrasound on top of the target doesn't push it to clip.
                let mut voice = BandVoice::new(sample_rate);
                let mut rng = XorShift32::new(1234);
                let n = 20 * sample_rate as usize;
                let (mut sum_sq, mut peak) = (0.0f64, 0.0f32);
                for i in 0..n {
                    let s = voice.next(&mut rng, &gains);
                    if i >= n / 10 {
                        sum_sq += (s as f64).powi(2); // skip the start-up transient
                        peak = peak.max(s.abs());
                    }
                }
                let rms = (sum_sq / (n - n / 10) as f64).sqrt() as f32;
                println!(
                    "{sample_rate} {:>6}: audible {audible:.3} predicted {total:.3} measured {rms:.3} peak {peak:.3}",
                    preset.label()
                );
                assert!((rms - total).abs() < 0.05 * total, "{preset:?} rms {rms}");
                assert!(peak <= 1.0, "{preset:?} peak {peak}");
            }
        }
    }

    /// Spectrum integration agrees with the impulse-response sum for the
    /// band filters, which is what the normalization relies on.
    #[test]
    fn integrated_power_matches_impulse_response() {
        let sample_rate = 48_000.0;
        let fs = sample_rate as f64;
        for band in 0..BAND_COUNT {
            let filter = BandFilter::new(band, sample_rate);
            let power = |f: f64| filter.power_response(f as f32, sample_rate) as f64;
            let integrated = integrate_power(power, 0.0, fs / 2.0, fs);
            let summed = filter.noise_gain();
            assert!(
                (integrated / summed - 1.0).abs() < 1e-3,
                "band {band}: integrated {integrated}, summed {summed}"
            );
        }
    }

    #[test]
    fn settings_pair_sounds_with_their_equalizer_approximation() {
        let custom = [4.0; BAND_COUNT];
        assert_eq!(Setting::new(Sound::Custom, custom).band_db, custom);
        let pink = Setting::new(Sound::Tone(-3.0), custom);
        assert_eq!(pink.band_db, slope_band_db(-3.0));
        assert_eq!(Setting::new(Sound::Grey, custom).band_db, GREY_DB);
        // Tones snap to the slider.
        assert_eq!(
            Setting::new(Sound::Tone(-3.4), custom).sound,
            Sound::Tone(-3.0)
        );
        assert_eq!(
            Setting::new(Sound::Tone(-9.0), custom).sound,
            Sound::Tone(MIN_SLOPE)
        );
        assert_eq!(Preset::Brown.sound(), Sound::Tone(-6.0));
        assert_eq!(Preset::Green.sound(), Sound::Green);
    }

    /// How far the summed spectrum at each band's center is from its slider,
    /// in dB, ignoring overall level (which normalization sets anyway).
    fn shape_error(band_db: &[f32; BAND_COUNT], model: &BandModel) -> [f32; BAND_COUNT] {
        let gains = band_gains(band_db, model);
        let error: [f32; BAND_COUNT] = std::array::from_fn(|i| {
            let level: f32 = (0..BAND_COUNT)
                .map(|j| model.overlap[i][j] * gains[j] * gains[j])
                .sum();
            10.0 * level.log10() - band_db[i]
        });
        let mean = error.iter().sum::<f32>() / BAND_COUNT as f32;
        error.map(|e| e - mean)
    }

    #[test]
    fn spectrum_matches_sliders_at_band_centres() {
        for sample_rate in [44_100.0, 48_000.0] {
            let model = BandModel::new(sample_rate);
            for preset in Preset::ALL {
                let error = shape_error(&preset.band_db(), &model);
                assert!(
                    error.iter().all(|e| e.abs() < 0.05),
                    "{sample_rate} {preset:?}: {error:?}"
                );
            }
        }
    }

    #[test]
    fn unreachable_eq_stays_finite_and_non_negative() {
        let model = BandModel::new(48_000.0);
        // Every other band maxed: the dips between can't get that low.
        let zigzag = std::array::from_fn(|i| if i % 2 == 0 { MAX_DB } else { MIN_DB });
        let gains = band_gains(&zigzag, &model);
        assert!(
            gains.iter().all(|g| g.is_finite() && *g >= 0.0),
            "{gains:?}"
        );
        assert!(gains.iter().any(|g| *g > 0.0));
        // A uniform offset changes nothing: normalization undoes it.
        let low = band_gains(&[MIN_DB; BAND_COUNT], &model);
        let flat = band_gains(&[0.0; BAND_COUNT], &model);
        assert!(low.iter().zip(&flat).all(|(a, b)| (a - b).abs() < 1e-5 * b));
    }

    /// The band filters have the Butterworth octave shape: 0 dB at the
    /// center, −3 dB at the octave edges, and −13.3 dB an octave away.
    #[test]
    fn bands_are_butterworth_octaves() {
        let sample_rate = 48_000.0;
        let db = |band: &BandFilter, f: f32| 10.0 * band.power_response(f, sample_rate).log10();
        for (i, &fc) in BAND_FREQS.iter().enumerate().take(BAND_COUNT - 1).skip(1) {
            let band = BandFilter::new(i, sample_rate);
            let edge = std::f32::consts::SQRT_2;
            assert!(db(&band, fc).abs() < 0.1, "band {i} center");
            assert!(
                (db(&band, fc / edge) + 3.01).abs() < 0.05,
                "band {i} low edge"
            );
            assert!(
                (db(&band, fc * edge) + 3.01).abs() < 0.05,
                "band {i} high edge"
            );
            // Analog Butterworth: 1 / (1 + x⁴) with x = (2 − ½)/(√2 − 1/√2).
            let octave_off =
                -10.0 * (1.0 + (1.5 / std::f32::consts::FRAC_1_SQRT_2).powi(4)).log10();
            // Above ~2 kHz the bilinear transform's warping visibly
            // reshapes the skirts (the edges stay exact: they're pre-warped).
            if fc <= 2000.0 {
                assert!(
                    (db(&band, fc / 2.0) - octave_off).abs() < 0.2,
                    "band {i} octave below"
                );
            }
        }
    }

    /// The lowest band is a low-pass: flat from DC up, −3 dB where the next
    /// band takes over, then 12 dB/octave down.
    #[test]
    fn lowest_band_is_a_low_pass() {
        let sample_rate = 48_000.0;
        let band = BandFilter::new(0, sample_rate);
        let db = |f: f32| 10.0 * band.power_response(f, sample_rate).log10();
        let corner = BAND_FREQS[0] * std::f32::consts::SQRT_2;
        for f in [0.5, 2.0, 5.0, 10.0] {
            assert!(db(f).abs() < 0.3, "{f} Hz: {} dB", db(f));
        }
        assert!((db(corner) + 3.01).abs() < 0.05);
        // 1 / (1 + 2⁴) an octave above the corner.
        assert!(
            (db(2.0 * corner) + 12.30).abs() < 0.1,
            "{}",
            db(2.0 * corner)
        );
    }

    /// With every slider level the bands' sum is flat from a few Hz up,
    /// since the lowest band reaches DC. (The infrasound high-pass after them
    /// then rolls off below 10 Hz, as for every sound.)
    #[test]
    fn white_reaches_down_to_dc() {
        let sample_rate = 48_000.0;
        let model = BandModel::new(sample_rate);
        let gains = band_gains(&Preset::White.band_db(), &model);
        let filters: [BandFilter; BAND_COUNT] =
            std::array::from_fn(|band| BandFilter::new(band, sample_rate));
        let level = |f: f32| -> f32 {
            let power: f32 = filters
                .iter()
                .zip(&gains)
                .map(|(b, g)| g * g * b.power_response(f, sample_rate))
                .sum();
            10.0 * power.log10()
        };
        let reference = level(1000.0);
        for f in [1.0, 4.0, 10.0, 22.0, 45.0, 90.0] {
            let off = level(f) - reference;
            assert!(off.abs() < 0.6, "{f} Hz: {off} dB");
        }
    }

    /// Checks `power_response` against the filter itself: a sine at a
    /// neighbouring band's center comes out scaled by the predicted amount.
    #[test]
    fn power_response_matches_filtered_sine() {
        let sample_rate = 48_000.0;
        for (band, freq) in [
            (0, 5.0),
            (0, 31.25),
            (1, 31.25),
            (3, 62.5),
            (6, 2000.0),
            (10, 8000.0),
        ] {
            let mut filter = BandFilter::new(band, sample_rate);
            let predicted = filter.power_response(freq, sample_rate);
            let n = 4 * sample_rate as usize;
            let mut out_sq = 0.0f64;
            for k in 0..n {
                let x = (std::f64::consts::TAU * freq as f64 * k as f64 / sample_rate as f64).sin();
                let y = filter.process(x as f32) as f64;
                if k >= n / 2 {
                    out_sq += y * y; // skip the start-up transient
                }
            }
            let measured = (out_sq / (n / 2) as f64 / 0.5) as f32; // sine power is ½
            assert!(
                (10.0 * (measured / predicted).log10()).abs() < 0.1,
                "band {band} at {freq} Hz: measured {measured}, predicted {predicted}"
            );
        }
    }

    #[test]
    fn pink_preset_steps_three_db_per_band() {
        let db = Preset::Pink.band_db();
        assert_eq!(db[REFERENCE_BAND], 0.0);
        assert!(db.windows(2).all(|w| (w[1] - w[0] + 3.0).abs() < 1e-6));
    }

    #[test]
    fn straight_line_presets_sit_on_the_tone_slider() {
        for preset in Preset::ALL {
            if let Some(slope) = preset.slope() {
                assert_eq!(Preset::from_slope(slope), Some(preset));
                assert!((MIN_SLOPE..=MAX_SLOPE).contains(&slope));
                assert_eq!(preset.band_db(), slope_band_db(slope));
            }
        }
    }

    #[test]
    fn nearest_slope_fits_lines_and_curves() {
        for preset in Preset::ALL {
            if let Some(slope) = preset.slope() {
                assert_eq!(nearest_slope(&preset.band_db()), slope, "{preset:?}");
            }
        }
        let mut bent = slope_band_db(-4.0);
        bent[2] = 0.0;
        assert_eq!(nearest_slope(&bent), -4.0);
        // Grey's bass-heavy curve reads as deep; Green's hump as roughly flat.
        assert!(nearest_slope(&Preset::Grey.band_db()) <= -3.0);
        assert!(nearest_slope(&Preset::Green.band_db()).abs() <= 2.0);
    }

    #[test]
    fn slopes_format_with_true_minus() {
        assert_eq!(format_slope(-4.0), "−4 dB/octave");
        assert_eq!(format_slope(0.0), "0 dB/octave");
        assert_eq!(format_slope(3.0), "+3 dB/octave");
    }

    #[test]
    fn presets_land_on_whole_slider_steps() {
        for preset in Preset::ALL {
            let db = preset.band_db();
            assert!(
                db.iter()
                    .all(|d| (MIN_DB..=MAX_DB).contains(d) && d.fract() == 0.0),
                "{preset:?}"
            );
        }
    }
}
