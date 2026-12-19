//! Push to talk for the Windows and Linux clients.
//!
//! While the talk key is held, the microphone records and the client streams
//! the audio to the brain as `audio_in` media frames (PCM16 little endian,
//! 24 kHz, mono). A short tap of the key instead keeps listening hands free
//! until the next press. At the end it sends `input.audio.end`, and the brain
//! transcribes the recording with its speech-to-text and plans the task, as
//! for the macOS app. The microphone is opened at each press and closed when
//! the request is sent, so it is never open between two requests.
//!
//! Everything here is OS-neutral; the OS crates add a real [`Microphone`]
//! (WASAPI on Windows) and a talk key read from their input monitor.

/// The brain's audio format: PCM16 mono at this rate.
pub const SAMPLE_RATE: u32 = 24_000;
/// Bytes per second of brain audio (16-bit mono).
pub const BYTES_PER_SECOND: usize = SAMPLE_RATE as usize * 2;
/// The largest `audio_in` payload sent at once: 100 ms of audio.
pub const MAX_CHUNK_BYTES: usize = BYTES_PER_SECOND / 10;
/// The brain transcribes at most this much of one push to talk
/// (`MAX_TALK_S` in the brain); the client stops recording there too.
pub const MAX_TALK_SECONDS: u64 = 120;

/// What the terminal says once the session waits for the talk key.
pub const TALK_HINT: &str =
    "hold Right Ctrl and speak, release it to send; or tap it, speak, and tap it again to send. Esc twice quits.";

/// What the terminal says once the microphone records.
pub const LISTENING_HINT: &str = "listening... (release Right Ctrl to send)";

/// What the terminal says once a tap started hands-free listening.
pub const HANDS_FREE_HINT: &str = "listening hands free... (tap Right Ctrl again to send)";

/// What the terminal says while the brain connects its live model.
pub const LIVE_STARTING: &str = "starting Live...";

/// What the terminal says once Live listens.
pub const LIVE_HINT: &str =
    "Live: speak, it acts as you go. Tap Right Ctrl to mute or unmute the microphone. Esc twice quits.";

/// A tap of the talk key in Live.
pub const LIVE_MUTED: &str = "microphone muted (tap Right Ctrl to unmute)";
pub const LIVE_UNMUTED: &str = "microphone on";

/// Live ended by itself: nobody spoke and nothing ran for a while.
pub const LIVE_IDLE_STOP: &str = "Live stopped: no speech and no action for a while";

/// A press of the talk key released within this time after listening
/// started (or before it started) is a tap: listening goes on hands free
/// until the next press, which sends. A longer press is push to talk, sent
/// at release. No useful request fits in half a second.
pub const TAP: std::time::Duration = std::time::Duration::from_millis(500);

/// A microphone that records brain audio: PCM16 little endian, 24 kHz, mono.
pub trait Microphone {
    /// Open the default input device and start recording.
    fn start(&mut self) -> Result<(), String>;
    /// What was recorded since the last call (may be empty).
    fn read(&mut self) -> Result<Vec<u8>, String>;
    /// Stop recording, close the device, and return what is left.
    fn stop(&mut self) -> Result<Vec<u8>, String>;
}

/// What an OS binary gives the runner for `--voice`.
pub struct Talk {
    /// Whether the user holds the talk key right now (their own press, not
    /// the agent's tagged input).
    pub held: Box<dyn FnMut() -> bool>,
    pub mic: Box<dyn Microphone>,
    /// A press released sooner than this is a tap ([`TAP`]); zero turns
    /// taps off (every release sends).
    pub tap: std::time::Duration,
}

/// Split PCM16 bytes into `audio_in` payloads of at most [`MAX_CHUNK_BYTES`],
/// each a whole number of samples. A trailing odd byte (never produced by a
/// correct microphone) is dropped: the brain refuses odd payloads.
pub fn chunks(pcm: &[u8]) -> impl Iterator<Item = &[u8]> {
    let even = pcm.len() - pcm.len() % 2;
    pcm[..even].chunks(MAX_CHUNK_BYTES)
}

/// Mix interleaved float samples down to mono and convert to PCM16 bytes.
/// Used by microphones that deliver float frames already at 24 kHz.
pub fn f32_to_pcm16_mono(samples: &[f32], channels: usize) -> Vec<u8> {
    let channels = channels.max(1);
    let mut out = Vec::with_capacity(samples.len() / channels * 2);
    for frame in samples.chunks_exact(channels) {
        let mixed = frame.iter().sum::<f32>() / channels as f32;
        let s = (mixed.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// A scripted microphone for tests and `--fake` runs: every read returns the
/// next prepared chunk, and nothing is recorded from this machine.
pub struct FakeMic {
    pub chunks: std::collections::VecDeque<Vec<u8>>,
    pub open: bool,
    pub starts: usize,
}

impl FakeMic {
    /// A microphone that plays `seconds` of a 440 Hz tone, in 50 ms reads.
    pub fn tone(seconds: f32) -> FakeMic {
        let n = (SAMPLE_RATE as f32 * seconds) as usize;
        let samples: Vec<f32> = (0..n)
            .map(|i| 0.3 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SAMPLE_RATE as f32).sin())
            .collect();
        let pcm = f32_to_pcm16_mono(&samples, 1);
        FakeMic {
            chunks: pcm.chunks(BYTES_PER_SECOND / 20).map(<[u8]>::to_vec).collect(),
            open: false,
            starts: 0,
        }
    }
}

impl Microphone for FakeMic {
    fn start(&mut self) -> Result<(), String> {
        self.open = true;
        self.starts += 1;
        Ok(())
    }

    fn read(&mut self) -> Result<Vec<u8>, String> {
        if !self.open {
            return Err("microphone not started".into());
        }
        Ok(self.chunks.pop_front().unwrap_or_default())
    }

    fn stop(&mut self) -> Result<Vec<u8>, String> {
        self.open = false;
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_are_whole_samples_and_at_most_100_ms() {
        let pcm = vec![1u8; MAX_CHUNK_BYTES * 2 + 7];
        let sizes: Vec<usize> = chunks(&pcm).map(<[u8]>::len).collect();
        assert_eq!(sizes, [MAX_CHUNK_BYTES, MAX_CHUNK_BYTES, 6], "the odd byte is dropped");
        assert!(sizes.iter().all(|n| n % 2 == 0));
        assert_eq!(chunks(&[]).count(), 0);
        assert_eq!(MAX_CHUNK_BYTES, 4800);
    }

    #[test]
    fn floats_mix_to_mono_pcm16_little_endian() {
        // Stereo: (1.0, 0.0) mixes to 0.5; (-2.0, -2.0) clamps to -1.0.
        let pcm = f32_to_pcm16_mono(&[1.0, 0.0, -2.0, -2.0], 2);
        assert_eq!(pcm.len(), 4);
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), 16384);
        assert_eq!(i16::from_le_bytes([pcm[2], pcm[3]]), -i16::MAX);
        // A partial last frame is not a sample.
        assert_eq!(f32_to_pcm16_mono(&[0.0, 0.0, 0.5], 2).len(), 2);
    }

    #[test]
    fn the_fake_mic_reads_only_while_open() {
        let mut mic = FakeMic::tone(0.2);
        assert!(mic.read().is_err());
        mic.start().unwrap();
        let mut total = 0;
        loop {
            let pcm = mic.read().unwrap();
            if pcm.is_empty() {
                break;
            }
            total += pcm.len();
        }
        assert_eq!(total, (BYTES_PER_SECOND as f32 * 0.2) as usize);
        assert!(mic.stop().unwrap().is_empty());
        assert!(!mic.open);
    }
}
