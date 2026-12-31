//! The feeder thread: decodes the queue, converts it to the stream format and
//! writes it into the ring buffer that the realtime callback drains. Because it
//! keeps decoding the next track while the previous one is still audible,
//! playback is gapless whenever the stream format does not have to change.

use crate::decode::{open_preloaded as open, Opened};
use crate::output::OutputCaps;
use crate::{Event, QueueItem, REPEAT_ALL, REPEAT_ONE, RG_ALBUM, RG_TRACK};
use anyhow::Result;
use ringbuf::{
    traits::{Observer, Producer},
    HeapProd,
};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{SeekMode, SeekTo};
use symphonia::core::units::Time;

/// Marks where a track starts inside the stream of samples.
#[derive(Debug, Clone)]
pub struct Boundary {
    pub start_sample: u64,
    pub uid: u64,
    pub offset_ms: u64,
    pub src_rate: u32,
    pub src_channels: u16,
    pub src_bits: Option<u32>,
    pub resampled: bool,
    pub remapped: bool,
    pub gain_db: Option<f32>,
}

pub enum FeederExit {
    /// The whole queue has been decoded and played out.
    Finished,
    Cancelled,
    /// The next track needs a different stream format; reopen the device at this index.
    NeedsReopen(u64),
}

pub struct Feeder {
    /// Shared with the engine: edits (reorder, insert, remove) are seen immediately.
    pub queue: Arc<Mutex<Vec<QueueItem>>>,
    pub start_uid: u64,
    pub start_ms: u64,
    pub out_rate: u32,
    pub out_channels: u16,
    pub caps: Arc<OutputCaps>,
    /// In exclusive mode: (rate, channels, bits) of the song the stream was opened for.
    pub exclusive_source: Option<(u32, u16, u32)>,
    pub prod: HeapProd<f32>,
    pub cancel: Arc<AtomicBool>,
    pub boundaries: Arc<Mutex<VecDeque<Boundary>>>,
    /// RG_OFF / RG_TRACK / RG_ALBUM
    pub replaygain: Arc<AtomicU8>,
    pub repeat: Arc<AtomicU8>,
    pub events: Sender<Event>,
    /// Wait for the ring to empty before returning (tests turn this off).
    pub drain_at_end: bool,
    pub pushed_samples: u64,
}

struct Rs {
    r: SincFixedIn<f64>,
    inbuf: Vec<Vec<f64>>,
    total_in: u64,
    emitted: u64,
    ratio: f64,
}

impl Rs {
    fn new(src: u32, out: u32, ch: usize) -> Result<Self> {
        let ratio = out as f64 / src as f64;
        let params = SincInterpolationParameters {
            sinc_len: 256,
            f_cutoff: 0.95,
            oversampling_factor: 256,
            interpolation: SincInterpolationType::Linear,
            window: WindowFunction::BlackmanHarris2,
        };
        let r = SincFixedIn::<f64>::new(ratio, 2.0, params, 1024, ch)?;
        Ok(Rs { r, inbuf: vec![Vec::new(); ch], total_in: 0, emitted: 0, ratio })
    }
}

/// Convert interleaved `src_ch` audio to interleaved `out_ch` audio.
pub fn remap_channels(src: &[f32], src_ch: usize, out_ch: usize, out: &mut Vec<f32>) {
    out.clear();
    if src_ch == out_ch {
        out.extend_from_slice(src);
    } else if src_ch == 1 {
        for &s in src {
            for _ in 0..out_ch {
                out.push(s);
            }
        }
    } else if out_ch == 1 {
        for frame in src.chunks_exact(src_ch) {
            out.push(frame.iter().sum::<f32>() / src_ch as f32);
        }
    } else {
        for frame in src.chunks_exact(src_ch) {
            for c in 0..out_ch {
                out.push(if c < src_ch { frame[c] } else { 0.0 });
            }
        }
    }
}

/// (rate, channels, bits) of a song, worked out the same way the engine does when opening it.
pub(crate) fn source_format(it: &QueueItem) -> Option<(u32, u16, u32)> {
    let known = it.bit_depth.map(|b| b as u32);
    match (it.sample_rate, it.channels, known) {
        (Some(r), Some(c), Some(b)) => Some((r, c, b)),
        _ => {
            let (r, c, probed) = crate::decode::probe_info(&it.path).ok()?;
            Some((it.sample_rate.unwrap_or(r), it.channels.unwrap_or(c), known.or(probed).unwrap_or(24)))
        }
    }
}

