//! Live levels for the full-screen player (VU meters and spectrum analyser).
//!
//! The realtime audio callbacks copy every sample they play into a small ring buffer with plain
//! atomic stores (no locks, no allocation), so the sound is never delayed by the visuals. The UI asks
//! for a snapshot about 30 times per second (`read`): peak and RMS level per channel, and the
//! spectrum worked out here (Hann window + FFT) on the caller's thread, not in the audio thread.
//!
//! The levels are taken before the volume slider, like the "pre-fader" meter of a mixing desk, so the
//! meters show the music itself and not where the volume knob is.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Frames kept (a power of two). 32768 frames = 0.17 s at 192 kHz.
const RING: usize = 32768;
const MASK: usize = RING - 1;
#[allow(clippy::declare_interior_mutable_const)]
const ZERO: AtomicU32 = AtomicU32::new(0);

static LEFT: [AtomicU32; RING] = [ZERO; RING];
static RIGHT: [AtomicU32; RING] = [ZERO; RING];
/// Total frames written so far (the ring position is this value modulo `RING`).
static WRITE: AtomicUsize = AtomicUsize::new(0);
static RATE: AtomicU32 = AtomicU32::new(44100);
/// Loudest sample since the last `read` (bit patterns of positive floats sort like the floats).
static PEAK_L: AtomicU32 = AtomicU32::new(0);
static PEAK_R: AtomicU32 = AtomicU32::new(0);
/// (frames written at the last read, when that value was first seen): tells paused / stopped from playing.
static LAST: Mutex<Option<(usize, Instant)>> = Mutex::new(None);

/// Tells the meter the sample rate of the stream that is playing.
pub fn set_rate(rate: u32) {
    RATE.store(rate.max(8000), Relaxed);
}

/// Used by the realtime callbacks: one per callback, `push` every sample played (interleaved), then `finish`.
pub struct Writer {
    channels: usize,
    chan: usize,
    frame: usize,
    base: usize,
    peak_l: f32,
    peak_r: f32,
}

impl Writer {
    pub fn new(channels: usize) -> Self {
        Writer { channels: channels.max(1), chan: 0, frame: 0, base: WRITE.load(Relaxed), peak_l: 0.0, peak_r: 0.0 }
    }

    #[inline]
    pub fn push(&mut self, v: f32) {
        if self.chan < 2 {
            let slot = self.base.wrapping_add(self.frame) & MASK;
            let a = v.abs();
            if self.chan == 0 {
                LEFT[slot].store(v.to_bits(), Relaxed);
                if a > self.peak_l {
                    self.peak_l = a;
                }
                if self.channels == 1 {
                    // mono: the same signal on both meters
                    RIGHT[slot].store(v.to_bits(), Relaxed);
                    if a > self.peak_r {
                        self.peak_r = a;
                    }
                }
            } else {
                RIGHT[slot].store(v.to_bits(), Relaxed);
                if a > self.peak_r {
                    self.peak_r = a;
                }
            }
        }
        self.chan += 1;
        if self.chan >= self.channels {
            self.chan = 0;
            self.frame += 1;
        }
    }

    pub fn finish(self) {
        PEAK_L.fetch_max(self.peak_l.to_bits(), Relaxed);
        PEAK_R.fetch_max(self.peak_r.to_bits(), Relaxed);
        WRITE.store(self.base.wrapping_add(self.frame), Relaxed);
    }
}

#[derive(Debug, Clone, Default)]
pub struct Levels {
    /// linear 0..1 (1.0 = full scale)
    pub left_rms: f32,
    pub right_rms: f32,
    pub left_peak: f32,
    pub right_peak: f32,
    /// 0..1 per band, low to high frequency
    pub bands: Vec<f32>,
}

/// FFT size for a sample rate: about 80 ms of audio, so the low notes get enough resolution.
fn fft_size(rate: u32) -> usize {
    let want = (rate as f64 * 0.08) as usize;
    want.next_power_of_two().clamp(2048, 16384)
}

fn band_edges(rate: u32) -> (f64, f64) {
    (32.0, (rate as f64 * 0.45).min(18000.0))
}

/// Centre frequency of a band (log spaced between 32 Hz and 18 kHz).
pub fn band_center(band: usize, bands: usize, rate: u32) -> f64 {
    let (lo, hi) = band_edges(rate);
    lo * (hi / lo).powf((band as f64 + 0.5) / bands.max(1) as f64)
}

