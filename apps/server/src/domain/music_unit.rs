//! A track owns its embedded metadata and its named lyric/subtitle variants.
//! Album artwork, CUE sheets and other shared material belong to the album.
use std::path::Path;

use unicode_normalization::UnicodeNormalization;

pub fn is_lyric(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| {
        super::lyrics::EXTENSIONS
            .into_iter()
            .any(|supported| extension.eq_ignore_ascii_case(supported))
    })
}

/// Only strip a recognized language suffix. In particular, keep edition names
/// such as `Song.Live` and `Song (Live)` intact. A literal audio stem takes
/// precedence over this fallback when both exist in the same directory.
pub fn language_base(stem: &str) -> Option<&str> {
    let (base, language) = stem.rsplit_once('.')?;
    if base.is_empty() || language.len() > 24 {
        return None;
    }
    let code = language.to_ascii_lowercase();
    if matches!(
        code.as_str(),
        "繁体"
            | "繁體"
            | "繁体中文"
            | "繁體中文"
            | "简体中文"
            | "簡體中文"
            | "英语"
            | "英語"
            | "日语"
            | "日語"
            | "日本語"
            | "韩语"
            | "韓語"
            | "한국어"
            | "jp"
            | "简体"
            | "簡體"
            | "中文"
            | "英文"
            | "日文"
            | "韩文"
            | "韓文"
            | "简中"
            | "簡中"
            | "繁中"
            | "国语"
            | "國語"
            | "粤语"
            | "粵語"
            | "中英"
            | "双语"
            | "雙語"
            | "chs"
            | "cht"
            | "hans"
            | "hant"
            | "chinese"
            | "english"
            | "japanese"
            | "korean"
    ) {
        return Some(base);
    }
    let mut parts = code.split(['-', '_']);
    let primary = parts.next()?;
    let supported = match primary.len() {
        2 => "aa ab ae af ak am an ar as av ay az ba be bg bh bi bm bn bo br bs ca ce ch co cr cs cu cv cy da de dv dz ee el en eo es et eu fa ff fi fj fo fr fy ga gd gl gn gu gv ha he hi ho hr ht hu hy hz ia id ie ig ii ik io is it iu ja jv ka kg ki kj kk kl km kn ko kr ks ku kv kw ky la lb lg li ln lo lt lu lv mg mh mi mk ml mn mr ms mt my na nb nd ne ng nl nn no nr nv ny oc oj om or os pa pi pl ps pt qu rm rn ro ru rw sa sc sd se sg si sk sl sm sn so sq sr ss st su sv sw ta te tg th ti tk tl tn to tr ts tt tw ty ug uk ur uz ve vi vo wa wo xh yi yo za zh zu"
            .split_ascii_whitespace().any(|code| code == primary),
        3 => matches!(primary, "zho" | "chi" | "cmn" | "yue" | "eng" | "jpn" | "kor" | "fra" | "fre" | "deu" | "ger" | "spa" | "ita" | "por" | "rus" | "nld" | "dut" | "pol" | "tur" | "hin" | "tha" | "vie" | "ind" | "ara" | "und"),
        _ => false,
    };
    if !supported {
        return None;
    }
    let mut subtag = parts.next();
    if subtag.is_some_and(|s| s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphabetic())) {
        subtag = parts.next();
    }
    if let Some(region) = subtag
        && !(region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic())
            || region.len() == 3 && region.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    parts.next().is_none().then_some(base)
}

pub(crate) fn stem(name: &str) -> &str {
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
}

pub(crate) fn stem_key(stem: &str) -> String {
    if stem.is_ascii() {
        stem.to_ascii_lowercase()
    } else {
        stem.nfc().flat_map(char::to_lowercase).collect()
    }
}

/// Returns the complete suffix, including the leading dot and language, using
/// the lyric's actual byte offsets (the audio name can have another spelling).
pub fn lyric_suffix<'a>(audio: &str, lyric: &'a str) -> Option<&'a str> {
    if !is_lyric(lyric) || Path::new(audio).parent() != Path::new(lyric).parent() {
        return None;
    }
    let audio_stem = stem_key(stem(audio));
    let lyric_stem = stem(lyric);
    let base = if stem_key(lyric_stem) == audio_stem {
        lyric_stem
    } else {
        language_base(lyric_stem).filter(|base| stem_key(base) == audio_stem)?
    };
    let name = Path::new(lyric).file_name()?.to_str()?;
    name.strip_prefix(base)
}

pub(crate) fn lyric_suffix_key(audio: &str, lyric: &str) -> Option<String> {
    lyric_suffix(audio, lyric).map(stem_key)
}

/// Content evidence for a strict, location-independent comparison. A verified
/// whole-file digest covers audio, private tags, embedded art and every lyric
/// track, including fields omitted from the media projection.
#[derive(Debug)]
pub struct MusicUnit {
    file: Option<blake3::Hash>,
    // Only verified, content-equivalent aliases share a suffix in this mapping.
    sidecars: Option<std::collections::BTreeMap<String, blake3::Hash>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnitComparison {
    Identical,
    DifferentFile,
    DifferentSidecars,
    InsufficientEvidence,
}

impl MusicUnit {
    /// `None` denotes an incomplete inspection, `Some(empty)` a verified
    /// absence. Inputs are relative paths and whole-file BLAKE3 digests.
    pub fn from_evidence<'a>(
        audio: &str,
        file_digest: &str,
        lyrics: Option<impl IntoIterator<Item = (&'a str, &'a str)>>,
    ) -> Self {
        let sidecars = lyrics.and_then(|entries| {
            let mut by_suffix = std::collections::BTreeMap::new();
            for (path, digest) in entries {
                let key = lyric_suffix_key(audio, path)?;
                let hash = blake3::Hash::from_hex(digest).ok()?;
                if by_suffix
                    .insert(key, hash)
                    .is_some_and(|prior| prior != hash)
                {
                    return None;
                }
            }
            Some(by_suffix)
        });
        Self {
            file: blake3::Hash::from_hex(file_digest).ok(),
            sidecars,
        }
    }

    pub fn compare(&self, other: &Self) -> UnitComparison {
        match (self.file, other.file, &self.sidecars, &other.sidecars) {
            (Some(a), Some(b), Some(left), Some(right)) => {
                if a != b {
                    UnitComparison::DifferentFile
                } else if left != right {
                    UnitComparison::DifferentSidecars
                } else {
                    UnitComparison::Identical
                }
            }
            _ => UnitComparison::InsufficientEvidence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_edition_and_parent_while_matching_language_variants() {
        for suffix in [
            ".lrc",
            ".zh.lrc",
            ".en.sRt",
            ".繁体.lrc",
            ".zh-Hant-TW.ass",
            ".pt_BR.VTT",
        ] {
            assert_eq!(
                lyric_suffix("a/简单爱.flac", &format!("a/简单爱{suffix}")),
                Some(suffix)
            );
        }
        for other in [
            "b/简单爱.lrc",
            "a/简单爱 (Live).lrc",
            "a/简单爱.Live.srt",
            "a/简单爱.mix.lrc",
            "a/简单爱.en.pdf",
            "a/简单爱.en-live-remix.lrc",
        ] {
            assert_eq!(lyric_suffix("a/简单爱.flac", other), None);
        }
    }
}
