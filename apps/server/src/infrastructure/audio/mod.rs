mod albums;
pub mod duplicates;
pub mod tagging;
pub(crate) mod viewer;

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, FileType, TaggedFile, TaggedFileExt};
use lofty::mp4::Mp4File;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use rustix::fd::AsFd;
use rustix::fs::{AtFlags, FileType as EntryType, Mode, OFlags, openat, statat};
use rustix::io::Errno;

use crate::domain::media::Media;
use crate::domain::organization::AlbumTags;

use super::filesystem::{FileIdentity, LRC_EXTENSIONS, open_parent};

pub(crate) const MUSIC_EXTENSIONS: [&str; 7] = ["mp3", "flac", "m4a", "ogg", "oga", "opus", "wav"];

fn supported_types(path: &Path) -> &'static [FileType] {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => &[FileType::Mpeg],
        Some("flac") => &[FileType::Flac],
        Some("m4a") => &[FileType::Mp4],
        Some("ogg" | "oga") => &[FileType::Vorbis, FileType::Opus, FileType::Speex],
        Some("opus") => &[FileType::Opus],
        Some("wav") => &[FileType::Wav],
        _ => &[],
    }
}

pub(crate) fn is_music(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            MUSIC_EXTENSIONS
                .iter()
                .any(|supported| extension.eq_ignore_ascii_case(supported))
        })
}

pub(super) fn open_regular_file(directory: impl AsFd, name: &str) -> Result<File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(openat(directory, name, flags, Mode::empty())?);
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

/// Read existing metadata on a blocking worker.
pub fn read(root: &Path, path: &str) -> Result<Media> {
    read_with_identity(root, path).map(|(media, _)| media)
}

pub fn read_with_identity(root: &Path, path: &str) -> Result<(Media, FileIdentity)> {
    read_snapshot(root, path, false).map(|(media, identity, _)| (media, identity))
}

/// Read the display metadata and release evidence from the same open audio file.
pub fn read_albums(root: &Path, path: &str) -> Result<(Media, FileIdentity, AlbumTags)> {
    read_snapshot(root, path, true)
}

fn read_snapshot(
    root: &Path,
    path: &str,
    include_albums: bool,
) -> Result<(Media, FileIdentity, AlbumTags)> {
    let supported = supported_types(Path::new(path));
    ensure!(
        !supported.is_empty(),
        "unsupported music extension in {path:?}"
    );
    let (parent, name) = open_parent(root, path)?;
    let file =
        open_regular_file(&parent, name).with_context(|| format!("open music file {path:?}"))?;
    let identity = FileIdentity::from_file(&file)?;
    let options = ParseOptions::new().read_properties(false);
    let probe = Probe::new(BufReader::new(&file))
        .options(options)
        .guess_file_type()
        .with_context(|| format!("identify music file {path:?}"))?;
    ensure!(
        probe
            .file_type()
            .is_some_and(|kind| supported.contains(&kind)),
        "unrecognized or unexpected audio container in {path:?}"
    );
    let (tagged, albums) = if include_albums && probe.file_type() == Some(FileType::Mp4) {
        // The generic MP4 conversion drops all but the first data atom per key.
        let mp4 = Mp4File::read_from(&mut probe.into_inner(), options)
            .with_context(|| format!("read tags in {path:?}"))?;
        let albums = mp4.ilst().map(albums::mp4_tags).unwrap_or_default();
        (mp4.into(), albums)
    } else {
        let tagged = probe
            .read()
            .with_context(|| format!("read tags in {path:?}"))?;
        let albums = if include_albums {
            albums::generic_tags(&tagged)
        } else {
            AlbumTags::default()
        };
        (tagged, albums)
    };

    ensure!(
        identity == FileIdentity::from_file(&file)?,
        "music file changed while reading tags in {path:?}"
    );

    let media = media_snapshot(&tagged, lrc_bytes(&parent, name)?);
    Ok((media, identity, albums))
}

fn media_snapshot(tagged: &TaggedFile, sidecar_bytes: Option<u64>) -> Media {
    let primary = tagged.primary_tag();
    let tags = primary.into_iter().chain(
        tagged
            .tags()
            .iter()
            .filter(|tag| primary.is_none_or(|primary| !std::ptr::eq(*tag, primary))),
    );

    let lyrics_bytes = tags.clone().fold(sidecar_bytes, |total, tag| {
        let text = tag
            .get_strings(ItemKey::Lyrics)
            .chain(tag.get_strings(ItemKey::UnsyncLyrics))
            .map(|line| line.len() as u64)
            .reduce(|a, b| a + b);
        // Count timed lyrics once when the ID3 also carries a plain rendition.
        let embedded = text.or_else(|| {
            tagging::sync_lyrics(tag).map(|lines| {
                lines.iter().map(|(_, line)| line.len() as u64).sum::<u64>()
                    + lines.len().saturating_sub(1) as u64
            })
        });
        match (total, embedded) {
            (Some(a), Some(b)) => Some(a + b),
            (value, None) | (None, value) => value,
        }
    });

    Media {
        title: tags
            .clone()
            .find_map(|tag| tag.title().map(|value| value.into_owned())),
        artist: tags
            .clone()
            .find_map(|tag| tag.artist().map(|value| value.into_owned())),
        album: tags
            .clone()
            .find_map(|tag| tag.album().map(|value| value.into_owned())),
        album_artist: tags
            .clone()
            .find_map(|tag| tag.get_string(ItemKey::AlbumArtist).map(str::to_owned)),
        date: tags.clone().find_map(|tag| {
            [ItemKey::RecordingDate, ItemKey::ReleaseDate, ItemKey::Year]
                .into_iter()
                .find_map(|key| tag.get_string(key))
                .map(str::to_owned)
        }),
        disc: tags.clone().find_map(Accessor::disk),
        track: tags.clone().find_map(Accessor::track),
        has_cover: tags.clone().any(|tag| !tag.pictures().is_empty()),
        lyrics_bytes,
    }
}

