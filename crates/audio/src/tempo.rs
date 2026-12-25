//! Tempo and loudness of a song, by listening to a short piece of it once.
//!
//! Used for the "Late night" mix: a slow, calm song is one with a low tempo and a low level, or
//! one without a clear beat that is quiet (ambient, many ballads). The result is three small whole
//! numbers per song (see `echon_core::tempo`).
//!
//! How it works (kept simple on purpose; roughly 0.1 to 0.3 s of CPU per song):
//!   1. decode 30 s from the middle of the song, mix to mono, average down to about 11 kHz
//!   2. loudness per short slice (128 samples, about 12 ms) -> the "level" in dB
//!   3. the rises of the loudness curve are the onsets; their autocorrelation shows how often the
//!      pulse repeats, searched between 55 and 190 beats per minute
//!   4. when a pulse at half the lag is almost as strong, the faster one is used (so a slow song
//!      is not mistaken for half its real tempo)
//!   5. "pulse" is how strong that repeat is compared with the onsets overall, 0 to 100

use crate::decode::{open, Opened};
use anyhow::Result;
use std::path::Path;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{SeekMode, SeekTo};
use symphonia::core::units::Time;

/// Seconds of audio that are listened to.
const LISTEN_SECS: f64 = 30.0;
const FRAME: usize = 128;
const TARGET_RATE: f64 = 11025.0;
const MIN_BPM: f64 = 55.0;
const MAX_BPM: f64 = 190.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Analysis {
    /// 0 = nothing usable (silence, or too short)
    pub bpm: i64,
    /// average loudness in dB (mean-square, so about -8 very loud ... -30 very quiet)
    pub level: i64,
    /// 0 to 100
    pub pulse: i64,
}

/// Collects mono samples and turns them into the numbers above.
pub struct Analyzer {
    decim: usize,
    rate: f64,
    dec_sum: f32,
    dec_n: usize,
    fr_sum: f64,
    fr_n: usize,
    energies: Vec<f64>,
}

impl Analyzer {
    pub fn new(sample_rate: u32) -> Self {
        let decim = ((sample_rate as f64 / TARGET_RATE).round() as usize).max(1);
        Analyzer { decim, rate: sample_rate as f64, dec_sum: 0.0, dec_n: 0, fr_sum: 0.0, fr_n: 0, energies: Vec::new() }
    }

    pub fn push(&mut self, mono: f32) {
        self.dec_sum += mono;
        self.dec_n += 1;
        if self.dec_n < self.decim {
            return;
        }
        let y = (self.dec_sum / self.decim as f32) as f64;
        self.dec_sum = 0.0;
        self.dec_n = 0;
        self.fr_sum += y * y;
        self.fr_n += 1;
        if self.fr_n == FRAME {
            self.energies.push(self.fr_sum / FRAME as f64);
            self.fr_sum = 0.0;
            self.fr_n = 0;
        }
    }

    pub fn finish(self) -> Analysis {
        let e = &self.energies;
        let n_frames = e.len();
        let none = Analysis { bpm: 0, level: -90, pulse: 0 };
        if n_frames < 400 {
            return none; // under about 5 seconds
        }
        let mean_e = e.iter().sum::<f64>() / n_frames as f64;
        let level = 10.0 * (mean_e + 1e-12).log10();
        if level < -60.0 {
            return Analysis { bpm: 0, level: level.round() as i64, pulse: 0 };
        }
        let fps = (self.rate / self.decim as f64) / FRAME as f64;

        // onsets: rises of the log loudness, minus their local average
        let env: Vec<f64> = e.iter().map(|v| (1e-6 + v).ln()).collect();
        let raw: Vec<f64> = env.windows(2).map(|w| (w[1] - w[0]).max(0.0)).collect();
        let n = raw.len();
        let half = 21usize;
        let mut prefix = vec![0.0f64; n + 1];
        for i in 0..n {
            prefix[i + 1] = prefix[i] + raw[i];
        }
        let on: Vec<f64> = (0..n)
            .map(|i| {
                let a = i.saturating_sub(half);
                let b = (i + half + 1).min(n);
                let avg = (prefix[b] - prefix[a]) / 43.0;
                (raw[i] - avg).max(0.0)
            })
            .collect();

        let lo = (fps * 60.0 / MAX_BPM).ceil() as usize;
        let hi = (fps * 60.0 / MIN_BPM).floor() as usize;
        if lo < 2 || hi + 2 >= n / 2 {
            return none;
        }
        let r0 = on.iter().map(|v| v * v).sum::<f64>() / n as f64 + 1e-12;
        let from = (lo / 2).max(1);
        let to = hi + 2;
        let mut rr = vec![0.0f64; to + 1];
        for (lag, slot) in rr.iter_mut().enumerate().take(to + 1).skip(from) {
            let mut acc = 0.0;
            for i in 0..n - lag {
                acc += on[i] * on[i + lag];
            }
            *slot = acc / (n - lag) as f64;
        }

        // the strongest lag, with a mild preference for tempos near 120
        let mut best = lo;
        let mut best_score = -1.0f64;
        for lag in lo..=hi {
            let bpm = 60.0 * fps / lag as f64;
            let score = rr[lag] * (-0.5 * (bpm / 120.0).log2().powi(2)).exp();
            if score > best_score {
                best_score = score;
                best = lag;
            }
        }
        // prefer the faster pulse when it is nearly as strong
        while best / 2 >= lo {
            let centre = best / 2;
            let c = (centre.saturating_sub(1)..=centre + 1).max_by(|a, b| rr[*a].partial_cmp(&rr[*b]).unwrap_or(std::cmp::Ordering::Equal)).unwrap_or(centre);
            if rr[c] >= 0.9 * rr[best] {
                best = c;
            } else {
                break;
            }
        }
        let bpm = (60.0 * fps / best as f64).round() as i64;
        let pulse = ((rr[best] / r0) * 100.0).round().clamp(0.0, 100.0) as i64;
        Analysis { bpm, level: level.round() as i64, pulse }
    }
}

