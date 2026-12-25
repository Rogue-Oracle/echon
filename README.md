# Echon: local hi-res music player (prototype 1.2.2, Windows first)

Plays FLAC / WAV / MP3 from your folders, with album art, playlists, queue controls
(previous / play-pause / next / seek / volume) and a signal-path display.

## Get the Windows exe
**Option A: GitHub (no tools on your PC):** push this folder to a GitHub repo, open the
*Actions* tab, run **Build Windows exe**, download the `echon-windows` artifact (`echon.exe`).

**Option B: build on your Windows PC:** follow the setup notes at the top of `build-windows.bat`, then run it.

## Using it
The left rail has six places: **Home, Artists, Genres, Albums, Playlists, Songs**. **Settings** (bottom of the
rail) holds your music folders, output device and sound quality, album art and the metadata fixes.
The **Queue** button and the volume are in the bar at the bottom; click the song name there to open the
cover and signal path.

1. First run: *Settings > + Add music folder…* (the library is indexed once, later scans only read changed files).
2. **Home**
   * *Made for you*: mixes built on this computer from your library and your play history, each with the
     reason on the card (for example "Because you play them most"). Click to open, ▶ to play. Mixes today:
     your top artist, late night (songs you play after 10 pm, appears after some listening), your biggest
     decade, your biggest genre, and forgotten gems. Since 1.0 there are also online **"Like <artist>"** mixes
     (see *Similar-artist mixes* below). Open a mix and press **Save as playlist** to keep it.
   * *Continue listening*: the albums you played last (until you play something, your newest albums).
   * *Browse by genre*, *Your hi-res shelf* (albums with more than 16 bit or above 48 kHz, with a quality badge)
     and a *quick fix* card.
3. **Search** (top bar): artists come first. Type "emin" and Eminem is the top result; click it for the
   artist page. Singers inside film albums are found too ("Kumar Sanu, Alka Yagnik" counts as two artists),
   then matching albums, then songs ("Show all songs" opens the full list).
   **Artist page**: a banner with the artist's photo, *Play / Shuffle / All songs*, **Popular** (the artist's
   most played songs online, matched to the songs you own; if the internet is off or nothing matches, the songs
   you play most here) and every **album** that has songs by them, newest first. Photo and popular list come from
   Deezer's free public data, are saved in Echon's database for 14 days and are not needed to open the page.
   Click an artist name under the cover on the right to jump to the artist page.
   **Artists** lists everyone, **Albums** shows every album (sort by artist, A to Z or newest first), **Genres**
   shows one tile per genre. Genres are cleaned up: "Rap", "Hip-Hop", "Hip Hop" and "Hip-Hop/Rap" are one
   "Hip hop"; "RnB" = "R&B"; "OST" = "Soundtrack"; a tag with several genres ("Rock; Pop") counts for each.
   "Unknown", "Other" and numbers like "(17)" are ignored.
   Albums whose names differ only slightly are shown as one album, e.g. "Curtain Call (The Hits)" and
   "Curtain Call: The Hits" (85% name match; different numbers never merge; the artist must match).
   **Colours follow the music**: the highlight colour and the soft background tint come from the artist photo on
   an artist page and from the cover of the song playing everywhere else (turn off in *Settings > Look*).
4. Double-click a song to play. Next/Previous walk the list you started from.
5. **Songs** lists everything and loads in pages, so huge libraries stay fast. Above the list you can **sort**
   (artist then album, title, album, newest or oldest year, best quality, recently added, most played) and
   **filter** by genre, year (a decade or one year), quality (Hi-res, Lossless, CD quality, MP3) and artist
   (type part of a name, e.g. "beat"). Filters combine, *Clear filters* resets them, and *Save as playlist*
   keeps exactly what is shown. The genre list is the cleaned-up one from the Genres page ("Hip hop" includes Rap).
6. **Queue**: drag a song up or down to reorder it, press ✕ to remove it, double-click to jump to it.
   Press ⋯ on any song for *Play next*, *Add to queue*, *Add to playlist*. Queue edits never interrupt the sound.
7. **Playlists**: type a name and press *Create*. Use ⋯ on a song, or *Add all to playlist* on an album,
   a genre or a mix (open the mix first).
8. Space = play/pause, N = next, P = previous, S = shuffle, R = repeat, **L = lyrics**. Media keys work too.
9. Output: Echon follows the Windows default device (a Bluetooth headset that connects takes over).
   You can also pick a device by hand under *Settings > Output device*.

