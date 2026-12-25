//! echon-audio: decoding, resampling and output for the Echon player.
//!
//! Layout:
//!   decode  - symphonia wrapper (open a file, probe its format)
//!   feeder  - background thread: decode -> remap/gain/resample -> ring buffer (gapless)
//!   output  - cpal device discovery, format selection, the realtime callback
//!   engine  - the control thread behind `Player`

pub mod decode;
pub mod engine;
pub mod exclusive;
pub mod feeder;
pub mod meter;
pub mod output;
pub mod tempo;

pub use engine::{Player, Settings};

use std::path::PathBuf;

/// One entry of the play queue. Rate/channels/duration come from the library
/// index when known; otherwise the engine probes the file.
#[derive(Debug, Clone)]
pub struct QueueItem {
    /// Unique id of this queue entry (the UI generates it), so the queue can be
    /// reordered while playing without the engine losing track of songs.
    pub uid: u64,
    pub path: PathBuf,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_ms: Option<u64>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bit_depth: Option<u8>,
    pub replaygain_track_db: Option<f32>,
    pub replaygain_album_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_peak: Option<f32>,
}

/// Repeat modes for `Player::set_repeat`.
pub const REPEAT_OFF: u8 = 0;
pub const REPEAT_ALL: u8 = 1;
pub const REPEAT_ONE: u8 = 2;

/// ReplayGain modes for `Player::set_replaygain_mode`.
pub const RG_OFF: u8 = 0;
pub const RG_TRACK: u8 = 1;
pub const RG_ALBUM: u8 = 2;

/// What happens to the audio between the file and the sound device.
#[derive(Debug, Clone)]
pub struct SignalPath {
    pub source: String,
    /// Empty means the samples reach the device API unmodified.
    pub processing: Vec<String>,
    pub output: String,
    pub transparent: bool,
    /// Exclusive output with nothing changing the samples on their way to the DAC.
    pub bit_perfect: bool,
}

impl SignalPath {
    pub fn describe(&self) -> String {
        let mut s = self.source.clone();
        for p in &self.processing {
            s.push_str(" -> ");
            s.push_str(p);
        }
        s.push_str(" -> ");
        s.push_str(&self.output);
        if self.bit_perfect {
            s.push_str("  [bit-perfect]");
        } else if self.transparent {
            s.push_str("  [unmodified]");
        }
        s
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    TrackStarted {
        uid: u64,
        signal: SignalPath,
        title: String,
        artist: String,
        album: String,
        duration_ms: Option<u64>,
    },
    /// Same track, but the path changed (output device switched, volume, ...).
    SignalChanged(SignalPath),
    Position { uid: u64, position_ms: u64, duration_ms: Option<u64> },
    Paused(bool),
    /// A message for the user that is not an error (e.g. exclusive mode not available).
    Notice(String),
    Stopped,
    QueueEnded,
    Error(String),
}

/// Parse a ReplayGain tag value such as "-6.54 dB" or "+3.2dB".
pub fn parse_gain_db(s: &str) -> Option<f32> {
    let t = s.trim();
    let t = t
        .strip_suffix("dB")
        .or_else(|| t.strip_suffix("DB"))
        .or_else(|| t.strip_suffix("db"))
        .unwrap_or(t);
    t.trim().parse::<f32>().ok().filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_replaygain() {
        assert_eq!(parse_gain_db("-6.54 dB"), Some(-6.54));
        assert_eq!(parse_gain_db("+3.2dB"), Some(3.2));
        assert_eq!(parse_gain_db("  0.00 DB "), Some(0.0));
        assert_eq!(parse_gain_db("loud"), None);
    }
}
