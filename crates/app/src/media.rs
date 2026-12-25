//! Operating-system media controls: keyboard media keys, headset buttons and the
//! Windows volume / lock-screen overlay (SMTC on Windows, MPRIS on Linux,
//! Now Playing on macOS). Runs on its own thread so a failure here can never
//! affect playback.

use crate::AppState;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;
use tauri::{AppHandle, Manager};

pub enum MediaMsg {
    Track { title: String, artist: String, album: String, duration_ms: Option<u64> },
    Playing { pos_ms: u64 },
    Paused { pos_ms: u64 },
    Stopped,
}

/// `hwnd` is the native window handle (Windows only), as an integer.
pub fn start(app: AppHandle, hwnd: Option<usize>) -> Sender<MediaMsg> {
    let (tx, rx) = channel::<MediaMsg>();
    let spawned = std::thread::Builder::new().name("echon-media".into()).spawn(move || {
        let config = PlatformConfig {
            dbus_name: "echon_player",
            display_name: "Echon",
            hwnd: hwnd.map(|h| h as *mut std::ffi::c_void),
        };
        let mut controls = match MediaControls::new(config) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("media keys unavailable: {e:?}");
                return;
            }
        };
        let handle = app.clone();
        let attached = controls.attach(move |event: MediaControlEvent| {
            let state = handle.state::<AppState>();
            match event {
                MediaControlEvent::Play => state.player.resume(),
                MediaControlEvent::Pause => state.player.pause(),
                MediaControlEvent::Toggle => state.player.toggle_pause(),
                MediaControlEvent::Next => state.player.next(),
                MediaControlEvent::Previous => state.player.prev(),
                MediaControlEvent::Stop => state.player.stop(),
                _ => {}
            }
        });
        if let Err(e) = attached {
            eprintln!("media keys could not attach: {e:?}");
            return;
        }

        while let Ok(msg) = rx.recv() {
            match msg {
                MediaMsg::Track { title, artist, album, duration_ms } => {
                    let _ = controls.set_metadata(MediaMetadata {
                        title: Some(&title),
                        artist: Some(&artist),
                        album: Some(&album),
                        cover_url: None,
                        duration: duration_ms.map(Duration::from_millis),
                    });
                    let _ = controls.set_playback(MediaPlayback::Playing {
                        progress: Some(MediaPosition(Duration::ZERO)),
                    });
                }
                MediaMsg::Playing { pos_ms } => {
                    let _ = controls.set_playback(MediaPlayback::Playing {
                        progress: Some(MediaPosition(Duration::from_millis(pos_ms))),
                    });
                }
                MediaMsg::Paused { pos_ms } => {
                    let _ = controls.set_playback(MediaPlayback::Paused {
                        progress: Some(MediaPosition(Duration::from_millis(pos_ms))),
                    });
                }
                MediaMsg::Stopped => {
                    let _ = controls.set_playback(MediaPlayback::Stopped);
                }
            }
        }
    });
    if let Err(e) = spawned {
        eprintln!("could not start media thread: {e}");
    }
    tx
}
