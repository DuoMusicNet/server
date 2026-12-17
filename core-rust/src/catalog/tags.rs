//! Parse common audio tags in-process. Use ffprobe only for codecs or containers
//! the native reader cannot reliably identify.
use lofty::{
    config::ParseOptions,
    file::{AudioFile, FileType, TaggedFile, TaggedFileExt},
    mp4::{Mp4Codec, Mp4File},
    tag::{Accessor, ItemKey},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs::File, io::BufReader, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

pub const FORMATS: &str = "aac,aiff,ape,asf,flac,matroska,webm,mov,mp3,ogg,wav,wv";

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Tags {
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub artists: Vec<String>,
    pub year: u32,
    pub track: u32,
    pub disc: u32,
    pub duration: f64,
    #[serde(default)]
    pub replay_gain: Option<f64>,
    #[serde(default)]
    pub peak: Option<f64>,
    #[serde(default)]
    pub explicit: bool,
    pub codec: String,
    pub sample_rate: u32,
    pub bitrate: u32,
    pub embedded_cover: bool,
    pub genre: String,
    pub release_id: String,
    pub recording_id: String,
    #[serde(default)]
    pub artist_mbid: String,
    #[serde(default)]
    pub isrc: String,
    #[serde(default)]
    pub composer: String,
    #[serde(default)]
    pub producer: String,
    #[serde(default)]
    pub lyricist: String,
    #[serde(default)]
    pub mood: String,
    #[serde(default)]
    pub bpm: Option<u32>,
}

pub fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
pub fn audio(ext: &str) -> bool {
    matches!(
        ext,
        "mp3"
            | "flac"
            | "m4a"
            | "aac"
            | "ogg"
            | "opus"
            | "wav"
            | "aiff"
            | "aif"
            | "wma"
            | "ape"
            | "alac"
            | "m4b"
            | "wv"
    )
}
fn text(v: &str) -> String {
    v.trim().chars().take(300).collect()
}
fn tag_number(value: &str, low: f64, high: f64) -> Option<f64> {
    value
        .split_whitespace()
        .next()?
        .replace(',', ".")
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && (*v >= low) && (*v <= high))
}
fn explicit(tag: &str, title: &str) -> bool {
    matches!(
        tag.trim().to_ascii_lowercase().as_str(),
        "1" | "4" | "explicit" | "true" | "yes"
    ) || ["[explicit", "(explicit"]
        .iter()
        .any(|marker| title.to_ascii_lowercase().contains(marker))
}
fn native(path: &Path) -> Option<Tags> {
    let mut reader = BufReader::new(File::open(path).ok()?);
    let mut mp4_codec = None;
    let file: TaggedFile = if matches!(extension(path).as_str(), "m4a" | "alac" | "m4b") {
        let file = Mp4File::read_from(&mut reader, ParseOptions::new()).ok()?;
        mp4_codec = file.properties().codec();
        file.into()
    } else {
        lofty::read_from(reader.get_mut()).ok()?
    };
    let p = file.properties();
    if p.duration().is_zero() || p.sample_rate().unwrap_or_default() == 0 {
        return None;
    }
    let codec = match file.file_type() {
        FileType::Mp4 => match mp4_codec? {
            Mp4Codec::AAC => "aac",
            Mp4Codec::ALAC => "alac",
            Mp4Codec::MP3 => "mp3",
            Mp4Codec::FLAC => "flac",
            _ => return None,
        },
        FileType::Mpeg => "mp3",
        FileType::Flac => "flac",
        FileType::Opus => "opus",
        FileType::Vorbis => "vorbis",
        FileType::Aac => "aac",
        FileType::WavPack => "wavpack",
        FileType::Ape => "ape",
        FileType::Speex => "speex",
        // The PCM bit depth alone is insufficient to identify float vs integer encoding.
        _ => return None,
    };
    let mut result = Tags {
        duration: p.duration().as_secs_f64(),
        codec: codec.into(),
        sample_rate: p.sample_rate().unwrap_or_default(),
        bitrate: p
            .audio_bitrate()
            .or(p.overall_bitrate())
            .unwrap_or_default(),
        embedded_cover: file.tags().iter().any(|t| !t.pictures().is_empty()),
        ..Default::default()
    };
    if let Some(t) = file.primary_tag().or_else(|| file.first_tag()) {
        let get = |key| text(t.get_string(key).unwrap_or_default());
        result.title = text(&t.title().unwrap_or_default());
        result.replay_gain = tag_number(&get(ItemKey::ReplayGainTrackGain), -40., 20.);
        result.peak = tag_number(&get(ItemKey::ReplayGainTrackPeak), 0.00001, 32.);
        result.explicit = explicit(&get(ItemKey::ParentalAdvisory), &result.title);
        result.artist = text(&t.artist().unwrap_or_default());
        result.album = text(&t.album().unwrap_or_default());
        result.genre = text(&t.genre().unwrap_or_default());
        result.album_artist = get(ItemKey::AlbumArtist);
        result.release_id = get(ItemKey::MusicBrainzReleaseId);
        result.recording_id = get(ItemKey::MusicBrainzRecordingId);
        result.artist_mbid = get(ItemKey::MusicBrainzArtistId);
        result.isrc = get(ItemKey::Isrc);
        result.composer = get(ItemKey::Composer);
        result.producer = get(ItemKey::Producer);
        result.lyricist = get(ItemKey::Lyricist);
        result.mood = get(ItemKey::Mood);
        result.bpm = tag_number(&get(ItemKey::Bpm), 20., 400.)
            .or_else(|| tag_number(&get(ItemKey::IntegerBpm), 20., 400.))
            .map(|x| x.round() as u32);
        result.year = t.date().map_or(0, |ts| ts.year.into());
        result.disc = t.disk().unwrap_or(1);
        result.track = t.track().unwrap_or(0);
        result.artists = t
            .get_strings(ItemKey::TrackArtists)
            .map(text)
            .filter(|s| !s.is_empty())
            .take(10)
            .collect();
        if result.artists.is_empty() {
            result.artists = t
                .get_strings(ItemKey::TrackArtist)
                .map(text)
                .filter(|s| !s.is_empty())
                .take(10)
                .collect();
        }
    }
    Some(result)
}

