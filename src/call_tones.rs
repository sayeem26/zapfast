//! The tones a call makes on this side: the outgoing ringback heard while the peer's phone rings,
//! the incoming ringtone while a call waits, and an optional call-ended cue.
//!
//! - Outgoing ringback uses the standard dual-tone VoIP specification (`440 Hz + 480 Hz`,
//!   2.0 s on / 4.0 s off), matching WhatsApp calls in Bangladesh (+880) and North America.
//! - Incoming ringtone and call-ended cues load local audio files from
//!   `<config>/sounds/{ringtone,ringback,ended}.{ogg,mp3,wav,m4a}` when present, falling back to
//!   synthesized tones for ringback/ringtone when no local file is installed.

use std::f32::consts::TAU;
use std::num::NonZero;
use std::path::PathBuf;
use std::time::Duration;

use rodio::Source as _;
use rodio::buffer::SamplesBuffer;

/// The rate synthesised tones are rendered at.
const RATE: u32 = 48_000;
/// Standard dual-tone VoIP ringback: 440 Hz + 480 Hz, 2.0 s on and 4.0 s off.
const RINGBACK_HZ_A: f32 = 440.0;
const RINGBACK_HZ_B: f32 = 480.0;
const RINGBACK_ON: f32 = 2.0;
const RINGBACK_OFF: f32 = 4.0;
/// Loudness of the outgoing ringback: clear and warm without overpowering voice audio.
const RINGBACK_LEVEL: f32 = 0.22;
/// How long one cycle of the fallback ringtone takes, rest included.
pub const RINGTONE_CYCLE: Duration = Duration::from_secs(3);
/// Fallback ringtone notes: E5 and B4, a fourth apart, and when each starts within the cycle.
const RINGTONE_NOTES: [(f32, f32); 4] =
    [(0.0, 659.25), (0.4, 493.88), (0.9, 659.25), (1.3, 493.88)];
