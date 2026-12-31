use anyhow::{anyhow, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

pub struct Opened {
    pub format: Box<dyn FormatReader>,
    pub decoder: Box<dyn Decoder>,
    pub track_id: u32,
    pub rate: u32,
    pub channels: u16,
    pub bits: Option<u32>,
}

/// Open a file for decoding (FLAC, WAV, MP3). Encoder delay/padding is
/// trimmed for MP3 so gapless playback works.
pub fn open(path: &Path) -> Result<Opened> {
    open_inner(path, false)
}

/// Files up to this size are read into memory in one go when a song is played.
const PRELOAD_MAX: u64 = 256 * 1024 * 1024;

/// Like `open`, but the whole file (up to 256 MB) is read from the disk in one sequential pass by a
/// helper thread while the song already starts playing from what has arrived. This is for playback:
/// a hard disk, especially an external one, is read at full speed once instead of being asked for
/// small pieces all through the song, so a busy disk (cover search, scanning, spinning up) cannot
/// make the music stop for a moment in the middle of a song, and the song does not wait for the
/// whole file before it starts.
pub fn open_preloaded(path: &Path) -> Result<Opened> {
    open_inner(path, true)
}

fn open_inner(path: &Path, preload: bool) -> Result<Opened> {
    let file = File::open(path)?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let source: Box<dyn MediaSource> = if preload && len > 0 && len <= PRELOAD_MAX {
        Box::new(ReadAhead::cached(path, file, len))
    } else {
        Box::new(file)
    };
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions { buffer_len: 1 << 20 });
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let fmt_opts = FormatOptions { enable_gapless: true, ..Default::default() };
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &fmt_opts,
        &MetadataOptions::default(),
    )?;
    let format = probed.format;

    let (track_id, params) = {
        let t = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| anyhow!("no audio track in file"))?;
        (t.id, t.codec_params.clone())
    };
    let rate = params.sample_rate.ok_or_else(|| anyhow!("unknown sample rate"))?;
    let channels = params
        .channels
        .map(|c| c.count() as u16)
        .ok_or_else(|| anyhow!("unknown channel layout"))?;
    let decoder = symphonia::default::get_codecs().make(&params, &DecoderOptions::default())?;

    Ok(Opened { format, decoder, track_id, rate, channels, bits: params.bits_per_sample })
}

/// (sample rate, channel count) of a file without decoding it.
pub fn probe_format(path: &Path) -> Result<(u32, u16)> {
    let o = open(path)?;
    Ok((o.rate, o.channels))
}

/// (sample rate, channels, bits per sample if the file says) without decoding.
pub fn probe_info(path: &Path) -> Result<(u32, u16, Option<u32>)> {
    let o = open(path)?;
    Ok((o.rate, o.channels, o.bits))
}

// ---------- read the file ahead ----------

struct Ahead {
    /// the bytes read so far (capacity = file size, so it never moves while it fills)
    data: Vec<u8>,
    finished: bool,
    error: Option<String>,
}

struct AheadShared {
    state: Mutex<Ahead>,
    more: Condvar,
}

/// A file that a helper thread reads from start to end as fast as the disk allows. Reading blocks
/// only when it needs bytes that have not arrived yet; seeking never blocks.
struct ReadAhead {
    shared: Arc<AheadShared>,
    pos: u64,
    len: u64,
}

/// The file loaded last, so that seeking in it does not read the disk again.
static LAST_LOADED: Mutex<Option<(FileKey, Arc<AheadShared>)>> = Mutex::new(None);

type FileKey = (std::path::PathBuf, u64, Option<std::time::SystemTime>);

impl ReadAhead {
    /// Reuses the loaded bytes when this is the same, unchanged file as last time.
    fn cached(path: &Path, file: File, len: u64) -> ReadAhead {
        let key: FileKey = (path.to_path_buf(), len, file.metadata().and_then(|m| m.modified()).ok());
        let mut last = LAST_LOADED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((k, shared)) = last.as_ref() {
            if *k == key && shared.state.lock().is_ok_and(|g| g.error.is_none()) {
                return ReadAhead { shared: shared.clone(), pos: 0, len };
            }
        }
        *last = None; // let go of the previous song before making room for this one
        let fresh = ReadAhead::start(file, len);
        *last = Some((key, fresh.shared.clone()));
        fresh
    }

    fn start(mut file: File, len: u64) -> ReadAhead {
        let shared = Arc::new(AheadShared {
            state: Mutex::new(Ahead { data: Vec::with_capacity(len as usize), finished: false, error: None }),
            more: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::spawn(move || {
            let mut chunk = vec![0u8; 1 << 20];
            loop {
                if Arc::strong_count(&worker) == 1 {
                    return; // nobody wants this file any more
                }
                let n = match file.read(&mut chunk) {
                    Ok(n) => n,
                    Err(e) => {
                        if let Ok(mut g) = worker.state.lock() {
                            g.error = Some(e.to_string());
                            g.finished = true;
                        }
                        worker.more.notify_all();
                        return;
                    }
                };
                let Ok(mut g) = worker.state.lock() else { return };
                if n == 0 {
                    g.finished = true;
                    drop(g);
                    worker.more.notify_all();
                    return;
                }
                g.data.extend_from_slice(&chunk[..n]);
                drop(g);
                worker.more.notify_all();
            }
        });
        ReadAhead { shared, pos: 0, len }
    }
}

impl Read for ReadAhead {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let mut g = self.shared.state.lock().map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "read thread failed"))?;
        loop {
            let have = g.data.len() as u64;
            if self.pos < have {
                let start = self.pos as usize;
                let n = out.len().min(g.data.len() - start);
                out[..n].copy_from_slice(&g.data[start..start + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            if let Some(e) = &g.error {
                return Err(std::io::Error::new(std::io::ErrorKind::Other, e.clone()));
            }
            if g.finished {
                return Ok(0);
            }
            g = self.shared.more.wait(g).map_err(|_| std::io::Error::new(std::io::ErrorKind::Other, "read thread failed"))?;
        }
    }
}

impl Seek for ReadAhead {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let target: i128 = match to {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if target < 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = (target as u64).min(self.len);
        Ok(self.pos)
    }
}

impl MediaSource for ReadAhead {
    fn is_seekable(&self) -> bool {
        true
    }
    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn a_second_open_reuses_the_loaded_file_until_it_changes() {
        let path = std::env::temp_dir().join(format!("echon_cache_{}", std::process::id()));
        std::fs::write(&path, b"one").unwrap();
        let open = || ReadAhead::cached(&path, File::open(&path).unwrap(), std::fs::metadata(&path).unwrap().len());
        let (a, b) = (open(), open());
        assert!(Arc::ptr_eq(&a.shared, &b.shared));
        std::fs::write(&path, b"changed").unwrap();
        let mut text = String::new();
        open().read_to_string(&mut text).unwrap();
        assert_eq!(text, "changed");
        let _ = std::fs::remove_file(&path);
    }
}
