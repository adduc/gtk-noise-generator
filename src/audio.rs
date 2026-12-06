// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 John Long

//! Audio output. The GTK thread and the real-time audio thread share state
//! only through atomics, so the audio callback never blocks on a lock.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::color::{self, ColorFilter, SoundBank};
use crate::dsp::XorShift32;
use crate::noise::{self, BAND_COUNT, BandModel, BandVoice, Setting, Sound};

/// Controls shared between the UI and the audio callback.
pub struct Controls {
    /// Which generator plays, as encoded by [`encode_sound`].
    sound: AtomicU32,
    /// Per-band EQ levels in dB, for the custom EQ. f32s are stored as raw
    /// bits, since there is no AtomicF32.
    band_db: [AtomicU32; BAND_COUNT],
    volume: AtomicU32,
    playing: AtomicBool,
}

impl Controls {
    /// Starts paused, with the given sound and volume.
    pub fn new(setting: &Setting, volume: f32) -> Arc<Self> {
        Arc::new(Self {
            sound: AtomicU32::new(encode_sound(setting.sound)),
            band_db: setting.band_db.map(|db| AtomicU32::new(db.to_bits())),
            volume: AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()),
            playing: AtomicBool::new(false),
        })
    }

    pub fn set_sound(&self, sound: Sound) {
        self.sound.store(encode_sound(sound), Ordering::Relaxed);
    }

    pub fn set_band_db(&self, band: usize, db: f32) {
        self.band_db[band].store(db.to_bits(), Ordering::Relaxed);
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Relaxed);
    }

    fn sound(&self) -> Sound {
        decode_sound(self.sound.load(Ordering::Relaxed))
    }

    fn band_db(&self) -> [f32; BAND_COUNT] {
        self.band_db
            .each_ref()
            .map(|db| f32::from_bits(db.load(Ordering::Relaxed)))
    }

    fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(Ordering::Relaxed))
    }

    fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }
}

const GREY_CODE: u32 = 1000;
const GREEN_CODE: u32 = 1001;
const CUSTOM_CODE: u32 = 1002;

/// A sound as one integer: tones by their slider position, the rest by code.
fn encode_sound(sound: Sound) -> u32 {
    match sound {
        Sound::Tone(slope) => color::slope_index(slope) as u32,
        Sound::Grey => GREY_CODE,
        Sound::Green => GREEN_CODE,
        Sound::Custom => CUSTOM_CODE,
    }
}

fn decode_sound(code: u32) -> Sound {
    match code {
        GREY_CODE => Sound::Grey,
        GREEN_CODE => Sound::Green,
        CUSTOM_CODE => Sound::Custom,
        index => Sound::Tone(color::slope_at(index as usize)),
    }
}

/// Opens the default output device and starts a stream that renders noise
/// according to `controls`. The stream plays until it is dropped; "pause"
/// is handled by fading the gain to zero rather than stopping the device.
pub fn start(controls: Arc<Controls>) -> Result<Stream, Box<dyn Error>> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("no audio output device found")?;
    let supported = device.default_output_config()?;
    let format = supported.sample_format();
    let config: StreamConfig = supported.into();

    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, config, controls),
        SampleFormat::F64 => build::<f64>(&device, config, controls),
        SampleFormat::I16 => build::<i16>(&device, config, controls),
        SampleFormat::I32 => build::<i32>(&device, config, controls),
        SampleFormat::U16 => build::<u16>(&device, config, controls),
        other => return Err(format!("unsupported sample format: {other}").into()),
    }?;
    stream.play()?;
    Ok(stream)
}

/// One generator running on one channel.
#[derive(Clone, Copy)]
enum Voice {
    Color(ColorFilter),
    Bands(BandVoice),
}

impl Voice {
    fn next(&mut self, rng: &mut XorShift32, band_gains: &[f32; BAND_COUNT]) -> f32 {
        match self {
            Voice::Color(filter) => filter.process(rng.next_f32()),
            Voice::Bands(bands) => bands.next(rng, band_gains),
        }
    }
}

/// Everything one output channel needs: its own random source (so left and
/// right are uncorrelated, which sounds wide rather than centred), the voice
/// playing, and the one fading out after a change.
struct Channel {
    rng: XorShift32,
    voice: Voice,
    fading: Voice,
}

