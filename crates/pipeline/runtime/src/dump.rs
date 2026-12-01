//! Opt-in raw audio dump for diagnosing transcription quality on real input.
//!
//! When `STT_AUDIO_DUMP_DIR` is set, every speaker writes the 16 kHz mono stream it received
//! (before VAD) to `<dir>/<room>_<speaker>.wav` and one CSV row per frame (`t_ms,rms,prob`)
//! plus one row per endpoint event to `<dir>/<room>_<speaker>.csv`. Off by default: nothing
//! is opened and every call is a no-op.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::PathBuf;

use tracing::warn;

const ENV: &str = "STT_AUDIO_DUMP_DIR";
const RATE: u32 = 16_000;

pub(crate) struct AudioDump {
    wav: BufWriter<File>,
    csv: BufWriter<File>,
    samples: u64,
}

impl AudioDump {
    /// Opens the dump files when the env var names a directory; `None` otherwise or on error.
    pub(crate) fn open(room: &str, speaker: &str) -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os(ENV)?);
        let open = || -> std::io::Result<Self> {
            std::fs::create_dir_all(&dir)?;
            let stem = format!("{room}_{speaker}");
            let mut wav = BufWriter::new(File::create(dir.join(format!("{stem}.wav")))?);
            wav.write_all(&header(0))?;
            let mut csv = BufWriter::new(File::create(dir.join(format!("{stem}.csv")))?);
            writeln!(csv, "t_ms,rms,prob,event")?;
            Ok(Self {
                wav,
                csv,
                samples: 0,
            })
        };
        match open() {
            Ok(d) => Some(d),
            Err(e) => {
                warn!(error = %e, "audio dump disabled: cannot open files");
                None
            }
        }
    }

    fn t_ms(&self) -> u64 {
        self.samples * 1000 / u64::from(RATE)
    }

    pub(crate) fn frame(&mut self, samples: &[f32], prob: f32) {
        let t = self.t_ms();
        let mut sq = 0.0f64;
        for s in samples {
            sq += f64::from(*s) * f64::from(*s);
            let v = (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
            let _ = self.wav.write_all(&v.to_le_bytes());
        }
        self.samples += samples.len() as u64;
        let rms = if samples.is_empty() {
            0.0
        } else {
            (sq / samples.len() as f64).sqrt()
        };
        let _ = writeln!(self.csv, "{t},{rms:.4},{prob:.3},");
    }

    pub(crate) fn event(&mut self, what: &str) {
        let t = self.t_ms();
        let _ = writeln!(self.csv, "{t},,,{what}");
    }

    pub(crate) fn finish(mut self) {
        let bytes = self.samples.saturating_mul(2);
        let len = u32::try_from(bytes).unwrap_or(u32::MAX);
        let done = self.wav.flush().and_then(|()| {
            let f = self.wav.get_mut();
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&header(len))
        });
        if let Err(e) = done.and_then(|()| self.csv.flush()) {
            warn!(error = %e, "audio dump: finishing files failed");
        }
    }
}

/// 44-byte PCM16 mono WAV header for `data_len` bytes of samples.
fn header(data_len: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    let mut put = |at: usize, b: &[u8]| h[at..at + b.len()].copy_from_slice(b);
    put(0, b"RIFF");
    put(4, &data_len.saturating_add(36).to_le_bytes());
    put(8, b"WAVEfmt ");
    put(16, &16u32.to_le_bytes());
    put(20, &1u16.to_le_bytes());
    put(22, &1u16.to_le_bytes());
    put(24, &RATE.to_le_bytes());
    put(28, &(RATE * 2).to_le_bytes());
    put(32, &2u16.to_le_bytes());
    put(34, &16u16.to_le_bytes());
    put(36, b"data");
    put(40, &data_len.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_sizes() {
        let h = header(32_000);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([h[4], h[5], h[6], h[7]]), 32_036);
        assert_eq!(u32::from_le_bytes([h[40], h[41], h[42], h[43]]), 32_000);
    }
}
