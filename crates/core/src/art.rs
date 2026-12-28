use lofty::picture::PictureType;
use lofty::prelude::*;
use lofty::probe::Probe;
use std::path::{Path, PathBuf};

/// Names (without extension) that mean "this is the album cover", best first.
const PREFERRED: &[&str] = &[
    "cover", "folder", "front", "album", "albumart", "artwork", "front cover", "frontcover",
    "cover art", "coverart", "albumartlarge", "thumb",
];
/// Image formats recognised next to the music.
const EXTS: &[&str] = &["jpg", "jpeg", "jpe", "jfif", "png", "webp", "bmp", "gif"];

/// Album art that already exists for a track, read-only: the picture embedded in
/// the file (front cover preferred), otherwise an image in the song's folder
/// (or, for CD1/Disc 2 style subfolders, in the folder above).
pub fn cover_for(path: &Path) -> Option<Vec<u8>> {
    embedded(path).or_else(|| {
        path.parent()
            .and_then(folder_art_path)
            .and_then(|p| std::fs::read(p).ok())
    })
}

fn embedded(path: &Path) -> Option<Vec<u8>> {
    let probe = Probe::open(path).ok()?;
    let tagged = probe.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let pics = tag.pictures();
    let pic = pics
        .iter()
        .find(|p| p.pic_type() == PictureType::CoverFront)
        .or_else(|| pics.first())?;
    Some(pic.data().to_vec())
}

/// The cover image sitting in this folder (never modified or moved), if any.
pub fn folder_art_path(dir: &Path) -> Option<PathBuf> {
    if let Some(p) = art_in_dir(dir) {
        return Some(p);
    }
    let name = dir.file_name()?.to_string_lossy().to_lowercase();
    if is_disc_folder(&name) {
        return art_in_dir(dir.parent()?);
    }
    None
}

/// File name of the cached small picture for a song. It is made from what the picture
/// comes from (the song file, the folder cover and the fetched cover: path, size and time
/// of each), never from the track id: ids are reused, and a cached file named after one
/// could show another song's cover.
pub fn thumb_name(track: &Path, fetched: Option<&Path>, size: u32) -> String {
    let folder = track.parent().and_then(folder_art_path);
    let mut key = Vec::new();
    for source in [Some(track), folder.as_deref(), fetched] {
        if let Some(p) = source {
            key.extend_from_slice(p.as_os_str().as_encoded_bytes());
            if let Ok(m) = std::fs::metadata(p) {
                key.extend(m.len().to_le_bytes());
                let time = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                key.extend(time.unwrap_or_default().as_nanos().to_le_bytes());
            }
        }
        key.push(0);
    }
    // "v2": thumbnails named the old way are never read again
    format!("thumb_v2_{:016x}_{size}.jpg", crate::tags::art_hash(&key) as u64)
}

fn is_disc_folder(name: &str) -> bool {
    let n = name.trim();
    for prefix in ["cd", "disc", "disk"] {
        if let Some(rest) = n.strip_prefix(prefix) {
            if rest.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '_' || c == '-') {
                return true;
            }
        }
    }
    false
}