## Similar-artist mixes (new in 1.0)
On Home, under *Made for you*, up to three **Like <artist>** cards appear for the artists you play most (before you
have any history: your biggest artists). The internet only supplies the **names** of similar artists (Deezer's free
public data, no account). The songs always come from **your own library**: a mix holds some of the artist's own songs
(up to 30) plus songs by similar artists that you own (up to 70, taking turns between them), in random order. A card
appears only when you own at least 15 songs by similar artists. The names are kept in Echon's database for
14 days, so a mix you have seen still opens offline. The first time needs the internet; offline with nothing
saved, Home simply shows the offline mixes and opening a "Like" mix tells you it needs the internet.
**Save as playlist** (button at the top of any mix, genre or Songs list) creates a playlist with the songs as shown;
if the name is taken, "(2)" is added.

## Lyrics (new in 1.0)
Press **Lyrics** in the bottom bar (or **L**) to see the lyrics of the song playing. Where they come from, in order:
1. a **.lrc file** next to the song with the same name (`Song.flac` + `Song.lrc`, any letter case; UTF-8, UTF-16 and
   old Latin-1 files are read),
2. the **lyrics tag** inside the song (plain text, or timed text in .lrc form),
3. lyrics Echon saved earlier from the internet,
4. otherwise a lookup on **LRCLIB** (free, no account, many timed lyrics). It is used only when the title matches and the
   song length is within 8 seconds, so you never get another song's words.
Timed lyrics always win over plain ones. **Timed lyrics** highlight the current line and scroll along; click a line to
jump there; scroll by hand and the page stops following for 4 seconds. Plain lyrics just show the text.
If a song has plain lyrics, press **Look for timed lyrics online**. Songs the internet has nothing for are not asked
again for 30 days. Lyrics from the internet are saved only in Echon's database: your music files and folders are never
changed. Switch the online lookup off in *Settings > Lyrics* (the .lrc files and tags still work offline).
Reads: `[mm:ss.xx]`, several stamps on one line, `[offset:+500]`, enhanced word times (shown line by line).

## Quick fix (metadata fixes)
Echon never changes your music files. Every fix is saved in Echon's own database
(`%APPDATA%\app.echon.player\echon.db`, next to the covers) and Echon shows the fixed value everywhere;
the tag inside your file stays as it was. Open *Quick fix* from the Home card or *Settings > Review fixes*.

* **Track order**: when the tags have no track numbers (or repeat one) and every file name starts with
  its number ("03 - Title.flac"), the songs of that album are put in that order.
* **Missing genre**: a song with no genre gets the genre most of the same artist's other songs have.
* **Featured artist**: "Eminem feat. Dido" is shown under "Eminem".

When Echon is sure (85% or more) it applies the fix by itself and lists it under *Fixed automatically*;
otherwise it waits under *Needs your OK*. *Use original* on any fix brings the tag back, and Echon never
suggests that same fix again. Echon looks for fixes after every scan, or press *Check again*.

## New in 1.2.0 (full-screen player, new look, language rescan)
- **Full-screen player.** Click the small album picture in the bottom bar: a full-window view with the cover, a spectrum analyser and two analogue VU meters (left and right channel), the controls, the signal path (button, top right) and shortcuts to Lyrics and Queue. Esc closes it. The spectrum and the VU meters can each be switched off in Settings > Look. The levels come straight from the audio callbacks (`echon-audio::meter`), taken before the volume slider, and cost the sound nothing (lock-free).
- **Modern look** (Settings > Look, on by default). The album's colours now tint the whole app (background, panels, lines, buttons, sliders), panels are glass over a blurred copy of the cover, rows and cards react to the mouse. Switch "Modern look" off to get the classic look back, including the old right side bar that opens from the bottom bar's picture.
- **Scroll bars** now match the theme everywhere (dark, rounded, tinted with the accent colour) instead of white.
- **Rescan unsure artists** (Settings > Languages). Forgets the internet's answer only for artists that sit in Other and were not set by hand, then asks the internet about just those again. English, Malayalam, Hindi and Tamil answers and hand-set languages are never touched. A song that would still land in Other now gets Malayalam, Hindi or Tamil when a co-artist is placed in one, or when its own title or folder says so (helps albums with several credited artists, e.g. A. R. Rahman's).

## New in 1.1.1 (playback smoothness, faster covers, one best copy, languages)