/// How long each fallback ringtone note rings before fading out, in seconds.
const NOTE_LENGTH: f32 = 0.6;
const RINGTONE_LEVEL: f32 = 0.28;
/// Playback gain for local ringtone and call-ended overrides.
const CUSTOM_RINGTONE_GAIN: f32 = 0.95;
const CALL_END_GAIN: f32 = 0.72;
/// The fade at either end of a synthesised tone, preventing clicks.
const EDGE: f32 = 0.012;
/// How long a stopped tone takes to fade out.
const FADE_OUT: Duration = Duration::from_millis(60);
/// How often a playing tone looks at its output's health.
const WATCH: Duration = Duration::from_millis(100);
/// How long a tone whose output failed waits before opening it again,
/// doubling up to the longest with each failure.
const RETRY: Duration = Duration::from_secs(1);
const RETRY_LONGEST: Duration = Duration::from_secs(30);
/// Maximum decoded samples loaded from a local audio file (30 s of 48 kHz stereo).
const MAX_AUDIO_SAMPLES: usize = 48_000 * 2 * 30;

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

    /// Plays a brief one-shot call state cue from `<config>/sounds/` without blocking the UI thread.
    pub fn play_cue(&self, cue: Cue) {
        if !self.audible {
            return;
        }
        let stem = match cue {
            Cue::Ended => "ended",
        };
        let spawned = std::thread::Builder::new()
            .name("call-cue".into())
            .spawn(move || {
                let Some((channels, rate, samples)) = load_custom_samples(stem, CALL_END_GAIN, 0.0)
                else {
                    return;
                };
                let device = match crate::audio::open_output(None) {
                    Ok(device) => device,
                    Err(error) => {
                        log::debug!("call cue not played: {error}");
                        return;
                    }
                };
                let player = rodio::Player::connect_new(device.mixer());
                player.append(SamplesBuffer::new(channels, rate, samples));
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
        let (stem, gain) = match tone {
            Tone::Ringback => ("ringback", 1.0),
            Tone::Ringtone => ("ringtone", CUSTOM_RINGTONE_GAIN),
        };
        let spawned = std::thread::Builder::new()
            .name("call-tone".into())
            .spawn(move || {
                let mut retry = RETRY;
                let audio = load_custom_samples(stem, gain, 0.0);
                loop {
                    let device = match crate::audio::open_output(None) {
                        Ok(device) => device,
                        Err(error) => {
                            log::debug!("call tone not played: {error}");
                            return;
                        }
                    };
                    let player = rodio::Player::connect_new(device.mixer());
                    let buffer = match &audio {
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

/// Looks for a local audio override under `<config>/sounds/<stem>.<ext>`.
fn find_custom_sound(stem: &str) -> Option<PathBuf> {
    let dir = crate::paths::AppDirs::discover().config.join("sounds");
    for ext in ["ogg", "mp3", "wav", "m4a"] {
        let candidate = dir.join(format!("{stem}.{ext}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn load_custom_samples(
    stem: &str,
    gain: f32,
    tail_silence_secs: f32,
) -> Option<(NonZero<u16>, NonZero<u32>, Vec<f32>)> {
    let path = find_custom_sound(stem)?;
    let file = std::fs::File::open(&path).ok()?;
    let decoder = rodio::Decoder::try_from(file).ok()?;
    collect_samples(decoder, gain, tail_silence_secs)
}

fn collect_samples<S>(
    decoder: S,
    gain: f32,
    tail_silence_secs: f32,
) -> Option<(NonZero<u16>, NonZero<u32>, Vec<f32>)>
where
    S: rodio::Source<Item = f32>,
{
    let channels = decoder.channels();
    let sample_rate = decoder.sample_rate();
    let mut samples: Vec<f32> = decoder
        .take(MAX_AUDIO_SAMPLES)
        .map(|s| (s * gain).clamp(-0.98, 0.98))
        .collect();
    if samples.is_empty() {
        return None;
    }
    if tail_silence_secs > 0.0 {
        let extra =
            (tail_silence_secs * sample_rate.get() as f32) as usize * channels.get() as usize;
        samples.extend(std::iter::repeat_n(0.0, extra));
    }
    Some((channels, sample_rate, samples))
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

/// Standard dual-tone VoIP ringback: 440 Hz + 480 Hz, 2.0 s on followed by
/// 4.0 s rest, with smooth raised-cosine edges.
fn ringback() -> Vec<f32> {
    let rate = RATE as f32;
    let on = (RINGBACK_ON * rate) as usize;
    let total = ((RINGBACK_ON + RINGBACK_OFF) * rate) as usize;
    (0..total)
        .map(|index| {
            if index >= on {
                return 0.0;
            }
            let t = index as f32 / rate;
            let envelope = edge(t, RINGBACK_ON);
            let tone = 0.5 * ((TAU * RINGBACK_HZ_A * t).sin() + (TAU * RINGBACK_HZ_B * t).sin());
            RINGBACK_LEVEL * envelope * tone
        })
        .collect()
}

/// Fallback bell ringtone when no local `<config>/sounds/ringtone.*` file exists.
fn ringtone() -> Vec<f32> {
    let rate = RATE as f32;
    let total = RINGTONE_CYCLE.as_secs() as usize * RATE as usize;
    let mut samples = vec![0.0_f32; total];
    let length = (NOTE_LENGTH * rate) as usize;
    for (start, frequency) in RINGTONE_NOTES {
        let offset = (start * rate) as usize;
        for index in 0..length {
            let t = index as f32 / rate;
            let decay = (-4.0 * t).exp();
            let envelope = edge(t, NOTE_LENGTH) * decay;
            let voice = (TAU * frequency * t).sin() + 0.25 * (TAU * 2.0 * frequency * t).sin();
            if let Some(slot) = samples.get_mut(offset + index) {
                *slot += RINGTONE_LEVEL * envelope * voice;
            }
        }
    }
    samples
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
    fn the_ringback_is_whatsapp_440_480_hz_two_seconds_in_six() {
        let samples = cycle(Tone::Ringback);
        assert_eq!(samples.len(), 6 * RATE as usize);
        let sounding = samples.iter().rposition(|s| s.abs() > 1e-4).unwrap();
        assert!(sounding < 2 * RATE as usize, "silent after two seconds");
        assert!(samples[0].abs() < 1e-3, "ringback starts silent");
        assert!(samples[samples.len() - 1].abs() < 1e-3, "ringback ends silent");
        assert!(samples.iter().all(|s| s.abs() < 0.5), "ringback stays soft");
    }

    #[test]
    fn the_fallback_ringtone_matches_the_cycle_and_ends_silent() {
        let samples = cycle(Tone::Ringtone);
        assert_eq!(
            samples.len(),
            RINGTONE_CYCLE.as_secs() as usize * RATE as usize
        );
        assert!(samples[0].abs() < 1e-3, "ringtone starts silent");
        assert!(samples[samples.len() - 1].abs() < 1e-3, "ringtone ends silent");
        assert!(samples.iter().any(|s| s.abs() > 0.05), "ringtone sounds");
    }

    #[test]
    fn collect_samples_reads_bundled_wav_samples() {
        let wav = include_bytes!("../assets/sounds/receive.wav");
        let decoder = rodio::Decoder::new(std::io::Cursor::new(wav)).expect("bundled wav decodes");
        let (channels, rate, samples) =
            collect_samples(decoder, 0.8, 0.1).expect("bundled wav yields samples");
        assert!(channels.get() >= 1);
        assert!(rate.get() >= 8_000);
        assert!(samples.len() > 1_000);
        assert!(samples.iter().any(|s| s.abs() > 0.02));
    }

    #[test]
    fn a_silent_run_tracks_the_tone_without_playing_it() {
        let mut tones = Tones::new(true);
        assert!(!tones.audible, "tests never open a device");
        tones.set(Some(Tone::Ringback));
        assert_eq!(tones.current(), Some(Tone::Ringback));
        assert!(tones.playing.is_none());
        tones.play_cue(Cue::Ended);
        tones.set(None);
        assert_eq!(tones.current(), None);
    }
}