impl Feeder {
    pub fn run(mut self) -> (FeederExit, HeapProd<f32>) {
        crate::exclusive::boost_thread();
        let exit = self.run_inner();
        (exit, self.prod)
    }

    fn run_inner(&mut self) -> FeederExit {
        let mut uid = self.start_uid;
        let mut offset = self.start_ms;
        let mut failures = 0usize;
        let mut hint_pos = 0usize; // where the last track sat in the queue
        loop {
            if self.cancel.load(Ordering::Acquire) {
                return FeederExit::Cancelled;
            }
            let item = {
                let q = self.queue.lock().unwrap();
                match q.iter().position(|i| i.uid == uid) {
                    Some(p) => {
                        hint_pos = p;
                        q[p].clone()
                    }
                    None => return FeederExit::Finished, // removed from the queue
                }
            };
            let mut failed = false;
            match self.decode_track(&item, uid, offset) {
                Ok(true) => failures = 0,
                Ok(false) => return FeederExit::Cancelled,
                Err(e) => {
                    failed = true;
                    failures += 1;
                    let _ = self
                        .events
                        .send(Event::Error(format!("{}: {e:#}", item.path.display())));
                }
            }
            // Every track in a row failed: stop instead of spinning forever.
            let qlen = self.queue.lock().unwrap().len();
            if failures >= qlen.max(1) {
                if self.drain_at_end && !self.drain() {
                    return FeederExit::Cancelled;
                }
                return FeederExit::Finished;
            }
            offset = 0;

            // Do not commit to the next song until the end of this one is close,
            // so queue edits made meanwhile (reorder, play next, remove) take
            // effect without interrupting the sound.
            if self.drain_at_end && !self.wait_low_water() {
                return FeederExit::Cancelled;
            }

            let repeat = self.repeat.load(Ordering::Relaxed);
            let next: Option<QueueItem> = {
                let q = self.queue.lock().unwrap();
                let n = q.len();
                let idx = match q.iter().position(|i| i.uid == uid) {
                    Some(p) if repeat == REPEAT_ONE && !failed => p,
                    Some(p) => p + 1,
                    None => hint_pos, // finished song was removed: take what now sits in its place
                };
                let idx = if idx >= n {
                    if repeat == REPEAT_ALL && n > 0 {
                        0
                    } else {
                        n
                    }
                } else {
                    idx
                };
                q.get(idx).cloned()
            };
            let Some(next) = next else {
                if self.drain_at_end && !self.drain() {
                    return FeederExit::Cancelled;
                }
                return FeederExit::Finished;
            };
            uid = next.uid;
            // Exclusive mode: any change of source format is negotiated with the device again
            // (the shared-mode list in `caps` says nothing about what it takes exclusively).
            let reopen = match self.exclusive_source {
                Some(now) => source_format(&next).is_some_and(|f| f != now),
                None => self.next_format(&next).is_some_and(|(rate, ch)| {
                    (rate, ch) != (self.out_rate, self.out_channels) && self.caps.supports(rate, ch)
                }),
            };
            if reopen {
                    if self.drain_at_end && !self.drain() {
                        return FeederExit::Cancelled;
                    }
                    return FeederExit::NeedsReopen(uid);
            }
        }
    }

    fn next_format(&self, it: &QueueItem) -> Option<(u32, u16)> {
        match (it.sample_rate, it.channels) {
            (Some(r), Some(c)) => Some((r, c)),
            _ => crate::decode::probe_format(&it.path).ok(),
        }
    }