* **Songs stopping for a second:** a song is now read from the disk in one go before it plays (files up to 256 MB), the audio buffer is bigger, and the cover search, small-cover maker and the slow-song / picture scans pause or slow down while music is playing. This matters most for a hard disk or an external drive.
* **Cover search is faster:** Deezer is asked first, four albums are searched at the same time (one while music plays), and the check of art already in the song files only reads the picture header.
* **Best quality only:** when the same song (same title, artist and album) exists in several qualities, only the best copy shows in every list, album, artist page and mix. Settings > "Also show the lower-quality copies" brings the others back. "Use this one" / "Keep both" on the Quick fix page still work.
* **Same picture, same album:** songs that carry the same picture inside the file are shown as one album (same folder, or same artist), even when their album tags differ. Songs scanned by 1.0 get their picture fingerprint once in the background.
* **Clean transport buttons:** shuffle, previous, play/pause, next and repeat are drawn icons (Spotify style), repeat-one shows a small 1.
* **Language filter** on Artists, Albums, Genres and Songs: All, English, Malayalam, Hindi, Tamil, Other. Echon finds each artist's language on the internet (MusicBrainz country and tags; for Indian artists the Wikipedia article, which names the languages they sing in). It runs in the background, artists with most songs first, each artist once; progress is in Settings > Languages. Artists the internet does not know fall back to a guess from names and folders. A language set by hand on the artist page always wins.

## Fixes after testing (1.1.1)

* **Same album on two drives:** the artist page now merges an album that sits in several folders or on several pendrives into one album (the Albums tab already did).
* **"No internet connection" while online:** one slow request used to switch a server off for ten minutes. A server is now left alone (five minutes) only after three failures in a row. One shared connection pool is used for all requests, so searches no longer start a new secure connection every time.
* **Album art search start:** the pictures inside song files are measured by four helpers at once instead of one by one (pendrives are slow).
* **Languages:** an artist without a Wikipedia article is no longer counted as a network failure. Wikipedia names like "Sujatha Mohan" match "Sujatha", and iTunes is asked for the genre of the artist's songs ("Malayalam", "Tamil", "Bollywood", "Rock" ...).

## Also in 1.1.1

* **Artist photos:** the Artists page shows each artist's photo (Deezer, then Wikipedia for artists Deezer does not know). A background job fills in the missing ones (Settings > Album art); a miss is asked again after a day, not after two weeks.
* **A server that cannot be reached** (for example MusicBrainz blocked by the network) is skipped for 10 minutes instead of waiting for it on every request; languages and covers then use Deezer, iTunes and Wikipedia.
* Album tiles show the folder and artist when you hover them, which helps to see why two entries were not merged.

## New in 1.1 (artist info + metadata fixing round 2 + small on disk)

**Artist page: About.** Under the Play buttons: a short bio (Wikipedia), band members with their years,
and a few facts (formed or born when and where, genres, other names). Free public sources (MusicBrainz,
Wikipedia), loaded only for artists whose page you open, saved as one compressed value (about 1 KB),
used for 60 days, and shown offline from the saved copy.

**Quick fix, round 2.** New fixes, all kept in Echon's database (your files are never changed):
* *Song names*: download tags (`[SongsPk.com]`, `(320kbps)`, `(Official Video)`), web addresses, a track number at
  the start of the name (only when the file name starts with the same number), underscores, stray symbols.
* *Album names*: format words (`Kadhalan Flac`, `[FLAC]`), download tags, underscores. A saved cover moves with the
  album name, and moves back on "Use original".
* ALL CAPS names are only suggested as Title Case; Echon asks first.
* *Songs you own twice* (same title and artist, lengths within 3 seconds): the best copy is used (lossless before
  lossy, then more bits, higher sample rate, higher bitrate). Extra copies are left out of the mixes, never
  deleted. On the Quick fix page: "Use this one" picks another copy, "Keep both" shows a copy again.

**Late night mix** now also uses *slow, calm songs*. Settings > Slow songs listens to 30 seconds of each song once,
in the background (continues where it stopped; the songs you play most go first), and keeps three small numbers
per song: tempo, loudness, how clear the beat is. About 10 bytes per song.

**Small on disk** (Settings > Storage shows the numbers, "Make it smaller" compacts):
* lyrics are stored compressed (about 3x smaller); lyrics saved by 1.0 are compressed on the first start of 1.1
* artist bios are stored compressed; artist photos are saved as 500 px pictures (about 30 KB)
* the small covers for the album grids are 72% JPEG and the folder is kept under 300 MB
* the database log file is limited to 32 MB and compacted by "Make it smaller"
* nothing is ever written into your music folders

