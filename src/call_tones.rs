//! The tones a call makes on this side: the outgoing ringback heard while the peer's phone rings,
//! the incoming ringtone while a call waits, and brief connected/ended cues.
//!
//! - The outgoing ringback is a warm, soft dual-pulse VoIP tone (inspired by WhatsApp's rounded
//!   double-pulse calling tone) rather than a harsh monotone landline buzz.
//! - The incoming ringtone is a bright wooden marimba and bell melody in G major, repeating every
//!   [`RINGTONE_CYCLE`].
//! - Brief non-looping cues mark when a call connects or ends.
//! - Optional user audio files placed in `<config>/sounds/` (`ringtone`, `ringback`, `connected`,
//!   `ended` with `.wav`, `.mp3`, `.ogg`, or `.m4a` extension) override the built-in tones without
//!   rebuilding.
//!
//! One cycle of each looping tone is rendered once into a buffer and repeated by rodio on the
//! default output, on a thread of its own, so opening the device never waits on the interface
//! thread. Each tone fades in and out cleanly so neither end clicks. Tests and demos never open a
//! device: [`Tones`] only keeps track of what would play.

use std::f32::consts::TAU;
use std::num::NonZero;
use std::path::PathBuf;
use std::time::Duration;

use rodio::Source as _;
use rodio::buffer::SamplesBuffer;

/// The rate the built-in tones are rendered at.
const RATE: u32 = 48_000;
/// Total length of one outgoing ringback cycle (two soft pulses followed by calm rest).
const RINGBACK_CYCLE_SECS: f32 = 3.2;
/// How loud the outgoing ringback is: warm and clear without overwhelming voice audio.
const RINGBACK_LEVEL: f32 = 0.21;
/// How long one ring of the incoming ringtone takes, rest included.
pub const RINGTONE_CYCLE: Duration = Duration::from_secs(3);
/// Incoming call marimba notes: `(start_sec, frequency_hz, velocity)` in warm G major.
const RINGTONE_NOTES: [(f32, f32, f32); 11] = [
    (0.02, 392.00, 0.72), // G4
    (0.17, 587.33, 0.90), // D5
    (0.32, 783.99, 1.00), // G5
    (0.49, 987.77, 0.96), // B5
    (0.67, 783.99, 0.80), // G5
    (0.84, 587.33, 0.84), // D5
    (1.14, 659.25, 0.82), // E5
    (1.29, 783.99, 0.92), // G5
    (1.44, 987.77, 1.00), // B5
    (1.62, 880.00, 0.88), // A5
    (1.80, 783.99, 0.86), // G5
];
/// How long each marimba note may ring before fading out, in seconds.
const NOTE_LENGTH: f32 = 0.42;
const RINGTONE_LEVEL: f32 = 0.28;
/// The fade at either end of a tone, which keeps it from clicking.
const EDGE: f32 = 0.02;
/// How long a stopped tone takes to fade out.
const FADE_OUT: Duration = Duration::from_millis(60);
/// How often a playing tone looks at its output's health.
const WATCH: Duration = Duration::from_millis(100);
/// How long a tone whose output failed waits before opening it again,
/// doubling up to the longest with each failure.
const RETRY: Duration = Duration::from_secs(1);
const RETRY_LONGEST: Duration = Duration::from_secs(30);
/// Maximum decoded samples loaded from a custom override file (30 s of 48 kHz stereo).
const MAX_CUSTOM_SAMPLES: usize = 48_000 * 2 * 30;

/// A looping tone a call plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Our call is ringing at the other end.
    Ringback,
    /// Someone is calling us.
    Ringtone,
}

/// A short one-shot call state cue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    /// The call just connected.
    Connected,
    /// The call just ended or was hung up.
    Ended,
}

/// The call tone playing now, if any. At most one plays at a time.
pub struct Tones {
    /// Whether a tone really reaches the speakers. Off in tests and demos.
    audible: bool,
    current: Option<Tone>,
    playing: Option<Playing>,
}

impl Default for Tones {
    /// Silent: what tests and demos get.
    fn default() -> Self {
        Self::new(false)
    }
}

impl Tones {
    /// `audible` is ignored in tests, which never open a sound device.
    pub fn new(audible: bool) -> Self {
        Self {
            audible: audible && !cfg!(test),
            current: None,
            playing: None,
        }
    }