fn art_in_dir(dir: &Path) -> Option<PathBuf> {
    // (lowercase name without extension, path, size in bytes)
    let mut images: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if !EXTS.contains(&ext.as_str()) {
            continue;
        }
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if len < 2000 {
            continue; // empty / broken file
        }
        let stem = p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
        images.push((stem, p, len));
    }
    if images.is_empty() {
        return None;
    }
    // 1. an exact "cover"-style name
    for name in PREFERRED {
        if let Some(x) = images.iter().find(|i| i.0 == *name) {
            return Some(x.1.clone());
        }
    }
    // 2. Windows Media Player names such as AlbumArt_{GUID}_Large.jpg (not the _Small ones)
    if let Some(x) = images
        .iter()
        .filter(|i| i.0.starts_with("albumart") && !i.0.contains("small"))
        .max_by_key(|i| i.2)
    {
        return Some(x.1.clone());
    }
    // 3. any name that says cover / front / folder / album (but not "back")
    if let Some(x) = images
        .iter()
        .filter(|i| !i.0.contains("back") && ["cover", "front", "folder", "album"].iter().any(|k| i.0.contains(k)))
        .max_by_key(|i| i.2)
    {
        return Some(x.1.clone());
    }
    // 4. the only picture in the folder
    if images.len() == 1 {
        return Some(images[0].1.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dir(tag: &str, files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("echon_art_test_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in files {
            std::fs::write(dir.join(f), vec![7u8; 3000]).unwrap();
        }
        dir
    }

    #[test]
    fn finds_cover_in_several_formats_and_names() {
        let d = make_dir("png", &["01 song.flac", "Folder.PNG", "booklet.jpg"]);
        assert_eq!(folder_art_path(&d).unwrap().file_name().unwrap(), "Folder.PNG");
        let d = make_dir("wmp", &["a.mp3", "AlbumArtSmall.jpg", "AlbumArt_{ABC}_Large.jpg"]);
        assert_eq!(folder_art_path(&d).unwrap().file_name().unwrap(), "AlbumArt_{ABC}_Large.jpg");
        let d = make_dir("webp", &["a.mp3", "front-cover.webp", "back.jpg"]);
        assert_eq!(folder_art_path(&d).unwrap().file_name().unwrap(), "front-cover.webp");
    }

    #[test]
    fn single_unnamed_image_counts_but_two_unnamed_do_not() {
        let d = make_dir("single", &["a.flac", "IMG_0001.jpg"]);
        assert!(folder_art_path(&d).is_some());
        let d = make_dir("two", &["a.flac", "IMG_0001.jpg", "IMG_0002.jpg"]);
        assert!(folder_art_path(&d).is_none());
        let d = make_dir("none", &["a.flac"]);
        assert!(folder_art_path(&d).is_none());
    }

    #[test]
    fn thumb_name_follows_the_picture_source() {
        let d = make_dir("thumbs", &["a.mp3", "b.mp3"]);
        let (a, b) = (d.join("a.mp3"), d.join("b.mp3"));
        let first = thumb_name(&a, None, 260);
        assert_eq!(first, thumb_name(&a, None, 260)); // unchanged: cache is reused
        assert_ne!(first, thumb_name(&b, None, 260)); // another song, whatever its id
        assert_ne!(first, thumb_name(&a, None, 700));

        std::fs::write(&a, vec![1u8; 4000]).unwrap(); // tags or embedded art edited
        let edited = thumb_name(&a, None, 260);
        assert_ne!(first, edited);

        std::fs::write(d.join("cover.jpg"), vec![2u8; 3000]).unwrap();
        let with_folder = thumb_name(&a, None, 260);
        assert_ne!(edited, with_folder);
        std::fs::write(d.join("cover.jpg"), vec![3u8; 3500]).unwrap();
        assert_ne!(with_folder, thumb_name(&a, None, 260));

        let fetched = d.join("fetched.bin");
        std::fs::write(&fetched, vec![4u8; 3000]).unwrap();
        let with_fetched = thumb_name(&a, Some(&fetched), 260);
        std::fs::write(&fetched, vec![5u8; 3500]).unwrap();
        assert_ne!(with_fetched, thumb_name(&a, Some(&fetched), 260));
    }

    #[test]
    fn disc_subfolder_uses_cover_from_parent() {
        let parent = make_dir("disc", &["cover.jpg"]);
        let cd1 = parent.join("CD1");
        std::fs::create_dir_all(&cd1).unwrap();
        std::fs::write(cd1.join("a.flac"), vec![1u8; 3000]).unwrap();
        assert_eq!(folder_art_path(&cd1).unwrap().file_name().unwrap(), "cover.jpg");
        assert!(is_disc_folder("disc 2") && is_disc_folder("cd1") && !is_disc_folder("discovery"));
    }
}
