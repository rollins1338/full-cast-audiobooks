//! WAV header reading and track metadata.
//!
//! Port of `wav_merger/wav_merge_engine.py`: `_read_wav_header`, `get_wav_info`,
//! `secs_to_hms`. Same chunk scanning, same WAVE_FORMAT_EXTENSIBLE and RF64
//! handling, same odd-size padding, same error strings where they are shown.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// One WAV file, as the engine and the UI need it.
#[derive(Clone, Debug, Default)]
pub struct WavInfo {
    pub path: String,
    pub name: String,
    pub channels: u16,
    /// Sample width in bytes (1..=4), like Python's `sampwidth`.
    pub sampwidth: u16,
    pub framerate: u32,
    /// Frame count, kept like Python's `n_frames` (only the tests read it back).
    #[allow(dead_code)]
    pub n_frames: u64,
    pub duration: f64,
    pub size: u64,
}

/// `3:07.42` for under an hour, `1:03:07.42` above it — Python's `secs_to_hms`.
pub fn secs_to_hms(seconds: f64) -> String {
    let s = if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        0.0
    };
    let h = (s / 3600.0).floor() as i64;
    let m = ((s % 3600.0) / 60.0).floor() as i64;
    let sec = s % 60.0;
    if h > 0 {
        format!("{}:{:02}:{:05.2}", h, m, sec)
    } else {
        format!("{}:{:05.2}", m, sec)
    }
}