/// The audio thread's state: every generator it can switch to, the voice
/// each channel is playing, and the gains it smooths toward the controls.
/// Kept apart from the device so tests can render it offline.
struct Engine {
    controls: Arc<Controls>,
    bank: SoundBank,
    fresh_bands: BandVoice,
    band_model: BandModel,
    channels: Vec<Channel>,
    /// One-pole smoothing coefficient (~20 ms) for gains, so slider moves
    /// and play/pause don't click or "zipper".
    smoothing: f32,
    master: f32,
    band_db: [f32; BAND_COUNT],
    band_targets: [f32; BAND_COUNT],
    band_gains: [f32; BAND_COUNT],
    sound: Sound,
    /// Samples a new voice runs, all at once, before it's heard, so its
    /// filters have settled (~85 ms). Without it, deep sounds swell in.
    warmup: usize,
    /// Crossfade length when switching sounds (~40 ms), and how much is left.
    fade_length: usize,
    fade_left: usize,
}

impl Engine {
    /// Designs every generator for `sample_rate`: too slow for the audio
    /// thread, so this runs before the stream starts.
    fn new(controls: Arc<Controls>, sample_rate: f32, channels: usize) -> Self {
        let band_model = BandModel::new(sample_rate);
        let band_db = controls.band_db();
        let band_targets = noise::band_gains(&band_db, &band_model);
        let mut engine = Self {
            bank: SoundBank::new(sample_rate),
            fresh_bands: BandVoice::new(sample_rate),
            band_model,
            channels: Vec::with_capacity(channels),
            smoothing: 1.0 - (-1.0 / (0.02 * sample_rate)).exp(),
            master: 0.0,
            band_db,
            band_targets,
            band_gains: band_targets,
            sound: controls.sound(),
            warmup: (0.085 * sample_rate) as usize,
            fade_length: (0.04 * sample_rate) as usize,
            fade_left: 0,
            controls,
        };
        for ch in 0..channels {
            // Different seeds: uncorrelated left/right noise sounds wide and
            // enveloping instead of sitting in the middle.
            let mut rng = XorShift32::new(0x9E37_79B9u32.wrapping_mul(ch as u32 + 1));
            let voice = engine.start_voice(&mut rng);
            engine.channels.push(Channel {
                rng,
                voice,
                fading: voice,
            });
        }
        engine
    }

    /// Builds the voice for the current sound, already warmed up.
    fn start_voice(&self, rng: &mut XorShift32) -> Voice {
        let mut voice = match self.sound.curve() {
            Some(curve) => Voice::Color(self.bank.filter(curve)),
            None => Voice::Bands(self.fresh_bands),
        };
        for _ in 0..self.warmup {
            voice.next(rng, &self.band_gains);
        }
        voice
    }