    /// The tone that is playing, or would be in a silent run.
    pub fn current(&self) -> Option<Tone> {
        self.current
    }

    /// Plays `tone`, or stops when `None`. Asking for the tone that is already playing leaves it
    /// alone, so this can be called every frame.
    pub fn set(&mut self, tone: Option<Tone>) {
        if self.current == tone {
            return;
        }
        // Dropping the old handle fades it out on its own thread.
        self.playing = None;
        self.current = tone;
        if let Some(tone) = tone
            && self.audible
        {
            self.playing = Playing::start(tone);
        }
    }

    /// Plays a brief one-shot call state cue without blocking the UI thread.
    pub fn play_cue(&self, cue: Cue) {
        if !self.audible {
            return;
        }
        let stem = match cue {
            Cue::Connected => "connected",
            Cue::Ended => "ended",
        };
        let spawned = std::thread::Builder::new()
            .name("call-cue".into())
            .spawn(move || {
                let device = match crate::audio::open_output(None) {
                    Ok(device) => device,
                    Err(error) => {
                        log::debug!("call cue not played: {error}");
                        return;
                    }
                };
                let player = rodio::Player::connect_new(device.mixer());
                let buffer = match load_custom_samples(stem) {
                    Some((channels, rate, samples)) => SamplesBuffer::new(channels, rate, samples),
                    None => SamplesBuffer::new(
                        NonZero::<u16>::MIN,
                        NonZero::new(RATE).expect("48 kHz is not zero"),
                        cue_samples(cue),
                    ),
                };
                player.append(buffer);
                while !player.empty() {
                    if device.failed() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
            });
        if let Err(error) = spawned {
            log::debug!("no thread for a call cue: {error}");
        }
    }
}

/// A tone playing on its own thread; dropping it stops the tone.
struct Playing {
    _stop: std::sync::mpsc::Sender<()>,
}

impl Playing {
    fn start(tone: Tone) -> Option<Self> {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let stem = match tone {
            Tone::Ringback => "ringback",
            Tone::Ringtone => "ringtone",
        };
        let spawned = std::thread::Builder::new()
            .name("call-tone".into())
            .spawn(move || {
                let mut retry = RETRY;
                let custom = load_custom_samples(stem);
                loop {
                    let device = match crate::audio::open_output(None) {
                        Ok(device) => device,
                        Err(error) => {
                            log::debug!("call tone not played: {error}");
                            return;
                        }
                    };
                    let player = rodio::Player::connect_new(device.mixer());
                    let buffer = match &custom {
                        Some((channels, rate, samples)) => {
                            SamplesBuffer::new(*channels, *rate, samples.clone())
                        }
                        None => SamplesBuffer::new(
                            NonZero::<u16>::MIN,
                            NonZero::new(RATE).expect("48 kHz is not zero"),
                            cycle(tone),
                        ),
                    };
                    player.append(buffer.repeat_infinite());
                    // Runs until the handle is dropped, which closes the channel, or until the
                    // output keeps failing (#507): then the device is let go, and opened again
                    // after a wait that doubles each time.
                    if !wait_for_stop(&stopped, || device.failed(), WATCH) {
                        drop(player);
                        drop(device);
                        if !matches!(
                            stopped.recv_timeout(retry),
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        ) {
                            return;
                        }
                        retry = (retry * 2).min(RETRY_LONGEST);
                        continue;
                    }
                    const STEPS: u32 = 6;
                    for step in (0..STEPS).rev() {
                        player.set_volume(step as f32 / STEPS as f32);
                        std::thread::sleep(FADE_OUT / STEPS);
                    }
                    player.stop();
                    return;
                }
            });
        match spawned {
            Ok(_) => Some(Self { _stop: stop }),
            Err(error) => {
                log::debug!("no thread for a call tone: {error}");
                None
            }
        }
    }
}

/// Looks for an optional custom audio override under `<config>/sounds/<stem>.<ext>`.
fn find_custom_sound(stem: &str) -> Option<PathBuf> {
    let dir = crate::paths::AppDirs::discover().config.join("sounds");
    for ext in ["wav", "mp3", "ogg", "m4a"] {
        let candidate = dir.join(format!("{stem}.{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn load_custom_samples(stem: &str) -> Option<(NonZero<u16>, NonZero<u32>, Vec<f32>)> {
    let path = find_custom_sound(stem)?;
    let file = std::fs::File::open(&path).ok()?;
    let decoder = rodio::Decoder::try_from(file).ok()?;
    let channels = decoder.channels();
    let rate = decoder.sample_rate();
    let samples: Vec<f32> = decoder.take(MAX_CUSTOM_SAMPLES).collect();
    if samples.is_empty() {
        return None;
    }
    Some((channels, rate, samples))
}

/// Waits until the tone's handle is dropped, which returns true, or until
/// `failed`, looked at every `every`, which returns false.
fn wait_for_stop(
    stopped: &std::sync::mpsc::Receiver<()>,
    failed: impl Fn() -> bool,
    every: Duration,
) -> bool {
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        match stopped.recv_timeout(every) {
            Err(RecvTimeoutError::Timeout) if failed() => return false,
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return true,
        }
    }
}

/// One cycle of `tone`, mono at 48 kHz, ready to repeat.
pub fn cycle(tone: Tone) -> Vec<f32> {
    match tone {
        Tone::Ringback => ringback(),
        Tone::Ringtone => ringtone(),
    }
}

/// One-shot samples for a call state cue, mono at 48 kHz.
pub fn cue_samples(cue: Cue) -> Vec<f32> {
    match cue {
        Cue::Connected => render_marimba(
            &[(0.006, 659.25, 0.82), (0.086, 987.77, 1.00)],
            0.38,
            0.24,
            0.28,
        ),
        Cue::Ended => render_marimba(
            &[(0.006, 659.25, 0.85), (0.096, 493.88, 0.92)],
            0.40,
            0.22,
            0.28,
        ),
    }
}

/// Warm dual-pulse VoIP ringback tone (3.2 s cycle).
fn ringback() -> Vec<f32> {
    let rate = RATE as f32;
    let total = (RINGBACK_CYCLE_SECS * rate) as usize;
    let mut samples = vec![0.0f32; total];
    let pulses = [(0.02f32, 0.36f32), (0.48f32, 0.46f32)];
    for (start, dur) in pulses {
        let first = (start * rate) as usize;
        let len = (dur * rate) as usize;
        for (offset, sample) in samples[first..(first + len).min(total)]
            .iter_mut()
            .enumerate()
        {
            let t = offset as f32 / rate;
            let env = pulse_envelope(t, dur, 0.055, 0.11);
            let swell = 0.94 + 0.06 * (TAU * 4.5 * t).sin();
            // Warm A-major-ish rounded VoIP chordal blend (no harsh landline buzz).
            let tone = (TAU * 440.0 * t).sin()
                + 0.32 * (TAU * 329.63 * t).sin()
                + 0.14 * (TAU * 554.37 * t).sin()
                + 0.06 * (TAU * 880.0 * t).sin();
            *sample += RINGBACK_LEVEL * env * swell * (tone / 1.52);
        }
    }
    samples
}

/// Bright wooden marimba and soft bell incoming call melody (3.0 s cycle).
fn ringtone() -> Vec<f32> {
    render_marimba(
        &RINGTONE_NOTES,
        RINGTONE_CYCLE.as_secs_f32(),
        RINGTONE_LEVEL,
        NOTE_LENGTH,
    )
}

fn render_marimba(notes: &[(f32, f32, f32)], total_secs: f32, level: f32, note_len: f32) -> Vec<f32> {
    let rate = RATE as f32;
    let total = (total_secs * rate) as usize;
    let mut dry = vec![0.0f32; total];
    for &(start, frequency, vel) in notes {
        let first = (start * rate) as usize;
        let len = (note_len * rate) as usize;
        let mut phase = 0.0f32;
        for (offset, sample) in dry[first..(first + len).min(total)].iter_mut().enumerate() {
            let t = offset as f32 / rate;
            // Subtle upward pitch scoop on onset gives the organic mallet-pop feel.
            let inst_freq = frequency * (1.0 - 0.020 * (-t / 0.007).exp());
            phase += TAU * inst_freq / rate;
            let attack = if t < 0.006 {
                0.5 - 0.5 * (std::f32::consts::PI * (t / 0.006)).cos()
            } else {
                1.0
            };
            let tone = (-t / 0.145).exp() * phase.sin()
                + 0.18 * (-t / 0.068).exp() * (2.0 * phase).sin()
                + 0.10 * (-t / 0.026).exp() * (4.0 * phase).sin();
            *sample += vel * attack * edge(t, note_len) * (tone / 1.28);
        }
    }

    // Light low-passed early room reflections for natural studio warmth.
    let mut out = dry.clone();
    for (delay_ms, gain) in [(24.0f32, 0.14f32), (52.0, 0.07), (84.0, 0.03)] {
        let delay = ((delay_ms / 1000.0) * rate) as usize;
        let mut lp = 0.0f32;
        for index in delay..total {
            lp += 0.30 * (dry[index - delay] - lp);
            out[index] += gain * lp;
        }
    }

    // Smooth fade on the tail so the buffer always ends cleanly at silence.
    let tail = (EDGE * rate) as usize;
    let tail_start = total.saturating_sub(tail);
    for (offset, sample) in out[tail_start..].iter_mut().enumerate() {
        let rem = (total - 1 - (tail_start + offset)) as f32 / tail.max(1) as f32;
        *sample *= 0.5 - 0.5 * (std::f32::consts::PI * rem).cos();
    }

    let peak = out.iter().fold(0.0f32, |acc, s| acc.max(s.abs()));
    if peak > 0.0 {
        let scale = level / peak;
        for sample in &mut out {
            *sample *= scale;
        }
    }
    out
}

fn pulse_envelope(t: f32, length: f32, rise: f32, fall: f32) -> f32 {
    let up = 0.5 - 0.5 * (std::f32::consts::PI * (t / rise).clamp(0.0, 1.0)).cos();
    let down = 0.5 - 0.5 * (std::f32::consts::PI * ((length - t) / fall).clamp(0.0, 1.0)).cos();
    up * down
}

/// A raised-cosine fade over [`EDGE`] at both ends of a span of `length` seconds.
fn edge(t: f32, length: f32) -> f32 {
    let ramp = |x: f32| 0.5 - 0.5 * (std::f32::consts::PI * (x / EDGE).clamp(0.0, 1.0)).cos();
    ramp(t) * ramp(length - t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ringback_pulses_twice_then_rests() {
        let samples = cycle(Tone::Ringback);
        assert_eq!(samples.len(), (RINGBACK_CYCLE_SECS * RATE as f32) as usize);
        let first_pulse = &samples[(0.10 * RATE as f32) as usize..(0.30 * RATE as f32) as usize];
        let gap = &samples[(0.40 * RATE as f32) as usize..(0.46 * RATE as f32) as usize];
        let second_pulse = &samples[(0.58 * RATE as f32) as usize..(0.82 * RATE as f32) as usize];
        let rest = &samples[(1.10 * RATE as f32) as usize..];
        assert!(first_pulse.iter().any(|s| s.abs() > 0.05));
        assert!(gap.iter().all(|s| s.abs() < 1e-4));
        assert!(second_pulse.iter().any(|s| s.abs() > 0.05));
        assert!(rest.iter().all(|s| s.abs() < 1e-4));
    }

    #[test]
    fn the_tones_and_cues_start_and_end_in_silence_and_never_clip() {
        let buffers = [
            ("Ringback", cycle(Tone::Ringback)),
            ("Ringtone", cycle(Tone::Ringtone)),
            ("Connected", cue_samples(Cue::Connected)),
            ("Ended", cue_samples(Cue::Ended)),
        ];
        for (label, samples) in buffers {
            assert!(samples[0].abs() < 1e-3, "{label} starts silent");
            assert!(
                samples[samples.len() - 1].abs() < 1e-3,
                "{label} ends silent"
            );
            assert!(samples.iter().all(|s| s.abs() < 0.5), "{label} stays soft");
            // No step between neighbouring samples is large enough to click.
            let jump = samples
                .windows(2)
                .map(|pair| (pair[1] - pair[0]).abs())
                .fold(0.0f32, f32::max);
            assert!(jump < 0.05, "{label} jumps by {jump}");
        }
        assert_eq!(
            cycle(Tone::Ringtone).len() as f32,
            RINGTONE_CYCLE.as_secs_f32() * RATE as f32
        );
    }

    #[test]
    fn a_silent_run_tracks_the_tone_without_playing_it() {
        let mut tones = Tones::new(true);
        assert!(!tones.audible, "tests never open a device");
        tones.set(Some(Tone::Ringback));
        assert_eq!(tones.current(), Some(Tone::Ringback));
        assert!(tones.playing.is_none());
        tones.play_cue(Cue::Connected);
        tones.play_cue(Cue::Ended);
        tones.set(None);
        assert_eq!(tones.current(), None);
    }
}