/// Listens to a piece of the file. `duration_ms` (from the library) decides where to start:
/// 30 s in when the song is long enough, otherwise from the beginning.
pub fn analyze_file(path: &Path, duration_ms: Option<u64>) -> Result<Analysis> {
    let Opened { mut format, mut decoder, track_id, rate, channels, .. } = open(path)?;
    let start_ms = match duration_ms {
        Some(d) if d > 90_000 => 30_000,
        _ => 0,
    };
    if start_ms > 0 {
        let seek = format.seek(
            SeekMode::Coarse,
            SeekTo::Time { time: Time::new(start_ms / 1000, (start_ms % 1000) as f64 / 1000.0), track_id: Some(track_id) },
        );
        if seek.is_ok() {
            decoder.reset();
        }
    }
    let ch = channels.max(1) as usize;
    let want_frames = (rate as f64 * LISTEN_SECS) as usize;
    let mut an = Analyzer::new(rate);
    let mut got = 0usize;
    let mut sbuf: Option<(SampleBuffer<f32>, usize)> = None;
    while got < want_frames {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) | Err(SymError::IoError(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        let spec = *decoded.spec();
        let cap = decoded.capacity();
        if sbuf.as_ref().map_or(true, |(_, c)| *c < cap) {
            sbuf = Some((SampleBuffer::<f32>::new(cap as u64, spec), cap));
        }
        let (sb, _) = sbuf.as_mut().unwrap();
        sb.copy_interleaved_ref(decoded);
        for frame in sb.samples().chunks(ch) {
            let m: f32 = frame.iter().sum::<f32>() / frame.len() as f32;
            an.push(m);
        }
        got += sb.samples().len() / ch;
    }
    Ok(an.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A repeating thump at `bpm` over a little deterministic noise.
    fn thumps(bpm: f64, secs: f64, noise: f32, sr: u32) -> Vec<f32> {
        let n = (sr as f64 * secs) as usize;
        let mut x = vec![0.0f32; n];
        let mut seed = 12345u32;
        for v in x.iter_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = ((seed >> 8) as f32 / 8_388_608.0 - 1.0) * noise;
        }
        let step = 60.0 / bpm;
        let mut k = 0.0;
        while k * step < secs - 0.2 {
            let t0 = (k * step * sr as f64) as usize;
            for i in 0..(0.12 * sr as f64) as usize {
                let t = i as f64 / sr as f64;
                let f = 80.0 + 60.0 * (-t * 30.0).exp();
                x[t0 + i] += ((2.0 * std::f64::consts::PI * f * t).sin() * (-t * 25.0).exp() * 0.9) as f32;
            }
            k += 1.0;
        }
        x
    }

    fn run(x: &[f32], sr: u32) -> Analysis {
        let mut a = Analyzer::new(sr);
        for s in x {
            a.push(*s);
        }
        a.finish()
    }

    #[test]
    fn finds_the_tempo_of_steady_beats() {
        for bpm in [66.0, 75.0, 120.0, 140.0] {
            let r = run(&thumps(bpm, 25.0, 0.05, 44_100), 44_100);
            assert!((r.bpm as f64 - bpm).abs() <= 2.0, "wanted {bpm}, got {r:?}");
            assert!(r.pulse >= 50, "{r:?}");
        }
    }

    #[test]
    fn silence_and_short_clips_give_nothing() {
        assert_eq!(run(&vec![0.0; 44_100 * 20], 44_100).bpm, 0);
        assert_eq!(run(&thumps(100.0, 2.0, 0.05, 44_100), 44_100).bpm, 0);
    }

    #[test]
    fn noise_has_a_weak_pulse() {
        let mut seed = 99u32;
        let x: Vec<f32> = (0..44_100 * 20)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                ((seed >> 8) as f32 / 8_388_608.0 - 1.0) * 0.3
            })
            .collect();
        assert!(run(&x, 44_100).pulse < 50);
    }
}
