//! Desktop side of `bus::audio_play` / `bus::audio_stop`.
//!
//! On the device the main board plays `/lfs1/audio/<path>` through its amplifier. Here the same
//! file is read from the desktop filesystem root, decoded with the same rules as the firmware and
//! handed to an [`AudioSink`] that the host application registers (screen-desktop plays it through
//! SDL). Without a sink the file is still validated, so apps see the same errors as on the device.

use std::sync::RwLock;

use crate::error::Error;
use crate::fs::{File, OpenFlags};

/// Directory with the audio files, as seen by the main board.
pub const AUDIO_DIR: &str = "/lfs1/audio";
/// Longest relative file name, including the terminator the firmware needs.
pub const AUDIO_PATH_MAX: usize = 64;

const ENOENT: i32 = 2;
const EINVAL: i32 = 22;

const WAV_FORMAT_PCM: u16 = 0x0001;
const WAV_FORMAT_IMA_ADPCM: u16 = 0x0011;
const MIN_SAMPLE_RATE: u32 = 8000;
const MAX_SAMPLE_RATE: u32 = 32000;
const MAX_BLOCK_ALIGN: usize = 1024;
const DEFAULT_VOLUME: u32 = 100;

const IMA_INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
const IMA_STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73,
    80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Audio output of the host application.
pub trait AudioSink: Send + Sync {
    /// Starts playing mono 16 bit samples, replacing whatever is playing.
    fn play(&self, samples: &[i16], sample_rate: u32);
    /// Stops the current playback, if any.
    fn stop(&self);
}

static SINK: RwLock<Option<Box<dyn AudioSink>>> = RwLock::new(None);

/// Registers the audio output used by `bus::audio_play`.
pub fn set_audio_sink(sink: Box<dyn AudioSink>) {
    *SINK.write().unwrap() = Some(sink);
}

/// Decoded audio file.
#[derive(Debug, PartialEq)]
pub struct Pcm {
    pub sample_rate: u32,
    pub samples: Vec<i16>,
}

fn invalid(message: &str) -> Error {
    Error { code: -EINVAL, message: format!("bus::audio_play: {message}") }
}

/// Same rules as the firmware: relative, no `..`, shorter than [`AUDIO_PATH_MAX`].
fn check_path(path: &str) -> Result<(), Error> {
    if path.is_empty() || path.len() >= AUDIO_PATH_MAX || path.starts_with('/') {
        return Err(invalid("invalid audio file or path"));
    }
    if path.split('/').any(|segment| segment == "..") {
        return Err(invalid("invalid audio file or path"));
    }
    Ok(())
}

fn le16(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn le32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn decode_ima_adpcm(data: &[u8], block_align: usize) -> Vec<i16> {
    let mut samples = Vec::with_capacity(data.len() * 2);

    for block in data.chunks(block_align) {
        if block.len() < 4 {
            break;
        }
        let mut predictor = le16(block, 0) as i16 as i32;
        let mut index = (block[2] as i32).min(88);
        samples.push(predictor as i16);

        for byte in &block[4..] {
            for nibble in [byte & 0x0F, byte >> 4] {
                let step = IMA_STEP_TABLE[index as usize];
                // Same rounding as the firmware and ffmpeg (one multiplication instead of the
                // reference sum of shifted steps).
                let mut diff = ((2 * (nibble & 7) as i32 + 1) * step) >> 3;
                if nibble & 8 != 0 {
                    diff = -diff;
                }
                predictor = (predictor + diff).clamp(i16::MIN as i32, i16::MAX as i32);
                index = (index + IMA_INDEX_TABLE[nibble as usize]).clamp(0, 88);
                samples.push(predictor as i16);
            }
        }
    }

    samples
}

/// Decodes a WAV file the main board can play: mono, 16 bit, IMA-ADPCM or PCM, 8..32 kHz.
pub fn decode_wav(data: &[u8]) -> Result<Pcm, Error> {
    const UNSUPPORTED: &str = "invalid audio file or path";

    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(invalid(UNSUPPORTED));
    }

    let mut pos = 12;
    // (format, channels, sample rate, block align, bits per sample)
    let mut fmt: Option<(u16, u16, u32, usize, u16)> = None;

    let audio = loop {
        if pos + 8 > data.len() {
            return Err(invalid(UNSUPPORTED));
        }
        let id = &data[pos..pos + 4];
        let size = le32(data, pos + 4) as usize;
        let body = pos + 8;

        if id == b"data" {
            // A file cut short still plays what is there, like on the device.
            break &data[body..data.len().min(body.saturating_add(size))];
        }
        if id == b"fmt " {
            if size < 16 || body + 16 > data.len() {
                return Err(invalid(UNSUPPORTED));
            }
            fmt = Some((
                le16(data, body),
                le16(data, body + 2),
                le32(data, body + 4),
                le16(data, body + 12) as usize,
                le16(data, body + 14),
            ));
        }
        // Chunks are padded to an even size.
        pos = body.saturating_add(size).saturating_add(size & 1);
    };

    let (format, channels, sample_rate, block_align, bits) = fmt.ok_or_else(|| invalid(UNSUPPORTED))?;
    if channels != 1 || !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(invalid(UNSUPPORTED));
    }

    let samples = match format {
        WAV_FORMAT_PCM if bits == 16 => {
            audio.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]])).collect()
        }
        WAV_FORMAT_IMA_ADPCM if bits == 4 && block_align > 4 && block_align <= MAX_BLOCK_ALIGN => {
            decode_ima_adpcm(audio, block_align)
        }
        _ => return Err(invalid(UNSUPPORTED)),
    };

    Ok(Pcm { sample_rate, samples })
}

