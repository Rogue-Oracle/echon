# Echon

A local hi-res music player for Windows.

## Features
- Plays FLAC, WAV and MP3 from your own folders
- Exclusive mode for bit-perfect playback on supported devices
- Synced lyrics, artist pages and album art
- Playlists, queue and automatic mixes
- Full-screen player with spectrum analyser and VU meters
- Language filter: English, Malayalam, Hindi, Tamil and Other
- Never changes your music files
- Asks you to update when a new version is out

## Download
Get the file ending in `-setup.exe` from the
[latest release](https://github.com/Rogue-Oracle/echon/releases/latest).

## Setup
1. Download and run the `-setup.exe`.
2. Windows may warn about an unknown publisher because the app isn't
   code-signed. Click **More info → Run anyway**.
3. Accept the license and finish the installation.
4. Open Echon, go to **Settings → Add music folder** and pick your music.
5. Wait for the first scan. Later scans only read changed files.

### For the best sound
- **USB DAC or wired headphones:** turn on **Exclusive mode** in Settings.
  Other apps can't use that device while it's on.
- **Bluetooth:** leave it off. Bit-perfect playback isn't possible over Bluetooth.
- If you hear clicks, set the exclusive buffer to **Safe**.

## How it works
- Echon reads your folders and keeps an index in its own local database.
- It uses the covers already in your files or folders, and searches online
  for albums without one.
- Lyrics come from `.lrc` files or song tags first, then from LRCLIB.
- Metadata fixes and downloaded art are saved in Echon's app data.
  Your music files are never changed.
- Mixes are built from your library and listening history.

## Online features
Echon goes online for album art, lyrics, artist info, language detection,
similar-artist mixes and update checks, using MusicBrainz, Cover Art Archive,
Deezer, iTunes, Wikipedia, LRCLIB and GitHub.

## License
© 2026 Rogue-Oracle. Licensed under the GNU GPL v3; see [LICENSE](LICENSE).