async fn ffprobe(path: &Path) -> Option<Tags> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            FORMATS,
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut buf = Vec::new();
    const MAX: u64 = 4 * 1024 * 1024;
    tokio::time::timeout(Duration::from_secs(30), async {
        child
            .stdout
            .take()?
            .take(MAX + 1)
            .read_to_end(&mut buf)
            .await
            .ok()?;
        if buf.len() as u64 > MAX || !child.wait().await.ok()?.success() {
            return None;
        }
        Some(())
    })
    .await
    .ok()??;
    let data: Value = serde_json::from_slice(&buf).ok()?;
    let streams = data["streams"].as_array()?;
    let audio = streams.iter().find(|t| t["codec_type"] == "audio")?;
    let fmt = &data["format"];
    let tag = |key: &str| {
        [audio, fmt]
            .iter()
            .find_map(|s| {
                s["tags"]
                    .as_object()?
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(key))?
                    .1
                    .as_str()
            })
            .map(text)
            .unwrap_or_default()
    };
    let num = |key: &str| {
        tag(key)
            .split('/')
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0)
    };
    let parse = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str()?.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.)
    };
    let date = tag("date");
    let album_artist = tag("album_artist");
    Some(Tags {
        title: tag("title"),
        replay_gain: tag_number(&tag("replaygain_track_gain"), -40., 20.),
        peak: tag_number(&tag("replaygain_track_peak"), 0.00001, 32.),
        explicit: explicit(&tag("itunesadvisory"), &tag("title")),
        artist: tag("artist"),
        album: tag("album"),
        album_artist: if album_artist.is_empty() {
            tag("albumartist")
        } else {
            album_artist
        },
        genre: tag("genre"),
        release_id: tag("musicbrainz_albumid"),
        recording_id: tag("musicbrainz_trackid"),
        artist_mbid: tag("musicbrainz_artistid"),
        isrc: tag("isrc"),
        composer: tag("composer"),
        producer: tag("producer"),
        lyricist: tag("lyricist"),
        mood: tag("mood"),
        bpm: tag_number(&tag("bpm"), 20., 400.).map(|x| x.round() as u32),
        year: date
            .get(..4)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| num("year")),
        disc: num("disc").max(1),
        track: num("track"),
        duration: parse(&fmt["duration"])
            .or_else(|| parse(&audio["duration"]))
            .unwrap_or_default(),
        codec: text(audio["codec_name"].as_str()?),
        sample_rate: parse(&audio["sample_rate"]).unwrap_or(0.) as u32,
        bitrate: (parse(&audio["bit_rate"])
            .or_else(|| parse(&fmt["bit_rate"]))
            .unwrap_or(0.)
            / 1000.)
            .round() as u32,
        embedded_cover: streams
            .iter()
            .any(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] == 1),
        artists: vec![],
    })
}

/// Called only on the scan's blocking worker. In particular this must never
/// block either of the two HTTP event-loop threads.
pub fn read(path: &Path) -> Option<Tags> {
    std::panic::catch_unwind(|| native(path))
        .ok()
        .flatten()
        .or_else(|| tokio::runtime::Handle::current().block_on(ffprobe(path)))
}

impl Tags {
    pub fn display(mut self, relative: &Path) -> Self {
        if self.title.is_empty() {
            self.title = text(&relative.file_stem().unwrap_or_default().to_string_lossy());
        }
        let parent = relative.parent().unwrap_or(Path::new(""));
        if self.artist.is_empty() {
            self.artist = self
                .artists
                .first()
                .cloned()
                .or_else(|| parent.parent()?.file_name()?.to_str().map(text))
                .unwrap_or_else(|| "Unknown artist".into());
        }
        if self.artists.is_empty() {
            self.artists.push(self.artist.clone());
        }
        if self.album_artist.is_empty() {
            self.album_artist = self.artist.clone();
        }
        if self.album.is_empty() {
            self.album = parent
                .file_name()
                .and_then(|s| s.to_str())
                .map(text)
                .unwrap_or_else(|| "Unknown album".into());
        }
        self.disc = self.disc.max(1);
        self
    }
}