/// In place radix-2 FFT (the length must be a power of two).
fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / len as f64;
        let (wi, wr) = ang.sin_cos();
        let half = len / 2;
        let mut i = 0usize;
        while i < n {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..half {
                let a = i + k;
                let b = a + half;
                let tr = re[b] as f64 * cr - im[b] as f64 * ci;
                let ti = re[b] as f64 * ci + im[b] as f64 * cr;
                re[b] = (re[a] as f64 - tr) as f32;
                im[b] = (im[a] as f64 - ti) as f32;
                re[a] = (re[a] as f64 + tr) as f32;
                im[a] = (im[a] as f64 + ti) as f32;
                let ncr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = ncr;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Peak, RMS and spectrum of what was played in the last moments. All zero while paused or stopped.
pub fn read(bands: usize) -> Levels {
    let bands = bands.clamp(8, 128);
    let pl = f32::from_bits(PEAK_L.swap(0, Relaxed));
    let pr = f32::from_bits(PEAK_R.swap(0, Relaxed));
    let w = WRITE.load(Relaxed);
    let moving = {
        let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let prev = *g;
        match prev {
            Some((lw, t)) if lw == w => t.elapsed() < Duration::from_millis(200),
            _ => {
                *g = Some((w, Instant::now()));
                true
            }
        }
    };
    if !moving || w == 0 {
        return Levels { bands: vec![0.0; bands], ..Default::default() };
    }
    let rate = RATE.load(Relaxed);
    let n = fft_size(rate);

    // the last n frames, oldest first
    let mut re = vec![0f32; n];
    let mut im = vec![0f32; n];
    let rms_n = ((rate as usize) / 20).clamp(512, n); // the last 50 ms
    let (mut sl, mut sr) = (0f64, 0f64);
    for i in 0..n {
        let slot = w.wrapping_sub(n - i) & MASK;
        let l = f32::from_bits(LEFT[slot].load(Relaxed));
        let r = f32::from_bits(RIGHT[slot].load(Relaxed));
        let l = if l.is_finite() { l } else { 0.0 };
        let r = if r.is_finite() { r } else { 0.0 };
        if i >= n - rms_n {
            sl += (l as f64) * (l as f64);
            sr += (r as f64) * (r as f64);
        }
        let hann = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n as f32 - 1.0)).cos();
        re[i] = (l + r) * 0.5 * hann;
    }
    fft(&mut re, &mut im);
    let half = n / 2;
    let mag: Vec<f32> = (0..half).map(|k| (re[k] * re[k] + im[k] * im[k]).sqrt()).collect();

    let (flo, fhi) = band_edges(rate);
    let per_bin = rate as f64 / n as f64;
    let mut out = Vec::with_capacity(bands);
    for b in 0..bands {
        let lo = flo * (fhi / flo).powf(b as f64 / bands as f64);
        let hi = flo * (fhi / flo).powf((b as f64 + 1.0) / bands as f64);
        let (klo, khi) = (lo / per_bin, hi / per_bin);
        let m = if khi - klo < 1.0 {
            // narrower than one bin: interpolate between the two nearest bins
            let kc = ((klo + khi) / 2.0).clamp(0.0, (half - 2) as f64);
            let k0 = kc.floor() as usize;
            let f = (kc - k0 as f64) as f32;
            mag[k0] * (1.0 - f) + mag[k0 + 1] * f
        } else {
            let a = (klo.ceil() as usize).clamp(1, half - 1);
            let z = (khi.floor() as usize).clamp(a, half - 1);
            mag[a..=z].iter().cloned().fold(0.0f32, f32::max)
        };
        // 4 * |X| / N is the amplitude of a sine (1.0 = full scale) after the Hann window
        let amp = 4.0 * m / n as f32;
        let fc = band_center(b, bands, rate);
        // +3.5 dB per octave: music falls off towards the treble, the picture should not
        let db = 20.0 * (amp + 1e-9).log10() + 3.5 * (fc / 1000.0).log2() as f32;
        let v = ((db + 72.0) / 58.0).clamp(0.0, 1.0);
        out.push((v * 1000.0).round() / 1000.0);
    }
    Levels {
        left_rms: (sl / rms_n as f64).sqrt() as f32,
        right_rms: (sr / rms_n as f64).sqrt() as f32,
        left_peak: pl,
        right_peak: pr,
        bands: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_lights_the_band_it_is_in() {
        set_rate(48000);
        let mut wr = Writer::new(2);
        for i in 0..20000 {
            let t = i as f32 / 48000.0;
            let v = (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 0.5;
            wr.push(v);
            wr.push(v * 0.5);
        }
        wr.finish();
        let l = read(48);
        assert_eq!(l.bands.len(), 48);
        let top = l.bands.iter().enumerate().max_by(|a, b| a.1.partial_cmp(b.1).unwrap()).unwrap().0;
        let f = band_center(top, 48, 48000);
        assert!((800.0..1250.0).contains(&f), "loudest band is at {f} Hz");
        assert!(l.left_peak > 0.45 && l.left_peak <= 0.5001, "peak {}", l.left_peak);
        assert!(l.right_peak < l.left_peak);
        assert!(l.left_rms > 0.3 && l.left_rms < 0.4, "rms {}", l.left_rms);
    }
}
