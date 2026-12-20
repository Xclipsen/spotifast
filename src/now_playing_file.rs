//! The song shown in the player bar, in a file other programs on this
//! computer can read: an in-game overlay that shows the cover, the title and
//! the words in time with the song, say. Linux only, at
//! `$XDG_RUNTIME_DIR/spotifast/now-playing.json`, readable by the user alone
//! and replaced whole, so a reader sees the old contents or the new ones.
//!
//! The file changes only when what it says does: another song, play or
//! pause, a seek, the words or the cover arriving. Time passing writes
//! nothing; while the song plays a reader puts it at
//! `position_ms + (now - position_at_ms)`. Quitting removes the file, and a
//! file left by a crash names a `pid` that is gone. Readers ignore fields
//! they do not know, so a field can be added without a new [`VERSION`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::model::Loadable;

/// The file's layout. Raised only for a change older readers would misread.
pub const VERSION: u32 = 1;

/// How far the position may be from where the file has the song by now
/// before the file is written again. A seek lands further away; the
/// player's own reports, and Spotify's for another device, stay closer.
pub const DRIFT_MS: i64 = 1_000;

/// How often to look for a cover that is on its way while no window is
/// open, and for how long: the download's own wake-up does not reach an app
/// running in the tray. A cover still missing after that is given up on for
/// the rest of the song, so the disk is not asked every frame.
pub const COVER_RECHECK: Duration = Duration::from_millis(500);
const COVER_WAIT: Duration = Duration::from_secs(15);
/// How often a cover file already found is looked at again: the cache can
/// delete it, when it is cleared or its bytes turn out not to decode.
const COVER_VERIFY: Duration = Duration::from_secs(5);

