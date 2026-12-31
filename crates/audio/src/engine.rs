//! The engine thread behind `Player`. It owns the cpal device and stream
//! (cpal streams are not `Send`), runs the feeder, tracks what is audible,
//! follows the system default output device and reports events.

use crate::decode;
use crate::feeder::{Boundary, Feeder, FeederExit};
use crate::exclusive::{self, ExFormat};
use crate::output::{
    default_device_name, find_device, open_stream, select_format, OutFormat, OutputCaps, Shared,
};
use crate::{Event, QueueItem, SignalPath, REPEAT_ALL};
use anyhow::{anyhow, Result};
use cpal::traits::DeviceTrait;
use cpal::SampleFormat;
use ringbuf::{traits::Split, HeapProd, HeapRb};
use std::any::Any;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Settings {
    /// Output device name (see `list_output_devices`); None = follow the system default.
    pub device: Option<String>,
    /// RG_OFF / RG_TRACK / RG_ALBUM
    pub replaygain_mode: u8,
    pub volume: f32,
    /// WASAPI exclusive mode (bit-perfect) when the device allows it.
    pub exclusive: bool,
    /// Ignore the volume slider so the signal stays untouched (use the amp/DAC volume).
    pub lock_volume: bool,
    /// Exclusive-mode buffer length in milliseconds.
    pub buffer_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            device: None,
            replaygain_mode: 0,
            volume: 1.0,
            exclusive: false,
            lock_volume: false,
            buffer_ms: 20,
        }
    }
}

enum Cmd {
    Play(Vec<QueueItem>, usize),
    Load(Vec<QueueItem>, usize, u64),
    /// Queue edits that never interrupt the sound.
    QueueInsert { after_uid: Option<u64>, item: QueueItem },
    QueueRemove(u64),
    QueueOrder(Vec<u64>),
    Pause,
    Resume,
    Toggle,
    Stop,
    Next,
    Prev,
    Seek(u64),
    SetVolume(f32),
    SetReplayGainMode(u8),
    SetExclusive(bool),
    SetLockVolume(bool),
    SetBufferMs(u32),
    SetRepeat(u8),
    SetDevice(Option<String>),
    Quit,
}

/// Handle to the audio engine. Cheap commands, no blocking on audio work.
pub struct Player {
    tx: Sender<Cmd>,
    signal: Arc<Mutex<Option<SignalPath>>>,
    handle: Option<JoinHandle<()>>,
}