fn u16_at(buf: &[u8], at: usize) -> Option<u16> {
    buf.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(buf: &[u8], at: usize) -> Option<u32> {
    buf.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64_at(buf: &[u8], at: usize) -> Option<u64> {
    buf.get(at..at + 8).map(|b| {
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    })
}

/// Channels, sample width (bytes), sample rate, frame count — Python's
/// `_read_wav_header`. Handles WAVE_FORMAT_EXTENSIBLE (0xFFFE) and RF64.
pub fn read_wav_header(path: &Path) -> Result<(u16, u16, u32, u64), String> {
    const BAD: &str = "Not a valid WAV file";
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut riff = [0u8; 12];
    f.read_exact(&mut riff).map_err(|_| BAD.to_string())?;
    let is_rf64 = &riff[0..4] == b"RF64";
    if !is_rf64 && &riff[0..4] != b"RIFF" {
        return Err(BAD.to_string());
    }
    if &riff[8..12] != b"WAVE" {
        return Err(BAD.to_string());
    }

    // RF64 keeps the real data size in the ds64 chunk; the RIFF fields are 0xFF…
    let mut real_data_size_64: Option<u64> = None;
    if is_rf64 {
        let mut hdr = [0u8; 8];
        if f.read_exact(&mut hdr).is_ok() && &hdr[0..4] == b"ds64" {
            let ds64_size = u32_at(&hdr, 4).unwrap_or(0) as usize;
            let mut body = vec![0u8; ds64_size];
            let got = f.read(&mut body).unwrap_or(0);
            body.truncate(got);
            if body.len() >= 16 {
                real_data_size_64 = u64_at(&body, 8);
            }
        }
    }

    let (mut ch, mut sw, mut fr) = (0u16, 0u16, 0u32);
    let mut data_size: u64 = 0;
    loop {
        let mut hdr = [0u8; 8];
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        let tag = [hdr[0], hdr[1], hdr[2], hdr[3]];
        let size = match u32_at(&hdr, 4) {
            Some(v) => v,
            None => break,
        };
        if &tag == b"fmt " {
            let mut fmt = vec![0u8; size as usize];
            let got = f.read(&mut fmt).unwrap_or(0);
            fmt.truncate(got);
            let fmt_tag = u16_at(&fmt, 0).unwrap_or(0);
            if !matches!(fmt_tag, 1 | 3 | 65534) {
                return Err(format!("Unsupported WAV format tag: {}", fmt_tag));
            }
            ch = u16_at(&fmt, 2).unwrap_or(0);
            fr = u32_at(&fmt, 4).unwrap_or(0);
            sw = u16_at(&fmt, 14).unwrap_or(0) / 8;
        } else if &tag == b"data" {
            if is_rf64 && size == 0xFFFF_FFFF {
                data_size = real_data_size_64.unwrap_or(size as u64);
            } else {
                data_size = size as u64;
            }
            break;
        } else {
            // chunks are word aligned: skip the odd padding byte too
            let skip = size as i64 + (size & 1) as i64;
            if f.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        }
    }
    if ch == 0 || fr == 0 || sw == 0 {
        return Err("Could not parse WAV fmt chunk".to_string());
    }
    let frame_bytes = ch as u64 * sw as u64;
    let nf = if frame_bytes > 0 {
        data_size / frame_bytes
    } else {
        0
    };
    Ok((ch, sw, fr, nf))
}

/// Metadata for one file, or a plain-English reason it cannot be used.
pub fn get_wav_info(path: &Path) -> Result<WavInfo, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    match read_wav_header(path) {
        Ok((channels, sampwidth, framerate, n_frames)) => {
            let duration = if framerate > 0 {
                n_frames as f64 / framerate as f64
            } else {
                0.0
            };
            Ok(WavInfo {
                path: path.to_string_lossy().to_string(),
                name,
                channels,
                sampwidth,
                framerate,
                n_frames,
                duration,
                size,
            })
        }
        Err(e) => {
            // Python's `wave` fallback only ever adds big-endian RIFX support; every
            // other failure surfaces the header scan's own message.
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_pcm16(path: &Path, channels: u16, rate: u32, frames: u32) {
        let data_len = frames * channels as u32 * 2;
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"fmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
        f.write_all(&channels.to_le_bytes()).unwrap();
        f.write_all(&rate.to_le_bytes()).unwrap();
        f.write_all(&(rate * channels as u32 * 2).to_le_bytes()).unwrap();
        f.write_all(&(channels * 2).to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_len as usize]).unwrap();
    }

    fn write_extensible(path: &Path) {
        let (channels, rate, frames) = (2u16, 48000u32, 4800u32);
        let data_len = frames * channels as u32 * 2;
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&65534u16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&(rate * channels as u32 * 2).to_le_bytes());
        fmt.extend_from_slice(&(channels * 2).to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        fmt.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        fmt.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        fmt.extend_from_slice(&3u32.to_le_bytes()); // channel mask
        fmt.extend_from_slice(&[1, 0, 0, 0, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);
        // a LIST chunk with an odd size first, to exercise the padding rule
        let mut f = std::fs::File::create(path).unwrap();
        f.write_all(b"RIFF").unwrap();
        f.write_all(&(4 + 8 + fmt.len() as u32 + 9 + 8 + data_len).to_le_bytes()).unwrap();
        f.write_all(b"WAVE").unwrap();
        f.write_all(b"LIST").unwrap();
        f.write_all(&5u32.to_le_bytes()).unwrap();
        f.write_all(b"INFOx").unwrap();
        f.write_all(&[0u8]).unwrap(); // padding byte for the odd size
        f.write_all(b"fmt ").unwrap();
        f.write_all(&(fmt.len() as u32).to_le_bytes()).unwrap();
        f.write_all(&fmt).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_len.to_le_bytes()).unwrap();
        f.write_all(&vec![0u8; data_len as usize]).unwrap();
    }

    #[test]
    fn pcm16_mono_24k() {
        let dir = std::env::temp_dir().join("wav-forge-wavinfo");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("mono.wav");
        write_pcm16(&p, 1, 24000, 24000);
        let info = get_wav_info(&p).unwrap();
        assert_eq!((info.channels, info.sampwidth, info.framerate), (1, 2, 24000));
        assert_eq!(info.n_frames, 24000);
        assert!((info.duration - 1.0).abs() < 1e-9);
        assert_eq!(secs_to_hms(info.duration), "0:01.00");
        assert!(info.size > 44);
    }

    #[test]
    fn pcm16_stereo_44k() {
        let dir = std::env::temp_dir().join("wav-forge-wavinfo");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("stereo.wav");
        write_pcm16(&p, 2, 44100, 44100);
        let info = get_wav_info(&p).unwrap();
        assert_eq!((info.channels, info.sampwidth, info.framerate), (2, 2, 44100));
        assert!((info.duration - 1.0).abs() < 1e-9);
    }

    #[test]
    fn wave_format_extensible_with_odd_chunk() {
        let dir = std::env::temp_dir().join("wav-forge-wavinfo");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("extensible.wav");
        write_extensible(&p);
        let (ch, sw, fr, nf) = read_wav_header(&p).unwrap();
        assert_eq!((ch, sw, fr, nf), (2, 2, 48000, 4800));
        assert_eq!(secs_to_hms(nf as f64 / fr as f64), "0:00.10");
    }

    #[test]
    fn an_empty_file_is_not_a_wav() {
        let dir = std::env::temp_dir().join("wav-forge-wavinfo");
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.wav");
        std::fs::write(&empty, b"").unwrap();
        assert!(get_wav_info(&empty).is_err());
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
    }

    #[test]
    fn garbage_and_truncated_files() {
        let dir = std::env::temp_dir().join("wav-forge-wavinfo");
        std::fs::create_dir_all(&dir).unwrap();
        let junk = dir.join("junk.wav");
        std::fs::write(&junk, b"this is not a wav file at all").unwrap();
        assert_eq!(get_wav_info(&junk).unwrap_err(), "Not a valid WAV file");

        let short = dir.join("short.wav");
        std::fs::write(&short, b"RIFF\x00\x00\x00\x00WAVE").unwrap();
        assert!(get_wav_info(&short).is_err());

        let bad_tag = dir.join("tag.wav");
        let mut f = std::fs::File::create(&bad_tag).unwrap();
        f.write_all(b"RIFF\x40\x00\x00\x00WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&7u16.to_le_bytes()).unwrap(); // not PCM/IEEE/EXTENSIBLE
        f.write_all(&vec![0u8; 30]).unwrap();
        assert_eq!(
            read_wav_header(&bad_tag).unwrap_err(),
            "Unsupported WAV format tag: 7"
        );
    }
}