/// `$XDG_RUNTIME_DIR/spotifast/now-playing.json` on Linux. Nowhere on other
/// systems, or in a session without a runtime directory.
pub fn default_path() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        runtime
            .is_absolute()
            .then(|| runtime.join("spotifast").join("now-playing.json"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Track {
    /// `None` for a local file, which Spotify has no link for.
    pub uri: Option<String>,
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub duration_ms: u32,
    /// The cover in the artwork cache, a JPEG or a PNG, once it is there.
    pub cover_file: Option<String>,
    /// Spotify's address for the cover, for information only.
    pub cover_url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Playback {
    /// The song moves on: playing, and not still loading.
    pub playing: bool,
    /// Where the song was at `position_at_ms`.
    pub position_ms: u32,
    /// Milliseconds since the Unix epoch, the clock `written_at_ms` uses.
    pub position_at_ms: u64,
    /// Playing on another Spotify Connect device.
    pub remote: bool,
    /// Whether a seek or a pause there reaches Spotifast at once, rather than
    /// at its next look.
    pub position_reliable: bool,
}

impl Playback {
    /// Whether `next` has the song anywhere but where `self` would have it
    /// by then: played or paused, sought, or drifted by over [`DRIFT_MS`].
    fn moved(&self, next: &Self, duration_ms: u32) -> bool {
        if self.playing != next.playing
            || self.remote != next.remote
            || self.position_reliable != next.position_reliable
        {
            return true;
        }
        let mut expected = i64::from(self.position_ms);
        if self.playing {
            expected += next.position_at_ms as i64 - self.position_at_ms as i64;
            // A song that has ended stays at its end until the next one.
            if duration_ms > 0 {
                expected = expected.min(i64::from(duration_ms));
            }
        }
        (i64::from(next.position_ms) - expected).abs() > DRIFT_MS
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Line {
    pub at_ms: u32,
    /// May be empty: a pause between verses.
    pub text: String,
}

/// The words, as far as a reader that follows the song can use them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Lyrics {
    /// The lookup is running, or starts once the song plays.
    Loading,
    /// Timed lines, in the order they are sung.
    Synced { lines: Vec<Line> },
    /// No timed words: none found, an instrumental, words without timing
    /// (Genius has only those), or a lookup that failed.
    #[serde(rename = "none")]
    Missing,
}

impl Lyrics {
    pub fn of(answer: Answer<'_>) -> Self {
        if matches!(answer, Answer::Pending) {
            return Self::Loading;
        }
        match answer.synced() {
            Some(lines) => Self::Synced {
                lines: lines
                    .iter()
                    .map(|line| Line {
                        at_ms: line.at_ms.unwrap_or_default(),
                        text: line.text.clone(),
                    })
                    .collect(),
            },
            None => Self::Missing,
        }
    }

    /// Whether `answer` says what `self` does, without copying its lines:
    /// the app asks every frame.
    fn says(&self, answer: Answer<'_>) -> bool {
        match (self, answer) {
            (Self::Loading, Answer::Pending) => true,
            (Self::Loading, _) | (_, Answer::Pending) => false,
            (Self::Synced { lines }, answer) => answer.synced().is_some_and(|found| {
                lines.len() == found.len()
                    && lines.iter().zip(found).all(|(line, found)| {
                        found.at_ms == Some(line.at_ms) && found.text == line.text
                    })
            }),
            (Self::Missing, answer) => answer.synced().is_none(),
        }
    }
}

/// What the lyrics lookup has for the song shown, borrowed from the app.
#[derive(Clone, Copy, Debug)]
pub enum Answer<'a> {
    Pending,
    Found(&'a crate::lyrics::Lyrics),
    Nothing,
}

impl<'a> Answer<'a> {
    /// The app's lyrics, `lyrics`, looked up for the song `asked_for`, as
    /// they stand for the song `uri`. Podcasts have no words to wait for.
    pub fn of(
        lyrics: &'a Loadable<Option<crate::lyrics::Lyrics>>,
        asked_for: Option<&str>,
        uri: &str,
        is_episode: bool,
    ) -> Self {
        if is_episode {
            return Self::Nothing;
        }
        if asked_for != Some(uri) {
            return Self::Pending;
        }
        match lyrics {
            Loadable::NotLoaded | Loadable::Loading => Self::Pending,
            Loadable::Loaded(Some(found)) => Self::Found(found),
            Loadable::Loaded(None) | Loadable::Failed(_) => Self::Nothing,
        }
    }

    /// The lines a reader can follow: timed words, not marked instrumental.
    fn synced(self) -> Option<&'a [crate::lyrics::Line]> {
        match self {
            Self::Found(found)
                if found.synced
                    && !found.instrumental
                    && !found.lines.is_empty()
                    && found.lines.iter().all(|line| line.at_ms.is_some()) =>
            {
                Some(&found.lines)
            }
            _ => None,
        }
    }
}

/// The song shown, as the file would say it.
#[derive(Clone, Debug)]
pub struct Shown<'a> {
    pub track: Track,
    pub playback: Playback,
    pub lyrics: Answer<'a>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Written {
    track: Track,
    playback: Playback,
    lyrics: Lyrics,
}

/// The whole file. Field names are what readers depend on.
#[derive(Serialize)]
struct Contents<'a> {
    version: u32,
    pid: u32,
    written_at_ms: u64,
    track: Option<&'a Track>,
    playback: Option<&'a Playback>,
    lyrics: Option<&'a Lyrics>,
}

fn encode(written: Option<&Written>, pid: u32, now_ms: u64) -> Option<Vec<u8>> {
    let contents = Contents {
        version: VERSION,
        pid,
        written_at_ms: now_ms,
        track: written.map(|written| &written.track),
        playback: written.map(|written| &written.playback),
        lyrics: written.map(|written| &written.lyrics),
    };
    match serde_json::to_vec_pretty(&contents) {
        Ok(mut bytes) => {
            bytes.push(b'\n');
            Some(bytes)
        }
        Err(error) => {
            log::warn!("could not encode the now-playing file: {error}");
            None
        }
    }
}

/// Decides when the file is written and what it says; the app hands the
/// bytes to its file writer.
#[derive(Debug, Default)]
pub struct NowPlayingFile {
    path: Option<PathBuf>,
    /// What the file says: `None` before the first write, `Some(None)` while
    /// nothing is loaded.
    written: Option<Option<Written>>,
    /// The cover file found for an artwork URL.
    cover: Option<Cover>,
    /// The cover being waited for.
    cover_missed: Option<Miss>,
}

#[derive(Debug)]
struct Cover {
    url: String,
    /// `None` for a picture that is neither JPEG nor PNG.
    file: Option<PathBuf>,
    /// When the file was last seen on disk.
    seen: Instant,
}

/// A cover not in the cache yet: its URL, the song it is wanted for (songs
/// of one album share it), and since when.
#[derive(Debug)]
struct Miss {
    url: String,
    song: String,
    since: Instant,
}

impl Miss {
    fn is(&self, url: &str, song: &str) -> bool {
        self.url == url && self.song == song
    }
}

impl NowPlayingFile {
    /// Writes to `path`, or nowhere.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The file's new contents when `shown` says something it does not.
    /// `now_ms` is the Unix time `shown`'s position was read at.
    pub fn update(&mut self, shown: Option<Shown<'_>>, now_ms: u64) -> Option<Vec<u8>> {
        self.path.as_ref()?;
        let changed = match (&self.written, &shown) {
            (Some(None), None) => false,
            (Some(Some(written)), Some(shown)) => {
                written.track != shown.track
                    || !written.lyrics.says(shown.lyrics)
                    || written
                        .playback
                        .moved(&shown.playback, shown.track.duration_ms)
            }
            _ => true,
        };
        if !changed {
            return None;
        }
        let written = shown.map(|shown| Written {
            lyrics: Lyrics::of(shown.lyrics),
            track: shown.track,
            playback: shown.playback,
        });
        let bytes = encode(written.as_ref(), std::process::id(), now_ms);
        self.written = Some(written);
        bytes
    }

    /// Writes nothing more, and answers the file to remove on quitting.
    pub fn close(&mut self) -> Option<PathBuf> {
        self.written = None;
        self.path.take()
    }

    /// What is known of `url`'s cover for the song `song`: the file, or
    /// `Some(None)` for a picture readers cannot count on decoding and for a
    /// cover given up on for this song. `None` means look in the cache. A
    /// file found earlier is looked at again every [`COVER_VERIFY`].
    pub fn known_cover(&mut self, url: &str, song: &str, now: Instant) -> Option<Option<PathBuf>> {
        if let Some(cover) = self.cover.as_mut().filter(|cover| cover.url == url) {
            let Some(file) = &cover.file else {
                return Some(None);
            };
            if now.duration_since(cover.seen) < COVER_VERIFY {
                return Some(Some(file.clone()));
            }
            if file.is_file() {
                cover.seen = now;
                return Some(Some(file.clone()));
            }
            // Deleted from the cache: fetched again like a new cover.
            self.cover = None;
            return None;
        }
        self.cover_missed
            .as_ref()
            .filter(|miss| miss.is(url, song) && now.duration_since(miss.since) >= COVER_WAIT)
            .map(|_| None)
    }

    pub fn remember_cover(&mut self, url: &str, file: Option<PathBuf>, now: Instant) {
        self.cover = Some(Cover {
            url: url.to_owned(),
            file,
            seen: now,
        });
        self.cover_missed = None;
    }

    /// Forgets the cover file found, for a cache that was just cleared.
    pub fn forget_cover(&mut self) {
        self.cover = None;
    }

    /// Notes that `url`'s cover is not in the cache for the song `song`, and
    /// answers whether to keep looking: for [`COVER_WAIT`] after the first
    /// miss, the time a download takes. After that [`Self::known_cover`]
    /// says it is missing until another song wants it.
    pub fn cover_missed(&mut self, url: &str, song: &str, now: Instant) -> bool {
        match &self.cover_missed {
            Some(miss) if miss.is(url, song) => now.duration_since(miss.since) < COVER_WAIT,
            _ => {
                self.cover_missed = Some(Miss {
                    url: url.to_owned(),
                    song: song.to_owned(),
                    since: now,
                });
                true
            }
        }
    }
}

/// Whether the picture at `path` is a JPEG or a PNG, the formats readers can
/// count on decoding, by its first bytes. Spotify's covers are JPEG; a
/// local file's is whatever picture the file holds.
pub fn is_jpeg_or_png(path: &Path) -> bool {
    use std::io::Read as _;
    let mut head = [0; 8];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok_and(|()| jpeg_or_png(&head))
}

fn jpeg_or_png(head: &[u8]) -> bool {
    head.starts_with(&[0xFF, 0xD8, 0xFF]) || head.starts_with(b"\x89PNG\r\n\x1a\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track {
            uri: Some("spotify:track:a".into()),
            title: "Song".into(),
            artists: vec!["One".into(), "Two".into()],
            album: "Album".into(),
            duration_ms: 213_000,
            cover_file: None,
            cover_url: Some("https://i.scdn.co/image/a".into()),
        }
    }

    fn playing(position_ms: u32, at_ms: u64) -> Playback {
        Playback {
            playing: true,
            position_ms,
            position_at_ms: at_ms,
            remote: false,
            position_reliable: true,
        }
    }

    fn shown(playback: Playback, lyrics: Answer<'_>) -> Option<Shown<'_>> {
        Some(Shown {
            track: track(),
            playback,
            lyrics,
        })
    }

    const PATH: &str = "/run/user/1000/spotifast/now-playing.json";

    fn file() -> NowPlayingFile {
        NowPlayingFile::new(Some(PathBuf::from(PATH)))
    }

    fn json(bytes: &[u8]) -> serde_json::Value {
        serde_json::from_slice(bytes).unwrap()
    }

    /// What `out` writes for the song at `playback`, read at its own time.
    fn write(
        out: &mut NowPlayingFile,
        playback: Playback,
        lyrics: Answer<'_>,
    ) -> Option<serde_json::Value> {
        let at = playback.position_at_ms;
        out.update(shown(playback, lyrics), at)
            .map(|bytes| json(&bytes))
    }

    fn synced() -> crate::lyrics::Lyrics {
        crate::lyrics::from_text("[00:01.00]First\n[00:02.50]\n[00:04.00]Third").unwrap()
    }

    /// The names readers depend on, all of them and nothing else.
    #[test]
    fn the_file_uses_the_agreed_field_names() {
        let lyrics = synced();
        let mut out = file();
        let mut playback = playing(12_345, 1_766_246_400_100);
        playback.remote = true;
        playback.position_reliable = false;
        let mut shown = shown(playback, Answer::Found(&lyrics)).unwrap();
        shown.track.cover_file = Some("/home/ada/.cache/spotifast/art/ab".into());
        let value = json(&out.update(Some(shown), 1_766_246_400_123).unwrap());
        assert_eq!(
            value,
            serde_json::json!({
                "version": 1,
                "pid": std::process::id(),
                "written_at_ms": 1_766_246_400_123_u64,
                "track": {
                    "uri": "spotify:track:a",
                    "title": "Song",
                    "artists": ["One", "Two"],
                    "album": "Album",
                    "duration_ms": 213_000,
                    "cover_file": "/home/ada/.cache/spotifast/art/ab",
                    "cover_url": "https://i.scdn.co/image/a",
                },
                "playback": {
                    "playing": true,
                    "position_ms": 12_345,
                    "position_at_ms": 1_766_246_400_100_u64,
                    "remote": true,
                    "position_reliable": false,
                },
                "lyrics": {
                    "state": "synced",
                    "lines": [
                        { "at_ms": 1_000, "text": "First" },
                        { "at_ms": 2_500, "text": "" },
                        { "at_ms": 4_000, "text": "Third" },
                    ],
                },
            })
        );
    }

    #[test]
    fn nothing_loaded_is_written_as_nulls_and_a_local_file_has_no_uri() {
        let mut out = file();
        let value = json(&out.update(None, 1).unwrap());
        assert_eq!(value["track"], serde_json::Value::Null);
        assert_eq!(value["playback"], serde_json::Value::Null);
        assert_eq!(value["lyrics"], serde_json::Value::Null);
        assert!(out.update(None, 2).is_none(), "still nothing: no write");

        let mut shown = shown(playing(0, 3), Answer::Pending).unwrap();
        shown.track.uri = None;
        shown.track.cover_url = None;
        let value = json(&out.update(Some(shown), 3).unwrap());
        assert_eq!(value["track"]["uri"], serde_json::Value::Null);
        assert_eq!(value["track"]["cover_file"], serde_json::Value::Null);
        assert_eq!(value["lyrics"], serde_json::json!({ "state": "loading" }));
    }

    #[test]
    fn time_passing_writes_nothing() {
        let mut out = file();
        assert!(write(&mut out, playing(10_000, 0), Answer::Nothing).is_some());
        // The player's position, read later, as it moved on with the clock,
        // give or take a report's jitter.
        for (at, position) in [(250, 10_250), (5_000, 15_400), (60_000, 69_300)] {
            let again = write(&mut out, playing(position, at), Answer::Nothing);
            assert!(again.is_none(), "{position} at {at}");
        }
        // Paused, the position stays where it was.
        let mut paused = playing(20_000, 70_000);
        paused.playing = false;
        assert!(write(&mut out, paused, Answer::Nothing).is_some());
        paused.position_at_ms = 900_000;
        assert!(write(&mut out, paused, Answer::Nothing).is_none());
    }

    #[test]
    fn a_seek_or_a_drift_over_a_second_writes_again() {
        let mut out = file();
        write(&mut out, playing(10_000, 0), Answer::Nothing);
        // Forward and back, measured against where the song would be.
        let value = write(&mut out, playing(31_000, 1_000), Answer::Nothing).unwrap();
        assert_eq!(value["playback"]["position_ms"], 31_000);
        assert_eq!(value["playback"]["position_at_ms"], 1_000);
        assert!(write(&mut out, playing(5_000, 2_000), Answer::Nothing).is_some());
        let close = write(&mut out, playing(6_900, 4_000), Answer::Nothing);
        assert!(close.is_none(), "100 ms off");
        let off = write(&mut out, playing(5_900, 4_000), Answer::Nothing);
        assert!(off.is_some(), "1100 ms off");
    }

    #[test]
    fn a_song_that_ended_does_not_write_while_it_sits_at_its_end() {
        let mut out = file();
        write(&mut out, playing(212_500, 0), Answer::Nothing);
        assert!(write(&mut out, playing(213_000, 9_000), Answer::Nothing).is_none());
    }

    #[test]
    fn play_pause_and_flags_write_again() {
        let mut out = file();
        write(&mut out, playing(10_000, 0), Answer::Nothing);
        let mut paused = playing(10_100, 100);
        paused.playing = false;
        let value = write(&mut out, paused, Answer::Nothing).unwrap();
        assert_eq!(value["playback"]["playing"], false);
        let value = write(&mut out, playing(10_100, 5_000), Answer::Nothing).unwrap();
        assert_eq!(value["playback"]["playing"], true);
        let mut remote = playing(10_200, 5_100);
        remote.remote = true;
        assert!(write(&mut out, remote, Answer::Nothing).is_some());
        remote.position_reliable = false;
        assert!(write(&mut out, remote, Answer::Nothing).is_some());
    }

    #[test]
    fn another_song_its_words_or_its_cover_write_again() {
        let lyrics = synced();
        let mut out = file();
        write(&mut out, playing(0, 0), Answer::Pending);
        assert!(write(&mut out, playing(0, 0), Answer::Pending).is_none());
        let value = write(&mut out, playing(0, 0), Answer::Found(&lyrics)).unwrap();
        assert_eq!(value["lyrics"]["state"], "synced");
        let same = write(&mut out, playing(0, 0), Answer::Found(&lyrics));
        assert!(same.is_none(), "the same words");
        let mut changed = lyrics.clone();
        changed.lines[2].text = "Third, again".into();
        assert!(write(&mut out, playing(0, 0), Answer::Found(&changed)).is_some());

        let mut with_cover = shown(playing(0, 0), Answer::Found(&changed)).unwrap();
        with_cover.track.cover_file = Some("/cache/art/a".into());
        assert!(out.update(Some(with_cover.clone()), 0).is_some());
        with_cover.track.uri = Some("spotify:track:b".into());
        assert!(out.update(Some(with_cover), 0).is_some());
        assert!(out.update(None, 0).is_some(), "and nothing loaded");
    }

    #[test]
    fn only_timed_words_are_exported() {
        let synced = synced();
        let mut instrumental = synced.clone();
        instrumental.instrumental = true;
        let untimed = crate::lyrics::from_text("First\nSecond").unwrap();
        assert!(!untimed.synced);
        // Genius's words carry no timing.
        let genius = crate::lyrics::Lyrics {
            lines: vec![crate::lyrics::Line {
                at_ms: None,
                text: "Words".into(),
            }],
            synced: false,
            instrumental: false,
        };
        let spotify = crate::lyrics::from_spotify(&serde_json::json!({
            "lyrics": {
                "syncType": "LINE_SYNCED",
                "lines": [
                    { "startTimeMs": "500", "words": "Hello" },
                    { "startTimeMs": "1500", "words": "World" },
                ],
            },
        }))
        .unwrap();

        assert_eq!(Lyrics::of(Answer::Pending), Lyrics::Loading);
        assert_eq!(Lyrics::of(Answer::Nothing), Lyrics::Missing);
        for lyrics in [&instrumental, &untimed, &genius] {
            assert_eq!(Lyrics::of(Answer::Found(lyrics)), Lyrics::Missing);
            assert!(Lyrics::Missing.says(Answer::Found(lyrics)));
        }
        assert_eq!(
            Lyrics::of(Answer::Found(&spotify)),
            Lyrics::Synced {
                lines: vec![
                    Line {
                        at_ms: 500,
                        text: "Hello".into(),
                    },
                    Line {
                        at_ms: 1_500,
                        text: "World".into(),
                    },
                ],
            }
        );
        let exported = Lyrics::of(Answer::Found(&synced));
        assert!(exported.says(Answer::Found(&synced)));
        assert!(!exported.says(Answer::Pending));
        assert!(!exported.says(Answer::Found(&untimed)));
        assert_eq!(
            serde_json::to_value(Lyrics::Missing).unwrap(),
            serde_json::json!({ "state": "none" })
        );
    }

    #[test]
    fn the_app_lyrics_map_to_an_answer_for_the_song_shown() {
        fn answer(
            lyrics: &Loadable<Option<crate::lyrics::Lyrics>>,
            asked: Option<&str>,
            episode: bool,
        ) -> Lyrics {
            Lyrics::of(Answer::of(lyrics, asked, "spotify:track:a", episode))
        }
        let loaded = Loadable::Loaded(Some(synced()));
        let uri = "spotify:track:a";
        assert!(matches!(
            answer(&loaded, Some(uri), false),
            Lyrics::Synced { .. }
        ));
        assert_eq!(
            answer(&loaded, Some("spotify:track:old"), false),
            Lyrics::Loading,
            "the last song's words are not this one's"
        );
        assert_eq!(answer(&loaded, None, false), Lyrics::Loading);
        assert_eq!(
            answer(&Loadable::Loading, Some(uri), false),
            Lyrics::Loading
        );
        assert_eq!(
            answer(&Loadable::NotLoaded, Some(uri), false),
            Lyrics::Loading
        );
        assert_eq!(
            answer(&Loadable::Loaded(None), Some(uri), false),
            Lyrics::Missing
        );
        assert_eq!(
            answer(&Loadable::Failed("503".into()), Some(uri), false),
            Lyrics::Missing
        );
        assert_eq!(answer(&Loadable::NotLoaded, None, true), Lyrics::Missing);
    }

    #[test]
    fn a_closed_file_writes_nothing_more() {
        let mut out = file();
        assert!(out.update(None, 0).is_some());
        assert_eq!(out.close(), Some(PathBuf::from(PATH)));
        assert!(write(&mut out, playing(0, 0), Answer::Nothing).is_none());
        assert!(NowPlayingFile::new(None).update(None, 0).is_none());
    }

    #[test]
    fn a_missing_cover_is_looked_for_while_it_downloads_then_given_up() {
        let mut out = file();
        let start = Instant::now();
        assert_eq!(out.known_cover("a", "song-1", start), None);
        assert!(out.cover_missed("a", "song-1", start));
        let later = start + COVER_WAIT / 2;
        assert_eq!(out.known_cover("a", "song-1", later), None, "still looking");
        assert!(out.cover_missed("a", "song-1", later));
        let over = start + COVER_WAIT;
        assert!(!out.cover_missed("a", "song-1", over));
        assert_eq!(
            out.known_cover("a", "song-1", over),
            Some(None),
            "given up: no more looks at the disk this song"
        );
        assert_eq!(
            out.known_cover("a", "song-2", over),
            None,
            "the album's next song looks again"
        );
        assert!(out.cover_missed("a", "song-2", over));
    }

    #[test]
    fn a_found_cover_is_kept_while_its_file_is_there() {
        let dir = std::env::temp_dir().join(format!(
            "spotifast-now-playing-found-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cover");
        std::fs::write(&path, b"\xFF\xD8\xFF\xE0").unwrap();
        let mut out = file();
        let start = Instant::now();
        out.remember_cover("a", Some(path.clone()), start);
        assert_eq!(
            out.known_cover("a", "song", start),
            Some(Some(path.clone()))
        );
        assert_eq!(out.known_cover("b", "song", start), None, "another cover");

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            out.known_cover("a", "song", start + COVER_VERIFY / 2),
            Some(Some(path.clone())),
            "not looked at every frame"
        );
        assert_eq!(
            out.known_cover("a", "song", start + COVER_VERIFY),
            None,
            "deleted from the cache: looked for again"
        );

        out.remember_cover("a", Some(path.clone()), start);
        out.forget_cover();
        assert_eq!(out.known_cover("a", "song", start), None, "a cleared cache");
        out.remember_cover("c", None, start);
        assert_eq!(
            out.known_cover("c", "song", start + COVER_WAIT),
            Some(None),
            "neither JPEG nor PNG"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn covers_are_told_apart_by_their_first_bytes() {
        assert!(jpeg_or_png(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F']));
        assert!(jpeg_or_png(b"\x89PNG\r\n\x1a\n"));
        assert!(!jpeg_or_png(b"RIFF\0\0\0\0WEBP"));
        assert!(!jpeg_or_png(b"GIF89a"));
        let dir = std::env::temp_dir().join(format!(
            "spotifast-now-playing-cover-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cover");
        std::fs::write(&path, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
        assert!(is_jpeg_or_png(&path));
        std::fs::write(&path, b"RIFF\0\0\0\0WEBPVP8 ").unwrap();
        assert!(!is_jpeg_or_png(&path));
        assert!(!is_jpeg_or_png(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_file_lives_in_the_runtime_directory() {
        let path = default_path();
        match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) if Path::new(&dir).is_absolute() => assert_eq!(
                path,
                Some(Path::new(&dir).join("spotifast/now-playing.json"))
            ),
            _ => assert_eq!(path, None),
        }
    }
}