    /// Fills interleaved `out` (one value per channel per frame) in [-1, 1].
    fn render(&mut self, out: &mut [f32]) {
        // Recompute band gains only when a slider actually moved.
        let wanted_db = self.controls.band_db();
        if wanted_db != self.band_db {
            self.band_db = wanted_db;
            self.band_targets = noise::band_gains(&self.band_db, &self.band_model);
        }
        // Start a switch only once the last one has finished, so a quick run
        // of changes (dragging the tone slider) never cuts a fade short.
        let wanted = self.controls.sound();
        if wanted != self.sound && self.fade_left == 0 {
            self.sound = wanted;
            if wanted == Sound::Custom {
                self.band_gains = self.band_targets;
            }
            for ch in 0..self.channels.len() {
                let mut rng = self.channels[ch].rng;
                let voice = self.start_voice(&mut rng);
                let channel = &mut self.channels[ch];
                channel.rng = rng;
                channel.fading = std::mem::replace(&mut channel.voice, voice);
            }
            self.fade_left = self.fade_length;
        }

        let volume = self.controls.volume();
        // Squared for a more natural-feeling volume slider.
        let master_target = if self.controls.playing() {
            volume * volume
        } else {
            0.0
        };

        for frame in out.chunks_mut(self.channels.len()) {
            self.master += (master_target - self.master) * self.smoothing;
            for (gain, target) in self.band_gains.iter_mut().zip(&self.band_targets) {
                *gain += (target - *gain) * self.smoothing;
            }
            // Equal-power crossfade: the voices are uncorrelated, so their
            // powers add, and cos² + sin² keeps the level steady.
            let (fade_in, fade_out) = if self.fade_left > 0 {
                let t = 1.0 - self.fade_left as f32 / self.fade_length as f32;
                self.fade_left -= 1;
                (t * std::f32::consts::FRAC_PI_2).sin_cos()
            } else {
                (1.0, 0.0)
            };
            for (sample, channel) in frame.iter_mut().zip(self.channels.iter_mut()) {
                let mut value = channel.voice.next(&mut channel.rng, &self.band_gains) * fade_in;
                if fade_out > 0.0 {
                    value += channel.fading.next(&mut channel.rng, &self.band_gains) * fade_out;
                }
                *sample = (value * self.master).clamp(-1.0, 1.0);
            }
        }
    }
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    controls: Arc<Controls>,
) -> Result<Stream, Box<dyn Error>>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let mut engine = Engine::new(controls, config.sample_rate as f32, channels);
    // Rendered as f32 first, then converted to the device's format. Sized
    // generously up front so the callback never needs to allocate.
    let mut buffer = vec![0.0f32; 16_384 * channels];
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            for chunk in data.chunks_mut(buffer.len()) {
                let rendered = &mut buffer[..chunk.len()];
                engine.render(rendered);
                for (out, value) in chunk.iter_mut().zip(rendered.iter()) {
                    *out = T::from_sample(*value);
                }
            }
        },
        |err| eprintln!("audio stream error: {err}"),
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Switching sounds while playing crossfades smoothly: no gap, no burst.
    /// Deep sounds swing a lot within short blocks (brown's power sits around
    /// 10–20 Hz), so block power is averaged over many switches, aligned to
    /// the moment of each one.
    #[test]
    fn switching_sounds_crossfades_without_a_gap_or_burst() {
        let sample_rate = 48_000.0;
        let channels = 2;
        let block = 960; // 20 ms
        let blocks = 15;
        let controls = Controls::new(&Setting::new(Sound::Tone(0.0), [0.0; BAND_COUNT]), 1.0);
        controls.set_playing(true);
        let mut engine = Engine::new(controls.clone(), sample_rate, channels);
        // Callback-sized pieces, as the device would ask for them.
        let mut render = |frames: usize| {
            let mut out = vec![0.0f32; frames * channels];
            out.chunks_mut(1024).for_each(|chunk| engine.render(chunk));
            out
        };
        render(sample_rate as usize / 2); // past the master fade-in

        for (from, to) in [
            (Sound::Tone(0.0), Sound::Tone(-6.0)),
            (Sound::Grey, Sound::Custom),
            (Sound::Custom, Sound::Green),
        ] {
            let trials = 60;
            let mut power = vec![0.0f64; blocks];
            for _ in 0..trials {
                controls.set_sound(from);
                render(block * blocks);
                controls.set_sound(to);
                let out = render(block * blocks);
                for (b, chunk) in out.chunks(block * channels).enumerate() {
                    power[b] += chunk.iter().map(|s| (*s as f64).powi(2)).sum::<f64>()
                        / (chunk.len() * trials) as f64;
                }
            }
            // Before and after levels, measured the same way.
            let mut level = |sound: Sound| {
                controls.set_sound(sound);
                render(block * blocks);
                let out = render(sample_rate as usize * 4);
                out.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / out.len() as f64
            };
            let (start, end) = (level(from), level(to));
            let (low, high) = (start.min(end) * 0.75, start.max(end) * 1.25);
            for (b, p) in power.iter().enumerate() {
                assert!(
                    (low..=high).contains(p),
                    "{from:?} → {to:?}: block {b} power {p:.5}, between {start:.5} and {end:.5}"
                );
            }
        }
    }

    #[test]
    fn sounds_round_trip_through_their_codes() {
        let mut sounds = vec![Sound::Grey, Sound::Green, Sound::Custom];
        sounds.extend((0..color::SLOPE_COUNT).map(|i| Sound::Tone(color::slope_at(i))));
        for sound in sounds {
            assert_eq!(decode_sound(encode_sound(sound)), sound);
        }
    }
}
