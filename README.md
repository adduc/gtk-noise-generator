# Noise Generator

A small GTK 4 desktop app, written in Rust, that plays continuous background
noise. Pick a noise color, or slide the tone between deep and bright; an
11-band equalizer is tucked away for shaping it further.

## Features

- **The classic noise colors**, each from its own dedicated generator that
  follows the color's ideal curve within ±0.4 dB from 20 Hz to 20 kHz:

  | Color  | Shape                                 | Sounds like                     |
  | ------ | ------------------------------------- | ------------------------------- |
  | White  | flat                                  | TV static, bright hiss          |
  | Pink   | −3 dB/octave                          | steady rain                     |
  | Brown  | −6 dB/octave                          | waterfall, strong wind, rumble  |
  | Blue   | +3 dB/octave                          | hissing spray                   |
  | Violet | +6 dB/octave                          | very high-pitched hiss          |
  | Grey   | inverse A-weighting                   | every band roughly equally loud |
  | Green  | band-pass on 500 Hz, two octaves wide | soft, mid-range wash            |

- **Tone slider** from deep to bright, in whole dB/octave steps. Brown,
  pink, white, blue and violet are points along it, and every step between
  them (like −4 dB/octave, between pink and brown) gets an exact generator
  too. For grey, green or a custom EQ it dims and sits at the nearest slope.
- **Custom equalizer** (collapsed by default): 11 octave bands from 16 Hz to
  16 kHz, ±36 dB each. It always shows the nearest settings to what's
  playing; moving a band switches to the equalizer's own engine, starting
  from there. The 16 Hz band is a low shelf: it sets everything below 22 Hz.
- **Down to the bottom of hearing:** every sound follows its curve down to
  about 12 Hz (−0.5 dB), then rolls off steeply below 10 Hz, where there's
  only rumble you'd feel rather than hear.
- **Your own presets:** save the current sound under a name, then load,
  rename or delete it from the **My Presets** menu.
- **Constant loudness:** changing the sound changes its tone, not its
  volume. Output is normalized, so switching doesn't jump in loudness. Only
  content you can hear (20 Hz and up) counts, so infrasound doesn't make
  bass-heavy sounds quieter.