## Album art
* Echon uses pictures that are already there: embedded in the song, or a cover picture in the song's
  folder (cover / folder / front / albumart ... in jpg, png, webp, bmp, gif; CD1 / Disc 2 subfolders
  use the picture one folder up). Those files are never moved, renamed or changed.
* Only albums with **no** usable picture are looked up on the internet: nothing at all, or a
  picture under 250 px (the small one is left alone; a better cover is kept in Echon's folder and shown
  instead). Sources: MusicBrainz + Cover Art Archive, then Deezer, then iTunes (US, India, UK stores).
  Matching ignores "Remastered / Deluxe / Disc 1", treats "Vol. 1 = Volume 1" and "& = and", and
  understands "A feat. B" artists.
* It runs by itself after each scan (switch off with *Find missing art automatically*) or press
  *Find missing album art*. A progress bar shows how far it is, with a **Cancel** button.
* **Album art report** (sidebar) lists every album with the exact result: Found (and from where),
  Not found (why, per source), Skipped (for example no artist tag), Already had art, Not searched yet.
  For each album you can *Search again*, *Search with another name...* (e.g. the English spelling of a
  title) or *Set cover from file...*. Albums not found are searched again automatically after
  7 days, or at once when matching rules improve.
* Covers found online are saved only in Echon's app-data folder:
  `%APPDATA%\app.echon.player\covers\<Artist>\<Album>.jpg` (same place as the database).
  Nothing is embedded in your music files and your music folders are not touched.
* If a cover is wrong or missing, open the album and press *Set cover from file...*.

### Why albums were "not found" (fixed in 0.9)
Most misses were not real: MusicBrainz answered "busy (503)" and iTunes "too many requests (429)", and Echon
counted that as "not found" for 7 days. Now Echon waits between requests (MusicBrainz 1/second, iTunes about
20/minute), retries a busy server after a pause, and a search that was cut short by a busy server is **not**
final: it is listed as "not found (will be searched again)" and tried again at the next scan. Deezer's
"quota exceeded" answer is also recognised now. Names are tried in several forms: as tagged; cleaned
("Kadhalan Flac" -> "Kadhalan", "(Polydor 829 828-2)", "(CD 2)", "Disc 1" and "Collection - 1970 Led Zeppelin
III" -> "Led Zeppelin III" removed); with artist and album swapped (film in the artist tag, singers in the album
tag, e.g. "Aashiqui" / "Kumar Sanu, Anuradha Paudwal"); and, for long distinctive titles, by album name alone.
Press *Settings > Find missing album art* once after updating: every earlier "not found" is searched again.

## Sound quality
Echon decodes FLAC / WAV / MP3 at full precision. What happens next depends on the output:

* **USB DAC or wired headphones (best):** turn on *Exclusive mode*. Echon takes the device over, the
  DAC switches to the file's own sample rate and bit depth, and the samples reach it bit-perfect
  (the signal path says "Bit-perfect"). If the DAC lacks the exact rate, Echon picks the cleanest
  alternative (e.g. 44.1 kHz -> 88.2 / 176.4 kHz) and shows the conversion. While exclusive mode is
  on, other apps cannot play sound through that device.
* **Laptop speakers / headphones jack:** exclusive mode works on most of them too. If you prefer to
  keep system sounds, leave it off: Echon then uses Windows' normal (shared) mode and converts to
  the rate set in *Settings > Sound > device > Advanced* with a high-quality sinc resampler.
* **Bluetooth:** the headset compresses the audio, so bit-perfect is impossible. Echon follows the
  Windows default device, uses shared mode and resamples cleanly to the mixer rate.
* *Lock volume* ignores the volume slider so nothing touches the signal (use your DAC/amp volume).
* When the signal must be processed (volume, ReplayGain, or reducing bit depth) Echon adds TPDF dither.
* *ReplayGain* (Track / Album) matches loudness and never lets the tagged peak clip.
* *Exclusive buffer*: Safe = fewest dropouts, Low latency = quickest response. Use Safe if you hear clicks.

If the exclusive-mode part does not compile on your machine, the build still produces a working exe
without it (see `BUILD_INFO.txt` next to the exe, or `build-full.log`) and the exclusive checkbox is
greyed out.

## Layout
    crates/core   library index, tags, playlists, album art, metadata fixes, mixes (SQLite)
    crates/audio  decoder, resampler, gapless engine, output
    crates/app    Tauri 2 desktop app (Rust commands + ui/index.html)
    crates/cli    phase-1 command line test tool

Data is stored in `%APPDATA%\app.echon.player\echon.db`.
