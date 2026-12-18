//! The microphone for push to talk: WASAPI shared-mode capture from the
//! default recording device, asked for the brain's format directly (PCM16,
//! 24 kHz, mono). `AUTOCONVERTPCM` lets Windows convert from whatever the
//! device records (48 kHz stereo float, usually), so the client never
//! resamples. The device is opened at `start` and closed at `stop`: it is
//! never open between two presses of the talk key, and Windows shows its
//! microphone indicator only while the key is held.

use freefall_client_core::voice::{Microphone, SAMPLE_RATE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture, eConsole,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

/// One second of buffer in 100 ns units: the session reads it every few tens
/// of milliseconds, so nothing is lost between reads.
const BUFFER_100NS: i64 = 10_000_000;

struct Open {
    client: IAudioClient,
    capture: IAudioCaptureClient,
}

#[derive(Default)]
pub struct WinMic {
    open: Option<Open>,
}

fn err(what: &str, e: windows::core::Error) -> String {
    format!("microphone: {what}: {e}")
}

/// The brain's format: PCM16 little endian, 24 kHz, one channel.
fn brain_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

impl WinMic {
    fn drain(open: &Open) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        // SAFETY: GetBuffer hands out `frames` frames of the format we set
        // (2 bytes each) at `data`, valid until ReleaseBuffer.
        unsafe {
            loop {
                let packet = open.capture.GetNextPacketSize().map_err(|e| err("read", e))?;
                if packet == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                open.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(|e| err("read", e))?;
                let bytes = frames as usize * 2;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    out.resize(out.len() + bytes, 0);
                } else {
                    out.extend_from_slice(std::slice::from_raw_parts(data, bytes));
                }
                open.capture.ReleaseBuffer(frames).map_err(|e| err("read", e))?;
            }
        }
        Ok(out)
    }
}

impl Microphone for WinMic {
    fn start(&mut self) -> Result<(), String> {
        if self.open.is_some() {
            return Ok(());
        }
        // SAFETY: COM is initialized on this thread (win::init) and every
        // object stays on it.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| err("devices", e))?;
            let device = devices
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .map_err(|e| err("no default recording device (Settings > System > Sound > Input)", e))?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(|e| err("open", e))?;
            let format = brain_format();
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER_100NS,
                    0,
                    &format,
                    None,
                )
                .map_err(|e| {
                    err(
                        "open (if access is denied: Settings > Privacy & security > Microphone, \
                         let desktop apps use it)",
                        e,
                    )
                })?;
            let capture: IAudioCaptureClient = client.GetService().map_err(|e| err("open", e))?;
            client.Start().map_err(|e| err("start", e))?;
            self.open = Some(Open { client, capture });
        }
        Ok(())
    }

    fn read(&mut self) -> Result<Vec<u8>, String> {
        match &self.open {
            Some(open) => WinMic::drain(open),
            None => Err("microphone not started".into()),
        }
    }

    fn stop(&mut self) -> Result<Vec<u8>, String> {
        let Some(open) = self.open.take() else {
            return Ok(Vec::new());
        };
        let tail = WinMic::drain(&open);
        // SAFETY: as in start; dropping `open` releases the device.
        unsafe {
            let _ = open.client.Stop();
        }
        tail
    }
}

impl Drop for WinMic {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