- **Media keys and desktop integration** through
  [MPRIS](https://specifications.freedesktop.org/mpris-spec/latest/):
  Play/Pause works without the window focused, Next/Previous step through
  presets, and the app shows up in GNOME's and KDE's media controls with the
  current preset as the track title.
- **Remembers your settings:** the sound, volume, and whether the equalizer
  is open are restored the next time you start the app.
- **No clicks or pops:** volume, play/pause and EQ changes fade in over
  about 20 ms, and switching sounds crossfades over about 40 ms.

## Requirements

- Rust 1.92 or newer (required by the gtk4 bindings)
- GTK 4.12 or newer, with its development headers
- ALSA development headers, used by [`cpal`](https://crates.io/crates/cpal)
  for audio output. PipeWire and PulseAudio systems work through their ALSA
  compatibility layer.

Fedora:

```sh
sudo dnf install gtk4-devel alsa-lib-devel
```

Debian / Ubuntu:

```sh
sudo apt install libgtk-4-dev libasound2-dev
```

## Building and running

```sh
make        # build a release binary
make run    # build and run it
```

Launching the app while it's already running brings the existing window to
the front instead of opening a second one.

### Installing

To get the app in your launcher with its icon, install the binary, the
desktop entry and the icons into `~/.local`:

```sh
make
make install
```

`make uninstall` removes them again. For a system-wide install, set
`PREFIX`, and build first so cargo doesn't run as root:

```sh
make
sudo make install PREFIX=/usr/local
```

`DESTDIR` is supported for staged installs when packaging.

### Fedora RPM

Each [release](https://github.com/adduc/noise-generator-gtk/releases) has an RPM
for Fedora 44 (x86_64). Download it and install it with dnf:

```sh
sudo dnf install ./noise-generator-*.fc44.x86_64.rpm
```

To build the RPMs yourself, install the packaging tools and run `make rpm`.
The source tarball comes from `git archive`, so only committed changes are
included. The RPMs land in `target/rpmbuild/`.

```sh
sudo dnf install rpm-build cargo-rpm-macros desktop-file-utils appstream
make rpm
```

The icon shows the ten equalizer bands, colored brown, pink, white, blue and
violet from low to high frequency.

## Usage

1. Pick a noise color, or drag the equalizer sliders to shape your own sound.
2. Set **Volume** and press **Play**.
3. To keep a sound you like, open **My Presets**, type a name and press
   **Save** (or Enter). Saving under an existing name shows **Overwrite**.
   In the list, click a preset to load it, the pencil to rename it, or the
   trash can to delete it.

The band levels are relative to each other. Pulling every slider down equally
doesn't make the sound quieter; use **Volume** for that.

### Media keys

| Key / MPRIS action | Effect                                        |
| ------------------ | --------------------------------------------- |
| Play/Pause         | Toggle playback                               |
| Stop               | Pause                                         |
| Next / Previous    | Cycle built-in presets, then your saved ones  |

The app registers on the session bus as `org.mpris.MediaPlayer2.NoiseGenerator`,
so any MPRIS client works too, for example:

```sh
playerctl --player=NoiseGenerator play-pause
```

## Configuration files

Both files live in `$XDG_CONFIG_HOME/noise-generator/` (usually
`~/.config/noise-generator/`), are plain INI, and can be edited by hand
while the app is closed.

- **`settings.ini`**: the sound, volume and window state (including whether
  the equalizer is open), saved when the window closes. Play state isn't
  saved, so the app always starts silent.
- **`presets.ini`**: your saved presets, one `[section]` per preset. A
  preset is a tone, a color curve, or custom EQ levels:

  ```ini
  [Deep pink]
  sound=tone
  tone=-4

  [Rainy night]
  sound=custom
  band_16=9
  band_31=6
  ...
  band_16k=-12
  ```

  `sound` is `tone`, `grey`, `green` or `custom`. Without one, a section's
  band levels are loaded as a custom EQ.

Missing or invalid values fall back to their defaults, and out-of-range
levels are clamped. If `presets.ini` can't be read at all, it's moved to
`presets.ini.bak` instead of being overwritten.

## How it works

### The colors

Each color has a **dedicated generator**: white noise through one filter
designed to follow that color's ideal curve.

- **Slopes** (white, pink, brown, blue, violet, and every tone-slider step):
  a network of real poles and zeros, alternating and evenly spaced in log
  frequency, two pairs per octave from 1 Hz up. Each pole turns the response
  down 6 dB/octave and each zero turns it back up, so placing every zero
  |slope|/6 of the way to the next pole averages out to exactly that many
  dB/octave, with only a few hundredths of a dB of ripple.
- **Grey**: inverse A-weighting, built from A-weighting's own poles and
  zeros swapped. Below 25 Hz it levels off through a 4th-order Butterworth
  knee instead of climbing on (inverse A-weighting wants +57 dB at 16 Hz),
  which keeps it within 0.7 dB of the curve at 31 Hz without pouring
  everything into infrasound.
- **Green**: a resonant band-pass centred on 500 Hz, two octaves wide at
  −3 dB, falling 6 dB/octave beyond.

The filters are digitized with the matched-Z transform, which is exact at
low frequencies but bends the top octave: brown made this way is +2.6 dB
over a true 1/f² curve at 20 kHz (it's the familiar "integrated white noise").
A single first-order section, fitted per color when the stream opens,
corrects that, so every color stays within ±0.4 dB of its curve from 20 Hz
to 20 kHz at 44.1 and 48 kHz.

Every sound, the custom EQ included, ends with a 4th-order Butterworth
high-pass at 9.2 Hz: −0.5 dB at 12 Hz, about the lowest anyone can hear,
and −21 dB at 5 Hz. Below that is only rumble that uses up headroom.

Switching sounds warms the new generator up for ~85 ms (run all at once,
silently) and then crossfades to it over ~40 ms. The two generators are
uncorrelated, so an equal-power fade (sin/cos) keeps the level steady.

### The custom equalizer

Each octave band has its **own independent white-noise source**, passed
through a band-pass filter and scaled by that band's gain. The filters are
4th-order Butterworth band-passes, each one octave wide: flat across the
band, −3 dB at its edges (where it hands over to its neighbour, so the two
sum to full power), and falling 12 dB/octave outside it. Each is two biquad
sections, designed from the analog prototype and digitized with the
bilinear transform, with the band edges pre-warped so they land exactly.
The lowest band is the exception: a 2nd-order Butterworth low-pass cornered
at 22 Hz, a low shelf that carries the slider's level on down. Because the
band signals are uncorrelated, their powers add without interfering with
each other.

Neighbouring filters still overlap a little: a band is 13 dB down one octave
away, so steep EQ shapes would come out slightly flattened. The app solves a
small linear system for band powers such that the **summed** spectrum at
every band's center frequency lands exactly on its slider. The filter
skirts set the steepest sustained slope the equalizer can make,
12 dB/octave; a shape steeper than that (say, one slider far below both its
neighbours) can't be matched, and the bands its neighbours already
overshoot are left silent.

### Loudness

Normalization is calculated rather than measured from the output: each
generator's power response is integrated once when the audio stream opens,
so the app can predict the output level of any sound and scale it to a
fixed target. Only the part at or above 20 Hz counts toward that target.
Infrasound still takes up headroom, though, so the total level is capped as
well: brown, with over half its power below 20 Hz, sits about 2 dB under
the target rather than clipping at full volume.

The GTK thread and the real-time audio thread share state only through
atomics. Everything the audio thread switches between is designed before
the stream starts, so the callback never waits on a lock or allocates.

## Project layout

| File                   | Purpose                                                  |
| ---------------------- | -------------------------------------------------------- |
| `src/main.rs`          | Window layout and the My Presets popover                  |
| `src/player.rs`        | Shared playback state (play/pause, volume, tone, preset) |
| `src/audio.rs`         | `cpal` output stream, switching and crossfading sounds   |
| `src/color.rs`         | Dedicated generators for the colors and tone slopes      |
| `src/dsp.rs`           | Filter sections, infrasound high-pass, normalization     |
| `src/noise.rs`         | Sounds, built-in presets, the custom equalizer engine    |
| `src/settings.rs`      | Loading and saving `settings.ini`                        |
| `src/user_presets.rs`  | Saving, loading, renaming and deleting presets           |
| `src/mpris.rs`         | MPRIS D-Bus interface                                     |
| `data/`                | Desktop entry, AppStream metainfo and app icons          |
| `packaging/`           | RPM spec file and release scripts                        |

## Tests

```sh
make test
```

The tests check, at 44.1 and 48 kHz, that every color follows its ideal
curve within ±0.4 dB from 20 Hz to 20 kHz, that every sound produces the
target loudness without clipping, and that switching sounds crossfades with
no gap or burst. They also check that settings and presets save and load
correctly, including invalid values, corrupt files and rename conflicts.

## Releasing

1. Bump the version in `Cargo.toml` (then run `cargo check` to update
   `Cargo.lock`), in `Version:` and `%changelog` in
   `packaging/noise-generator.spec`, and add a `<release>` at the top of
   `data/us.jlong.NoiseGenerator.metainfo.xml`.
   `packaging/check-version.sh` confirms they agree, and CI runs it too.
2. Merge, then tag and push:

   ```sh
   git tag v1.2.0
   git push origin v1.2.0
   ```

The Release workflow builds the RPMs in a Fedora 44 container and attaches
the binary and source RPMs to a GitHub release for the tag.

## License

Copyright (C) 2026 John Long

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version.

This program is distributed in the hope that it will be useful, but WITHOUT
ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS
FOR A PARTICULAR PURPOSE. See the [GNU General Public License](LICENSE) for
more details.

The dependencies keep their own licenses: the Rust crates are MIT and/or
Apache-2.0, and the GTK and ALSA system libraries are LGPL-2.1-or-later. All
are compatible with GPL-3.0.