fn lrc_bytes(directory: impl AsFd, name: &str) -> Result<Option<u64>> {
    // Prefer the conventional lowercase extension if multiple variants coexist.
    for extension in LRC_EXTENSIONS {
        let sidecar = Path::new(name).with_extension(extension);
        match statat(&directory, sidecar, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if EntryType::from_raw_mode(stat.st_mode) == EntryType::RegularFile => {
                return Ok(Some(u64::try_from(stat.st_size)?));
            }
            Ok(_) | Err(Errno::NOENT) => {}
            Err(error) => return Err(error).context("inspect paired LRC"),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::config::WriteOptions;
    use lofty::picture::{MimeType, Picture, PictureType};
    use lofty::tag::{Tag, TagExt, TagType};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    pub(super) fn write_wav(path: &Path) -> Result<()> {
        let audio = [0; 160];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36_u32 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt ");
        wave.extend(16_u32.to_le_bytes());
        wave.extend(1_u16.to_le_bytes()); // PCM format
        wave.extend(1_u16.to_le_bytes()); // Mono
        wave.extend(8000_u32.to_le_bytes());
        wave.extend(16000_u32.to_le_bytes());
        wave.extend(2_u16.to_le_bytes()); // Block alignment
        wave.extend(16_u16.to_le_bytes());
        wave.extend(b"data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        fs::write(path, wave)?;
        Ok(())
    }

    #[test]
    fn reads_tags_cover_and_lyric_sizes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let sound = root.join("song.WAV");
        write_wav(&sound)?;
        assert_eq!(read(&root, "song.WAV")?, Media::default());

        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Title".into());
        tag.set_artist("Artist".into());
        tag.set_album("Album".into());
        tag.set_track(7);
        let embedded_lyrics = "歌詞";
        tag.insert_text(ItemKey::UnsyncLyrics, embedded_lyrics.into());
        // A 1×1 binary PPM image embedded in an APIC frame.
        tag.push_picture(
            Picture::unchecked(b"P6\n1 1\n255\n\xff\0\0".to_vec())
                .mime_type(MimeType::from_str("image/x-portable-pixmap"))
                .pic_type(PictureType::CoverFront)
                .build(),
        );
        tag.save_to_path(&sound, WriteOptions::default())?;
        let lrc = b"[00:00.00]Line";
        fs::write(root.join("song.LRC"), lrc)?;
        assert_eq!(
            read(&root, "song.WAV")?,
            Media {
                title: Some("Title".into()),
                artist: Some("Artist".into()),
                album: Some("Album".into()),
                track: Some(7),
                has_cover: true,
                lyrics_bytes: Some((embedded_lyrics.len() + lrc.len()) as u64),
                ..Media::default()
            }
        );
        Ok(())
    }

    #[test]
    fn rejects_symlink_paths_and_invalid_media() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::create_dir(root.join("album"))?;
        write_wav(&root.join("album/song.wav"))?;
        symlink("album", root.join("alias"))?;
        symlink("album/song.wav", root.join("link.wav"))?;
        fs::copy(root.join("album/song.wav"), root.join("mislabeled.mp3"))?;
        fs::write(root.join("invalid.flac"), b"bad audio")?;
        fs::write(root.join("lyric.txt"), b"outside sidecar")?;
        symlink("../lyric.txt", root.join("album/song.lrc"))?;
        for path in [
            "link.wav",
            "alias/song.wav",
            "mislabeled.mp3",
            "invalid.flac",
            "../song.wav",
            "lyric.txt",
        ] {
            assert!(read(&root, path).is_err(), "{path}");
        }
        assert_eq!(read(&root, "album/song.wav")?.lyrics_bytes, None);
        Ok(())
    }

    #[test]
    #[ignore = "requires ffmpeg with MP3, AAC, Vorbis and Opus encoders"]
    fn reads_locally_generated_container_fixtures() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for (extension, encoder) in [
            ("mp3", "libmp3lame"),
            ("flac", "flac"),
            ("m4a", "aac"),
            ("ogg", "vorbis"),
            ("oga", "vorbis"),
            ("opus", "libopus"),
            ("wav", "pcm_s16le"),
        ] {
            let name = format!("music.{extension}");
            let output = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=0.2",
                    "-strict",
                    "experimental",
                    "-ac",
                    "2",
                    "-c:a",
                    encoder,
                    "-metadata",
                    "title=Fixture Title",
                    "-metadata",
                    "artist=Fixture Artist",
                    "-metadata",
                    "album=Fixture Album",
                    "-metadata",
                    "track=3/9",
                ])
                .arg(root.join(&name))
                .output()?;
            assert!(
                output.status.success(),
                "{name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let media = read(&root, &name)?;
            assert_eq!(media.title.as_deref(), Some("Fixture Title"), "{name}");
            assert_eq!(media.artist.as_deref(), Some("Fixture Artist"), "{name}");
            assert_eq!(media.album.as_deref(), Some("Fixture Album"), "{name}");
            // FFmpeg's WAV muxer omits the track field. The ID3-in-WAV test
            // above covers track extraction for that container.
            let track = (extension != "wav").then_some(3);
            assert_eq!(media.track, track, "{name}");
            assert!(!media.has_cover, "{name}");
            assert_eq!(media.lyrics_bytes, None, "{name}");
        }
        Ok(())
    }
}
