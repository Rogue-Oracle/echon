//! Live audio levels for the full-screen player (VU meters and spectrum analyser).
//! The numbers come from `echon_audio::meter`, which the audio callbacks feed.

use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Levels {
    left_rms: f32,
    right_rms: f32,
    left_peak: f32,
    right_peak: f32,
    bands: Vec<f32>,
}

/// `bands` = how many spectrum bars (8 to 128). All zeros while nothing plays.
#[tauri::command(async)]
pub fn audio_levels(bands: Option<usize>) -> Levels {
    let l = echon_audio::meter::read(bands.unwrap_or(48));
    Levels { left_rms: l.left_rms, right_rms: l.right_rms, left_peak: l.left_peak, right_peak: l.right_peak, bands: l.bands }
}
