use anyhow::Result;
use lofty::file::FileType;
use lofty::prelude::*;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use std::path::Path;

/// Everything we index about one audio file.
#[derive(Debug, Clone, Default)]
pub struct TrackInfo {
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u8>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub duration_ms: Option<i64>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub mb_recording_id: Option<String>,
    pub rg_track_gain: Option<String>,
    pub rg_album_gain: Option<String>,
    pub rg_track_peak: Option<String>,
    pub rg_album_peak: Option<String>,
    pub has_art: bool,
    /// Fingerprint of the picture inside the file (see `art_hash`).
    pub art_hash: Option<i64>,
    pub has_lyrics: bool,
}

/// A 64-bit fingerprint (FNV-1a) of a picture's bytes. Songs whose pictures are the same file
/// get the same number, which is how Echon puts songs of one album together even when their tags differ.
pub fn art_hash(bytes: &[u8]) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h as i64
}

/// The fingerprint of the first picture inside a file (None when it has none or cannot be read).
pub fn embedded_art_hash(path: &Path) -> Option<i64> {
    let tagged = Probe::open(path).ok()?.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    tag.pictures().first().map(|p| art_hash(p.data()))
}

fn clean(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub fn read_track(path: &Path) -> Result<TrackInfo> {
    let tagged = Probe::open(path)?.read()?;

    let codec = match tagged.file_type() {
        FileType::Flac => "flac",
        FileType::Wav => "wav",
        FileType::Mpeg => "mp3",
        _ => "other",
    }
    .to_string();

    let props = tagged.properties();
    let mut info = TrackInfo {
        codec,
        sample_rate: props.sample_rate(),
        bit_depth: props.bit_depth(),
        channels: props.channels(),
        bitrate_kbps: props.audio_bitrate(),
        duration_ms: Some(props.duration().as_millis() as i64),
        ..Default::default()
    };

    if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        info.title = clean(tag.title().as_deref());
        info.artist = clean(tag.artist().as_deref());
        info.album = clean(tag.album().as_deref());
        info.genre = clean(tag.genre().as_deref());
        info.track_no = tag.track();
        info.disc_no = tag.disk();
        info.year = tag.year();
        info.album_artist = clean(tag.get_string(&ItemKey::AlbumArtist));
        info.mb_recording_id = clean(tag.get_string(&ItemKey::MusicBrainzRecordingId));
        info.rg_track_gain = clean(tag.get_string(&ItemKey::ReplayGainTrackGain));
        info.rg_album_gain = clean(tag.get_string(&ItemKey::ReplayGainAlbumGain));
        info.rg_track_peak = clean(tag.get_string(&ItemKey::ReplayGainTrackPeak));
        info.rg_album_peak = clean(tag.get_string(&ItemKey::ReplayGainAlbumPeak));
        info.has_art = tag.picture_count() > 0;
        info.art_hash = tag.pictures().first().map(|p| art_hash(p.data()));
        info.has_lyrics = clean(tag.get_string(&ItemKey::Lyrics)).is_some();
    }

    // Untagged files still need something readable to show.
    if info.title.is_none() {
        info.title = path.file_stem().map(|s| s.to_string_lossy().into_owned());
    }
    Ok(info)
}