    /// Wait until less than ~0.6 s of audio is still buffered.
    fn wait_low_water(&mut self) -> bool {
        let limit = (self.out_rate as usize * self.out_channels as usize * 6) / 10;
        while self.prod.occupied_len() > limit {
            if self.cancel.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    fn drain(&mut self) -> bool {
        while self.prod.occupied_len() > 0 {
            if self.cancel.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Returns Ok(true) when the track ended, Ok(false) when cancelled.
    fn decode_track(&mut self, item: &QueueItem, uid: u64, start_ms: u64) -> Result<bool> {
        let Opened { mut format, mut decoder, track_id, rate: src_rate, channels: src_ch, bits } =
            open(&item.path)?;

        if start_ms > 0 {
            format.seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::new(start_ms / 1000, (start_ms % 1000) as f64 / 1000.0),
                    track_id: Some(track_id),
                },
            )?;
            decoder.reset();
        }

        let out_ch = self.out_channels as usize;
        // ReplayGain: track or album gain, never allowed to push the loudest
        // sample (the tagged peak) above full scale.
        let (rg_db, rg_peak) = match self.replaygain.load(Ordering::Relaxed) {
            RG_TRACK => (item.replaygain_track_db, item.track_peak),
            RG_ALBUM => (
                item.replaygain_album_db.or(item.replaygain_track_db),
                item.album_peak.or(item.track_peak),
            ),
            _ => (None, None),
        };
        let mut gain = rg_db.map(|g| 10f32.powf(g / 20.0)).unwrap_or(1.0);
        if let Some(p) = rg_peak {
            if p > 0.0 && gain * p > 1.0 {
                gain = 1.0 / p;
            }
        }
        let gain_db = rg_db.map(|_| 20.0 * gain.log10());
        let resampled = src_rate != self.out_rate;
        let remapped = src_ch != self.out_channels;

        self.boundaries.lock().unwrap().push_back(Boundary {
            start_sample: self.pushed_samples,
            uid,
            offset_ms: start_ms,
            src_rate,
            src_channels: src_ch,
            src_bits: bits,
            resampled,
            remapped,
            gain_db,
        });

        let mut rs = if resampled { Some(Rs::new(src_rate, self.out_rate, out_ch)?) } else { None };
        let mut sbuf: Option<(SampleBuffer<f32>, usize)> = None;
        let mut mapped: Vec<f32> = Vec::new();

        loop {
            if self.cancel.load(Ordering::Acquire) {
                return Ok(false);
            }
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
            let frames_cap = decoded.capacity();
            if sbuf.as_ref().map_or(true, |(_, cap)| *cap < frames_cap) {
                sbuf = Some((SampleBuffer::<f32>::new(frames_cap as u64, spec), frames_cap));
            }
            let (sb, _) = sbuf.as_mut().unwrap();
            sb.copy_interleaved_ref(decoded);

            let ch_in = spec.channels.count();
            remap_channels(sb.samples(), ch_in, out_ch, &mut mapped);
            if gain != 1.0 {
                for s in mapped.iter_mut() {
                    *s = (*s * gain).clamp(-1.0, 1.0);
                }
            }

            let ok = match rs.as_mut() {
                Some(rs) => self.feed_resampler(rs, &mapped, false)?,
                None => self.push(&mapped),
            };
            if !ok {
                return Ok(false);
            }
        }

        if let Some(rs) = rs.as_mut() {
            if !self.feed_resampler(rs, &[], true)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Blocking write into the ring. Returns false if cancelled.
    fn push(&mut self, data: &[f32]) -> bool {
        let mut off = 0;
        while off < data.len() {
            if self.cancel.load(Ordering::Acquire) {
                return false;
            }
            let n = self.prod.push_slice(&data[off..]);
            off += n;
            self.pushed_samples += n as u64;
            if n == 0 {
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        true
    }

    fn feed_resampler(&mut self, rs: &mut Rs, interleaved: &[f32], flush: bool) -> Result<bool> {
        let ch = rs.inbuf.len();
        for (i, &s) in interleaved.iter().enumerate() {
            rs.inbuf[i % ch].push(s as f64);
        }
        rs.total_in += (interleaved.len() / ch) as u64;

        loop {
            let need = rs.r.input_frames_next();
            if rs.inbuf[0].len() < need {
                break;
            }
            if !self.run_chunk(rs, need)? {
                return Ok(false);
            }
        }

        if flush {
            // Two zero-padded chunks push the last real samples (and the filter
            // delay) out; output is trimmed to the exact expected length.
            for _ in 0..2 {
                let need = rs.r.input_frames_next();
                for b in rs.inbuf.iter_mut() {
                    b.resize(need, 0.0);
                }
                if !self.run_chunk(rs, need)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn run_chunk(&mut self, rs: &mut Rs, need: usize) -> Result<bool> {
        let chunk: Vec<Vec<f64>> =
            rs.inbuf.iter_mut().map(|b| b.drain(..need).collect()).collect();
        let out = rs.r.process(&chunk, None)?;
        let frames = out[0].len();
        let expected = (rs.total_in as f64 * rs.ratio).ceil() as u64;
        let allowed = expected.saturating_sub(rs.emitted) as usize;
        let take = frames.min(allowed);
        let ch = out.len();
        let mut inter = Vec::with_capacity(take * ch);
        for f in 0..take {
            for c in 0..ch {
                inter.push(out[c][f] as f32);
            }
        }
        rs.emitted += take as u64;
        Ok(self.push(&inter))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::SampleFormat;
    use ringbuf::{traits::Split, HeapRb};
    use std::path::Path;
    use std::sync::mpsc::channel;

    fn write_wav(path: &Path, rate: u32, secs: u32) {
        let n = rate * secs;
        let data_len = n * 2;
        let mut d: Vec<u8> = Vec::new();
        d.extend(b"RIFF");
        d.extend((36 + data_len).to_le_bytes());
        d.extend(b"WAVEfmt ");
        d.extend(16u32.to_le_bytes());
        d.extend(1u16.to_le_bytes()); // PCM
        d.extend(1u16.to_le_bytes()); // mono
        d.extend(rate.to_le_bytes());
        d.extend((rate * 2).to_le_bytes());
        d.extend(2u16.to_le_bytes());
        d.extend(16u16.to_le_bytes());
        d.extend(b"data");
        d.extend(data_len.to_le_bytes());
        for i in 0..n {
            let t = i as f32 / rate as f32;
            let v = ((t * 440.0 * 2.0 * std::f32::consts::PI).sin() * 10000.0) as i16;
            d.extend(v.to_le_bytes());
        }
        std::fs::write(path, d).unwrap();
    }

    fn pushed_samples_for(out_rate: u32) -> usize {
        let path = std::env::temp_dir().join(format!("echon_test_{out_rate}.wav"));
        write_wav(&path, 44100, 1);
        let (prod, cons) = HeapRb::<f32>::new(400_000).split();
        let (tx, _rx) = channel();
        let feeder = Feeder {
            queue: Arc::new(Mutex::new(vec![QueueItem {
                uid: 1,
                path: path.clone(),
                title: "t".into(),
                artist: "a".into(),
                album: "al".into(),
                bit_depth: Some(16),
                duration_ms: Some(1000),
                sample_rate: Some(44100),
                channels: Some(1),
                replaygain_track_db: None,
                replaygain_album_db: None,
                track_peak: None,
                album_peak: None,
            }])),
            start_uid: 1,
            start_ms: 0,
            out_rate,
            out_channels: 2,
            exclusive_source: None,
            caps: Arc::new(OutputCaps {
                ranges: vec![],
                default_rate: 48000,
                default_channels: 2,
                default_format: SampleFormat::F32,
            }),
            prod,
            cancel: Arc::new(AtomicBool::new(false)),
            boundaries: Arc::new(Mutex::new(VecDeque::new())),
            replaygain: Arc::new(AtomicU8::new(0)),
            repeat: Arc::new(AtomicU8::new(0)),
            events: tx,
            drain_at_end: false,
            pushed_samples: 0,
        };
        let (exit, _prod) = feeder.run();
        assert!(matches!(exit, FeederExit::Finished));
        let n = cons.occupied_len();
        let _ = std::fs::remove_file(path);
        n
    }

    #[test]
    fn native_rate_is_passed_through_exactly() {
        // 1 s mono at 44.1 kHz -> stereo, no resampling: exactly 2 * 44100 samples.
        assert_eq!(pushed_samples_for(44100), 88200);
    }

    #[test]
    fn resampled_length_is_close_to_expected() {
        let n = pushed_samples_for(48000);
        assert!((95_000..=96_100).contains(&n), "got {n}");
    }

    #[test]
    fn remaps_channels() {
        let mut out = Vec::new();
        remap_channels(&[0.5, -0.5], 1, 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.5, -0.5]);
        remap_channels(&[1.0, 0.0, 0.5, 0.5], 2, 1, &mut out);
        assert_eq!(out, vec![0.5, 0.5]);
        remap_channels(&[1.0, 2.0], 2, 2, &mut out);
        assert_eq!(out, vec![1.0, 2.0]);
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn bit_depth_is_part_of_the_source_format() {
        let song = |rate, bits| QueueItem {
            uid: 1,
            path: "not-read.flac".into(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            sample_rate: Some(rate),
            channels: Some(2),
            bit_depth: Some(bits),
            duration_ms: None,
            replaygain_track_db: None,
            replaygain_album_db: None,
            track_peak: None,
            album_peak: None,
        };
        assert_ne!(source_format(&song(44_100, 16)), source_format(&song(44_100, 24)));
        assert_ne!(source_format(&song(44_100, 24)), source_format(&song(96_000, 24)));
        assert_eq!(source_format(&song(96_000, 24)), Some((96_000, 2, 24)));
    }
}