impl Player {
    pub fn spawn(settings: Settings) -> (Player, Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let (etx, erx) = mpsc::channel();
        let signal = Arc::new(Mutex::new(None));
        let sig2 = signal.clone();
        let handle = thread::Builder::new()
            .name("echon-engine".into())
            .spawn(move || Engine::new(settings, etx, sig2).run(rx))
            .expect("failed to start audio engine thread");
        (Player { tx, signal, handle: Some(handle) }, erx)
    }

    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    pub fn play(&self, queue: Vec<QueueItem>, index: usize) {
        self.send(Cmd::Play(queue, index));
    }
    /// Insert a song after the entry `after_uid` (None = at the front). Playback is not interrupted.
    /// Puts a queue back without playing it: Play starts at `index`, `ms` into the song.
    pub fn load(&self, queue: Vec<QueueItem>, index: usize, ms: u64) {
        self.send(Cmd::Load(queue, index, ms));
    }
    pub fn queue_insert(&self, after_uid: Option<u64>, item: QueueItem) {
        self.send(Cmd::QueueInsert { after_uid, item });
    }
    /// Remove an entry (the one playing right now cannot be removed).
    pub fn queue_remove(&self, uid: u64) {
        self.send(Cmd::QueueRemove(uid));
    }
    /// Put the queue in this order (shuffle, drag and drop). Playback is not interrupted.
    pub fn queue_order(&self, uids: Vec<u64>) {
        self.send(Cmd::QueueOrder(uids));
    }
    pub fn pause(&self) {
        self.send(Cmd::Pause);
    }
    pub fn resume(&self) {
        self.send(Cmd::Resume);
    }
    pub fn toggle_pause(&self) {
        self.send(Cmd::Toggle);
    }
    pub fn stop(&self) {
        self.send(Cmd::Stop);
    }
    pub fn next(&self) {
        self.send(Cmd::Next);
    }
    pub fn prev(&self) {
        self.send(Cmd::Prev);
    }
    pub fn seek_ms(&self, ms: u64) {
        self.send(Cmd::Seek(ms));
    }
    /// 0.0 ..= 1.0. Anything but 1.0 means the signal is no longer bit-exact.
    pub fn set_volume(&self, v: f32) {
        self.send(Cmd::SetVolume(v));
    }
    /// `RG_OFF`, `RG_TRACK` or `RG_ALBUM`. Applies from the next track that starts decoding.
    pub fn set_replaygain_mode(&self, mode: u8) {
        self.send(Cmd::SetReplayGainMode(mode));
    }
    /// Bit-perfect WASAPI exclusive output (Windows). Falls back to shared mode
    /// with a notice when the device does not allow it.
    pub fn set_exclusive(&self, on: bool) {
        self.send(Cmd::SetExclusive(on));
    }
    /// Keep the signal untouched: the volume slider is ignored while locked.
    pub fn set_lock_volume(&self, on: bool) {
        self.send(Cmd::SetLockVolume(on));
    }
    pub fn set_buffer_ms(&self, ms: u32) {
        self.send(Cmd::SetBufferMs(ms));
    }
    /// `REPEAT_OFF`, `REPEAT_ALL` or `REPEAT_ONE`.
    pub fn set_repeat(&self, mode: u8) {
        self.send(Cmd::SetRepeat(mode));
    }
    /// None = follow the system default device (switches when Windows switches).
    pub fn set_device(&self, name: Option<String>) {
        self.send(Cmd::SetDevice(name));
    }
    pub fn signal_path(&self) -> Option<SignalPath> {
        self.signal.lock().unwrap().clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Running {
    handle: JoinHandle<(FeederExit, HeapProd<f32>)>,
    cancel: Arc<AtomicBool>,
}

struct Session {
    _backend: Box<dyn Any>,
    out: OutFormat,
    shared: Arc<Shared>,
    boundaries: Arc<Mutex<VecDeque<Boundary>>>,
    feeder: Option<Running>,
    prod: Option<HeapProd<f32>>,
}

struct Engine {
    device_name_wanted: Option<String>,
    device: Option<cpal::Device>,
    device_name: String,
    caps: Option<Arc<OutputCaps>>,
    volume: f32,
    paused: bool,
    replaygain: Arc<AtomicU8>,
    repeat: Arc<AtomicU8>,
    exclusive: bool,
    lock_volume: bool,
    buffer_ms: u32,
    last_notice: Option<String>,
    ex_cache: Option<((String, u32, u16, u32), std::result::Result<ExFormat, String>)>,
    events: Sender<Event>,
    signal: Arc<Mutex<Option<SignalPath>>>,
    queue: Arc<Mutex<Vec<QueueItem>>>,
    /// uid of the song that is audible now
    cur_uid: u64,
    /// Set while a restored queue waits for Play.
    resume_ms: Option<u64>,
    cur_item: Option<QueueItem>,
    announced: Option<u64>,
    cur_boundary: Option<Boundary>,
    last_sig: Option<String>,
    last_pos_ms: u64,
    last_dev_check: Instant,
    last_recover: Option<Instant>,
    session: Option<Session>,
}

fn khz(r: u32) -> String {
    if r % 1000 == 0 {
        format!("{}", r / 1000)
    } else {
        format!("{:.1}", r as f64 / 1000.0)
    }
}

fn chan_name(c: u16) -> String {
    match c {
        1 => "mono".into(),
        2 => "stereo".into(),
        n => format!("{n}ch"),
    }
}

impl Engine {
    fn new(settings: Settings, events: Sender<Event>, signal: Arc<Mutex<Option<SignalPath>>>) -> Self {
        Engine {
            device_name_wanted: settings.device,
            device: None,
            device_name: String::new(),
            caps: None,
            volume: settings.volume.clamp(0.0, 1.0),
            paused: false,
            replaygain: Arc::new(AtomicU8::new(settings.replaygain_mode)),
            repeat: Arc::new(AtomicU8::new(0)),
            exclusive: settings.exclusive,
            lock_volume: settings.lock_volume,
            buffer_ms: settings.buffer_ms.clamp(5, 200),
            last_notice: None,
            ex_cache: None,
            events,
            signal,
            queue: Arc::new(Mutex::new(Vec::new())),
            cur_uid: 0,
            resume_ms: None,
            cur_item: None,
            announced: None,
            cur_boundary: None,
            last_sig: None,
            last_pos_ms: 0,
            last_dev_check: Instant::now(),
            last_recover: None,
            session: None,
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Cmd::Quit) => break,
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.tick();
        }
        self.stop_feeder();
        self.session = None;
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn handle(&mut self, cmd: Cmd) {
        let result: Result<()> = match cmd {
            Cmd::Load(q, i, ms) => {
                if !q.is_empty() && self.session.is_none() {
                    let i = i.min(q.len() - 1);
                    self.cur_uid = q[i].uid;
                    *self.queue.lock().unwrap() = q;
                    // nothing is opened until Play is pressed (exclusive mode would take the device)
                    self.resume_ms = Some(ms);
                }
                Ok(())
            }
            Cmd::Play(q, i) => {
                self.resume_ms = None;
                if q.is_empty() {
                    Ok(())
                } else {
                    let i = i.min(q.len() - 1);
                    *self.queue.lock().unwrap() = q;
                    self.paused = false;
                    self.announced = None;
                    let started = self.start_at(i, 0);
                    if started.is_ok() {
                        // a new song ends a pause: unpause a reused output and tell the screen
                        self.set_paused(false);
                    }
                    started
                }
            }
            Cmd::QueueInsert { after_uid, item } => {
                let mut q = self.queue.lock().unwrap();
                let pos = match after_uid {
                    Some(u) => q.iter().position(|i| i.uid == u).map(|p| p + 1).unwrap_or(q.len()),
                    None => 0,
                };
                q.insert(pos, item);
                Ok(())
            }
            Cmd::QueueRemove(uid) => {
                if uid != self.cur_uid {
                    self.queue.lock().unwrap().retain(|i| i.uid != uid);
                }
                Ok(())
            }
            Cmd::QueueOrder(uids) => {
                let mut q = self.queue.lock().unwrap();
                let old = std::mem::take(&mut *q);
                let old_order: Vec<u64> = old.iter().map(|i| i.uid).collect();
                let mut map: std::collections::HashMap<u64, QueueItem> =
                    old.into_iter().map(|i| (i.uid, i)).collect();
                let mut new = Vec::with_capacity(old_order.len());
                for u in uids {
                    if let Some(item) = map.remove(&u) {
                        new.push(item);
                    }
                }
                // anything not listed keeps its old relative order at the end
                for u in old_order {
                    if let Some(item) = map.remove(&u) {
                        new.push(item);
                    }
                }
                *q = new;
                Ok(())
            }
            Cmd::Pause => {
                self.set_paused(true);
                Ok(())
            }
            Cmd::Resume if self.resume_ms.is_some() => self.resume(),
            Cmd::Toggle if self.resume_ms.is_some() => self.resume(),
            Cmd::Resume => {
                self.set_paused(false);
                Ok(())
            }
            Cmd::Toggle => {
                let p = !self.paused;
                self.set_paused(p);
                Ok(())
            }
            Cmd::Stop => {
                self.stop();
                Ok(())
            }
            Cmd::Next | Cmd::Prev if self.resume_ms.is_some() => {
                let n = self.queue_len();
                let cur = self.cur_index();
                let i = if matches!(cmd, Cmd::Next) { (cur + 1).min(n.saturating_sub(1)) } else { cur.saturating_sub(1) };
                if let Some(it) = self.queue.lock().unwrap().get(i) {
                    self.cur_uid = it.uid;
                }
                self.resume_ms = Some(0);
                self.resume()
            }
            Cmd::Seek(ms) if self.resume_ms.is_some() => {
                self.resume_ms = Some(ms);
                Ok(())
            }
            Cmd::Next => {
                let n = self.queue_len();
                let mut next = self.cur_index() + 1;
                if next >= n && self.repeat.load(Ordering::Relaxed) == REPEAT_ALL {
                    next = 0;
                }
                if self.session.is_some() && next < n {
                    self.announced = None;
                    self.start_at(next, 0)
                } else {
                    Ok(())
                }
            }
            Cmd::Prev => {
                if self.session.is_none() {
                    Ok(())
                } else {
                    let cur = self.cur_index();
                    if self.last_pos_ms > 3000 || (cur == 0 && self.repeat.load(Ordering::Relaxed) != REPEAT_ALL) {
                        self.start_at(cur, 0)
                    } else if cur == 0 {
                        let last = self.queue_len().saturating_sub(1);
                        self.announced = None;
                        self.start_at(last, 0)
                    } else {
                        self.announced = None;
                        self.start_at(cur - 1, 0)
                    }
                }
            }
            Cmd::Seek(ms) => {
                if self.session.is_some() {
                    let cur = self.cur_index();
                    self.start_at(cur, ms)
                } else {
                    Ok(())
                }
            }
            Cmd::SetVolume(v) => {
                self.volume = v.clamp(0.0, 1.0);
                self.refresh_volume();
                Ok(())
            }
            Cmd::SetLockVolume(on) => {
                self.lock_volume = on;
                self.refresh_volume();
                Ok(())
            }
            Cmd::SetReplayGainMode(mode) => {
                self.replaygain.store(mode, Ordering::Relaxed);
                Ok(())
            }
            Cmd::SetExclusive(on) => {
                self.exclusive = on;
                self.ex_cache = None;
                self.last_notice = None;
                if on && !exclusive::AVAILABLE {
                    self.notice("Exclusive mode is not included in this build of Echon.".into());
                    Ok(())
                } else if self.session.is_some() {
                    self.reopen_here()
                } else {
                    Ok(())
                }
            }
            Cmd::SetBufferMs(ms) => {
                self.buffer_ms = ms.clamp(5, 200);
                let in_exclusive = self.session.as_ref().map_or(false, |s| s.out.exclusive);
                if in_exclusive {
                    self.reopen_here()
                } else {
                    Ok(())
                }
            }
            Cmd::SetRepeat(mode) => {
                self.repeat.store(mode, Ordering::Relaxed);
                Ok(())
            }
            Cmd::SetDevice(name) => {
                self.device_name_wanted = name;
                self.device = None;
                if self.session.is_some() {
                    self.reopen_here()
                } else {
                    Ok(())
                }
            }
            Cmd::Quit => Ok(()),
        };
        if let Err(e) = result {
            self.emit(Event::Error(format!("{e:#}")));
            self.stop();
        }
    }

    /// Starts the queue restored from the last run.
    fn resume(&mut self) -> Result<()> {
        let ms = self.resume_ms.take().unwrap_or(0);
        self.paused = false;
        self.announced = None;
        let index = self.cur_index();
        self.start_at(index, ms)?;
        self.set_paused(false);
        Ok(())
    }

    fn queue_len(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    /// Where the audible song currently sits in the queue.
    fn cur_index(&self) -> usize {
        let q = self.queue.lock().unwrap();
        q.iter().position(|i| i.uid == self.cur_uid).unwrap_or(0)
    }

    fn index_of(&self, uid: u64) -> Option<usize> {
        self.queue.lock().unwrap().iter().position(|i| i.uid == uid)
    }

    fn eff_volume(&self) -> f32 {
        if self.lock_volume {
            1.0
        } else {
            self.volume
        }
    }

    /// Show a message to the user once (not on every track).
    fn notice(&mut self, msg: String) {
        if self.last_notice.as_deref() != Some(msg.as_str()) {
            self.last_notice = Some(msg.clone());
            self.emit(Event::Notice(msg));
        }
    }

    /// Volume or volume-lock changed: update the device, dither and the signal path.
    fn refresh_volume(&mut self) {
        if let Some(s) = &self.session {
            s.shared.volume_bits.store(self.eff_volume().to_bits(), Ordering::Relaxed);
        }
        self.apply_dither();
        if let Some(b) = self.cur_boundary.clone() {
            let sig = self.build_signal(&b);
            *self.signal.lock().unwrap() = sig.clone();
            let desc = sig.as_ref().map(|s| s.describe());
            if desc != self.last_sig {
                self.last_sig = desc;
                if let Some(sig) = sig {
                    self.emit(Event::SignalChanged(sig));
                }
            }
        }
    }

    /// Dither whenever the signal was processed or the bit depth is reduced,
    /// never on an untouched bit-perfect stream.
    fn apply_dither(&self) {
        let (Some(s), Some(b)) = (self.session.as_ref(), self.cur_boundary.as_ref()) else {
            return;
        };
        let processed = b.resampled
            || b.remapped
            || b.gain_db.is_some()
            || (self.eff_volume() - 1.0).abs() > 1e-6
            || b.src_bits.is_none();
        let reduced = match (s.out.out_bits, b.src_bits) {
            (Some(o), Some(sb)) => (o as u32) < sb,
            _ => false,
        };
        s.shared.dither.store(processed || reduced, Ordering::Relaxed);
    }

    fn negotiate_cached(&mut self, rate: u32, ch: u16, bits: u32) -> std::result::Result<ExFormat, String> {
        let key = (self.device_name.clone(), rate, ch, bits);
        if let Some((k, r)) = &self.ex_cache {
            if *k == key {
                return r.clone();
            }
        }
        let r = exclusive::negotiate(self.device_name_wanted.as_deref(), rate, ch, bits)
            .map_err(|e| format!("{e:#}"));
        self.ex_cache = Some((key, r.clone()));
        r
    }

    fn set_paused(&mut self, p: bool) {
        self.paused = p;
        if let Some(s) = &self.session {
            s.shared.paused.store(p, Ordering::Relaxed);
        }
        self.emit(Event::Paused(p));
    }

    fn stop(&mut self) {
        self.resume_ms = None;
        self.stop_feeder();
        self.session = None;
        self.cur_boundary = None;
        self.announced = None;
        self.last_sig = None;
        *self.signal.lock().unwrap() = None;
        self.emit(Event::Stopped);
    }

    fn stop_feeder(&mut self) {
        if let Some(s) = self.session.as_mut() {
            if let Some(r) = s.feeder.take() {
                r.cancel.store(true, Ordering::Release);
                if let Ok((_exit, prod)) = r.handle.join() {
                    s.prod = Some(prod);
                }
            }
        }
    }

    /// Make sure `self.device` is the device we should be playing on: the one the
    /// user picked, or the current system default (which changes when a Bluetooth
    /// headset connects).
    fn ensure_device(&mut self) -> Result<()> {
        let default_now = if self.device_name_wanted.is_none() { default_device_name() } else { None };
        let stale = match &self.device_name_wanted {
            None => {
                self.device.is_none()
                    || default_now.as_deref().map_or(false, |n| n != self.device_name)
            }
            Some(_) => self.device.is_none(),
        };
        if !stale {
            return Ok(());
        }
        let dev = match find_device(self.device_name_wanted.as_deref()) {
            Ok(d) => d,
            Err(e) => {
                if self.device_name_wanted.is_some() {
                    self.emit(Event::Error(format!(
                        "{e:#}. Using the system default output instead."
                    )));
                    self.device_name_wanted = None;
                    find_device(None)?
                } else {
                    return Err(e);
                }
            }
        };
        self.caps = Some(Arc::new(OutputCaps::query(&dev)?));
        self.device_name = dev.name().unwrap_or_else(|_| "unknown device".into());
        self.device = Some(dev);
        Ok(())
    }

    /// Re-open the output (new device / recovered device) and continue from the
    /// same moment of the same track.
    fn reopen_here(&mut self) -> Result<()> {
        let cur = self.cur_index();
        let pos = self.last_pos_ms;
        self.device = None;
        self.start_at(cur, pos)
    }

    fn open_session(
        &self,
        rate: u32,
        ch: u16,
        fmt: SampleFormat,
        ex: Option<ExFormat>,
    ) -> Result<Session> {
        let device = self.device.as_ref().ok_or_else(|| anyhow!("no audio device"))?;
        let out = OutFormat {
            device_name: self.device_name.clone(),
            rate,
            channels: ch,
            format: fmt,
            exclusive: ex.is_some(),
            out_bits: ex.map(|f| f.valid_bits),
        };
        let (prod, cons) = HeapRb::<f32>::new(rate as usize * ch as usize * 6).split();
        let shared = Arc::new(Shared::new(self.eff_volume(), self.paused));
        let backend: Box<dyn Any> = match ex {
            Some(f) => Box::new(exclusive::open(
                self.device_name_wanted.as_deref(),
                &f,
                cons,
                shared.clone(),
                self.buffer_ms,
            )?),
            None => Box::new(open_stream(device, &out, cons, shared.clone())?),
        };
        Ok(Session {
            _backend: backend,
            out,
            shared,
            boundaries: Arc::new(Mutex::new(VecDeque::new())),
            feeder: None,
            prod: Some(prod),
        })
    }

    /// Start (or restart) playback at `index`, `ms` into the track. Reuses the
    /// open stream when device and format match, so seeking and skipping are instant.
    fn start_at(&mut self, index: usize, ms: u64) -> Result<()> {
        self.stop_feeder();
        self.ensure_device()?;

        let item = self
            .queue
            .lock()
            .unwrap()
            .get(index)
            .cloned()
            .ok_or_else(|| anyhow!("that song is no longer in the queue"))?;
        let (src_rate, src_ch, probed_bits) = match (item.sample_rate, item.channels) {
            (Some(r), Some(c)) => (r, c, None),
            _ => decode::probe_info(&item.path)?,
        };
        let src_bits = item.bit_depth.map(|b| b as u32).or(probed_bits).unwrap_or(24);
        let caps = self.caps.clone().ok_or_else(|| anyhow!("device not initialised"))?;

        // Exclusive mode: let the device pick the best format it supports.
        let mut ex: Option<ExFormat> = None;
        if self.exclusive && exclusive::AVAILABLE {
            match self.negotiate_cached(src_rate, src_ch, src_bits) {
                Ok(f) => ex = Some(f),
                Err(msg) => {
                    let name = self.device_name.clone();
                    self.notice(format!(
                        "Exclusive mode is not available on \u{201c}{name}\u{201d} ({msg}). Using shared mode."
                    ));
                }
            }
        }
        let (rate, ch, _fmt) = match ex {
            Some(f) => (f.rate, f.channels, SampleFormat::I32),
            None => select_format(&caps, src_rate, src_ch),
        };

        let reuse = self.session.as_ref().map_or(false, |s| {
            s.out.rate == rate
                && s.out.channels == ch
                && s.out.exclusive == ex.is_some()
                && s.out.out_bits == ex.map(|f| f.valid_bits)
                && s.out.device_name == self.device_name
                && s.prod.is_some()
                && !s.shared.failed.load(Ordering::Acquire)
        });

        if reuse {
            let s = self.session.as_mut().unwrap();
            s.shared.flush.store(true, Ordering::Release);
            let t0 = Instant::now();
            while s.shared.flush.load(Ordering::Acquire) && t0.elapsed() < Duration::from_millis(300) {
                thread::sleep(Duration::from_millis(2));
            }
            s.boundaries.lock().unwrap().clear();
        } else {
            self.session = None; // close the old stream (frees an exclusive device) first
            let mut opened: Option<Session> = None;
            if let Some(f) = ex {
                match self.open_session(f.rate, f.channels, SampleFormat::I32, Some(f)) {
                    Ok(s) => opened = Some(s),
                    Err(e) => {
                        let name = self.device_name.clone();
                        self.notice(format!(
                            "Could not open \u{201c}{name}\u{201d} in exclusive mode ({e:#}). Using shared mode."
                        ));
                    }
                }
            }
            if opened.is_none() {
                let (r, c, fm) = select_format(&caps, src_rate, src_ch);
                opened = Some(self.open_session(r, c, fm, None)?);
            }
            self.session = opened;
        }

        self.cur_uid = item.uid;
        self.cur_item = Some(item.clone());
        self.cur_boundary = None;
        self.last_pos_ms = ms;

        let replaygain = self.replaygain.clone();
        let repeat = self.repeat.clone();
        let events = self.events.clone();
        let queue = self.queue.clone();
        let s = self.session.as_mut().unwrap();
        let prod = s.prod.take().ok_or_else(|| anyhow!("ring buffer unavailable"))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let feeder = Feeder {
            queue,
            start_uid: item.uid,
            start_ms: ms,
            out_rate: s.out.rate,
            out_channels: s.out.channels,
            caps,
            exclusive_source: s.out.exclusive.then_some((src_rate, src_ch, src_bits)),
            prod,
            cancel: cancel.clone(),
            boundaries: s.boundaries.clone(),
            replaygain,
            repeat,
            events,
            drain_at_end: true,
            pushed_samples: 0,
        };
        let handle = thread::Builder::new()
            .name("echon-feeder".into())
            .spawn(move || feeder.run())?;
        s.feeder = Some(Running { handle, cancel });
        Ok(())
    }

    fn build_signal(&self, b: &Boundary) -> Option<SignalPath> {
        let s = self.session.as_ref()?;
        let item = self.queue.lock().unwrap().iter().find(|i| i.uid == b.uid).cloned()?;
        let codec = item
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("?")
            .to_uppercase();
        let bits = b.src_bits.map(|x| format!("{x}-bit / ")).unwrap_or_default();
        let source = format!("{codec} {bits}{} kHz {}", khz(b.src_rate), chan_name(b.src_channels));

        let mut proc = Vec::new();
        if b.resampled {
            proc.push(format!("Resample {} -> {} kHz", khz(b.src_rate), khz(s.out.rate)));
        }
        if b.remapped {
            proc.push(format!("Channels {} -> {}", b.src_channels, s.out.channels));
        }
        if let Some(g) = b.gain_db {
            proc.push(format!("ReplayGain {g:+.1} dB"));
        }
        if (self.eff_volume() - 1.0).abs() > 1e-6 {
            proc.push(format!("Volume {:.0}%", self.eff_volume() * 100.0));
        }
        let output;
        if s.out.exclusive {
            let ob = s.out.out_bits.unwrap_or(24);
            if b.src_bits.map_or(false, |x| (ob as u32) < x) {
                proc.push(format!("Reduced to {ob}-bit (dithered)"));
            }
            output = format!(
                "{} (WASAPI exclusive), {ob}-bit, {} kHz, {}ch",
                s.out.device_name,
                khz(s.out.rate),
                s.out.channels
            );
        } else {
            if s.out.format == SampleFormat::I16 && b.src_bits.map_or(false, |x| x > 16) {
                proc.push("Reduced to 16-bit".into());
            }
            let fmt = match s.out.format {
                SampleFormat::F32 => "32-bit float",
                SampleFormat::I32 => "32-bit int",
                SampleFormat::I16 => "16-bit int",
                _ => "?",
            };
            output = format!(
                "{} (shared), {fmt}, {} kHz, {}ch",
                s.out.device_name,
                khz(s.out.rate),
                s.out.channels
            );
        }
        let transparent = proc.is_empty();
        let bit_perfect = transparent && s.out.exclusive && codec != "MP3";
        Some(SignalPath { source, transparent, bit_perfect, processing: proc, output })
    }

    fn tick(&mut self) {
        // 0. Output device failed, or Windows switched the default device
        //    (e.g. a Bluetooth headset just connected): move playback over.
        if self.session.is_some() {
            let failed = self
                .session
                .as_ref()
                .map_or(false, |s| s.shared.failed.load(Ordering::Acquire));
            let mut switched = false;
            if !failed
                && self.device_name_wanted.is_none()
                && self.last_dev_check.elapsed() >= Duration::from_secs(1)
            {
                self.last_dev_check = Instant::now();
                if let Some(n) = default_device_name() {
                    switched = n != self.device_name;
                }
            }
            if failed || switched {
                if failed
                    && self.last_recover.map_or(false, |t| t.elapsed() < Duration::from_secs(2))
                {
                    self.emit(Event::Error("The audio device keeps failing; playback stopped.".into()));
                    self.stop();
                    return;
                }
                self.last_recover = Some(Instant::now());
                if let Err(e) = self.reopen_here() {
                    self.emit(Event::Error(format!("Could not switch audio device: {e:#}")));
                    self.stop();
                }
                return;
            }
        }

        // 1. Did the feeder finish?
        let finished = self
            .session
            .as_ref()
            .and_then(|s| s.feeder.as_ref())
            .map_or(false, |r| r.handle.is_finished());
        if finished {
            let exit = {
                let s = self.session.as_mut().unwrap();
                let r = s.feeder.take().unwrap();
                match r.handle.join() {
                    Ok((exit, prod)) => {
                        s.prod = Some(prod);
                        Some(exit)
                    }
                    Err(_) => None,
                }
            };
            match exit {
                Some(FeederExit::Finished) => {
                    self.session = None;
                    self.cur_boundary = None;
                    self.announced = None;
                    self.last_sig = None;
                    *self.signal.lock().unwrap() = None;
                    self.emit(Event::QueueEnded);
                    return;
                }
                Some(FeederExit::NeedsReopen(uid)) => {
                    let started = match self.index_of(uid) {
                        Some(i) => self.start_at(i, 0),
                        None => Err(anyhow!("the next song was removed from the queue")),
                    };
                    if let Err(e) = started {
                        self.emit(Event::Error(format!("{e:#}")));
                        self.stop();
                        return;
                    }
                }
                Some(FeederExit::Cancelled) => {}
                None => {
                    self.emit(Event::Error("audio feeder thread crashed".into()));
                    self.stop();
                    return;
                }
            }
        }

        // 2. What is audible right now?
        let snapshot = match self.session.as_ref() {
            None => return,
            Some(s) => {
                let played = s.shared.played_samples.load(Ordering::Acquire);
                let mut b = s.boundaries.lock().unwrap();
                while b.len() >= 2 && b[1].start_sample <= played {
                    b.pop_front();
                }
                let r = b.front().map(|f| {
                    let rel = played.saturating_sub(f.start_sample);
                    let frames = rel / s.out.channels as u64;
                    (f.clone(), f.offset_ms + frames * 1000 / s.out.rate as u64)
                });
                r
            }
        };
        let Some((b, pos)) = snapshot else { return };

        self.last_pos_ms = pos;
        let uid = b.uid;
        let changed = self.cur_boundary.as_ref().map(|c| (c.uid, c.start_sample))
            != Some((uid, b.start_sample));
        if changed {
            self.cur_boundary = Some(b.clone());
            let sig = self.build_signal(&b);
            let desc = sig.as_ref().map(|s| s.describe());
            *self.signal.lock().unwrap() = sig.clone();
            self.apply_dither();
            self.cur_uid = uid;
            self.cur_item = self.queue.lock().unwrap().iter().find(|i| i.uid == uid).cloned();
            if self.announced != Some(uid) {
                self.announced = Some(uid);
                self.last_sig = desc;
                if let (Some(sig), Some(item)) = (sig, self.cur_item.clone()) {
                    self.emit(Event::TrackStarted {
                        uid,
                        signal: sig,
                        title: item.title.clone(),
                        artist: item.artist.clone(),
                        album: item.album.clone(),
                        duration_ms: item.duration_ms,
                    });
                }
            } else if desc != self.last_sig {
                self.last_sig = desc;
                if let Some(sig) = sig {
                    self.emit(Event::SignalChanged(sig));
                }
            }
        }
        let duration_ms = self.cur_item.as_ref().and_then(|q| q.duration_ms);
        self.emit(Event::Position { uid, position_ms: pos, duration_ms });
    }
}