/// Same curve as the firmware: quadratic, 0 means the default volume.
fn apply_volume(samples: &mut [i16], volume: u8) {
    let v = if volume == 0 { DEFAULT_VOLUME } else { (volume as u32).min(100) };
    let gain = (v * v * 32768 / 10000) as i32;

    for sample in samples {
        *sample = ((*sample as i32 * gain) >> 15) as i16;
    }
}

pub(crate) async fn play(path: &str, volume: u8) -> Result<(), Error> {
    check_path(path)?;

    let full_path = format!("{AUDIO_DIR}/{path}");
    let mut file = File::open(&full_path, OpenFlags::Read).await.map_err(|e| {
        if e.code == -ENOENT {
            Error { code: -ENOENT, message: "bus::audio_play: audio file not found".into() }
        } else {
            e
        }
    })?;

    let mut data = Vec::new();
    loop {
        let chunk = file.read(64 * 1024).await?;
        if chunk.is_empty() {
            break;
        }
        data.extend_from_slice(&chunk);
    }
    file.close().await?;

    let mut pcm = decode_wav(&data)?;
    apply_volume(&mut pcm.samples, volume);

    match SINK.read().unwrap().as_ref() {
        Some(sink) => {
            log::info!("bus::audio_play({path}, {volume}): {} Hz, {} samples", pcm.sample_rate, pcm.samples.len());
            sink.play(&pcm.samples, pcm.sample_rate);
        }
        None => log::info!("bus::audio_play({path}, {volume}): no audio sink registered, nothing is played"),
    }
    Ok(())
}

pub(crate) async fn stop() -> Result<(), Error> {
    if let Some(sink) = SINK.read().unwrap().as_ref() {
        sink.stop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(format: u16, channels: u16, rate: u32, block_align: u16, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&20u32.to_le_bytes());
        out.extend_from_slice(&format.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(&[2, 0, 0xF9, 0x01]); // ADPCM extension, skipped by the parser
        // An odd-sized chunk before the data, to cover the padding rule.
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&[1, 2, 3, 0]);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn decodes_pcm16() {
        let data = [0x01, 0x00, 0xFF, 0xFF, 0x00, 0x80];
        let pcm = decode_wav(&wav(WAV_FORMAT_PCM, 1, 16000, 2, 16, &data)).unwrap();
        assert_eq!(pcm, Pcm { sample_rate: 16000, samples: vec![1, -1, i16::MIN] });
    }

    #[test]
    fn decodes_ima_adpcm_block() {
        // Header: predictor 100, step index 0. Then nibbles 0x7 (max step up) and 0x8 (step down).
        let block = [100, 0, 0, 0, 0x87];
        let pcm = decode_wav(&wav(WAV_FORMAT_IMA_ADPCM, 1, 16000, 5, 4, &block)).unwrap();
        // Step 7: 0x7 adds (15 * 7) >> 3 = 13 -> 113, index 8 (step 16). 0x8 subtracts 16 >> 3 = 2 -> 111.
        assert_eq!(pcm.samples, vec![100, 113, 111]);
    }

    #[test]
    fn rejects_unsupported_files() {
        let stereo = wav(WAV_FORMAT_PCM, 2, 16000, 4, 16, &[0; 4]);
        let rate = wav(WAV_FORMAT_PCM, 1, 44100, 2, 16, &[0; 4]);
        let pcm8 = wav(WAV_FORMAT_PCM, 1, 16000, 1, 8, &[0; 4]);
        let mulaw = wav(0x0007, 1, 16000, 1, 8, &[0; 4]);

        for file in [&stereo[..], &rate[..], &pcm8[..], &mulaw[..], b"not a wav file at all"] {
            assert_eq!(decode_wav(file).unwrap_err().code, -EINVAL);
        }
    }

    #[test]
    fn rejects_paths_outside_the_audio_dir() {
        assert!(check_path("test.wav").is_ok());
        assert!(check_path("en/hello..wav").is_ok());
        for path in ["", "/lfs1/audio/a.wav", "../a.wav", "en/../../a.wav", &"a".repeat(AUDIO_PATH_MAX)] {
            assert_eq!(check_path(path).unwrap_err().code, -EINVAL);
        }
    }

    #[test]
    fn volume_is_quadratic_and_zero_means_default() {
        let mut full = [1000i16];
        apply_volume(&mut full, 0);
        assert_eq!(full, [1000]);

        let mut half = [1000i16];
        apply_volume(&mut half, 50);
        assert_eq!(half, [250]);
    }
}
