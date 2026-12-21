use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::tagging::{Artwork, TagField};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EditableTags {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lyricist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conductor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copyright: Option<String>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub date: Option<String>,
    pub recording_id: Option<String>,
    pub release_id: Option<String>,
    /// Embedded lyrics. An adjacent LRC is a separate file.
    pub lyrics: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum EditField {
    Genre,
    Composer,
    Lyricist,
    Conductor,
    Isrc,
    Publisher,
    Copyright,
    Title,
    Artist,
    Album,
    AlbumArtist,
    Date,
    RecordingId,
    ReleaseId,
    Lyrics,
    Track,
    Disc,
}

impl From<EditField> for TagField {
    fn from(field: EditField) -> Self {
        match field {
            EditField::Genre => Self::Genre,
            EditField::Composer => Self::Composer,
            EditField::Lyricist => Self::Lyricist,
            EditField::Conductor => Self::Conductor,
            EditField::Isrc => Self::Isrc,
            EditField::Publisher => Self::Publisher,
            EditField::Copyright => Self::Copyright,
            EditField::Title => Self::Title,
            EditField::Artist => Self::Artist,
            EditField::Album => Self::Album,
            EditField::AlbumArtist => Self::AlbumArtist,
            EditField::Date => Self::Date,
            EditField::RecordingId => Self::RecordingId,
            EditField::ReleaseId => Self::ReleaseId,
            EditField::Lyrics => Self::Lyrics,
            EditField::Track => Self::Track,
            EditField::Disc => Self::Disc,
        }
    }
}

impl EditField {
    pub(crate) const ALL: [Self; 17] = [
        Self::Genre,
        Self::Composer,
        Self::Lyricist,
        Self::Conductor,
        Self::Isrc,
        Self::Publisher,
        Self::Copyright,
        Self::Title,
        Self::Artist,
        Self::Album,
        Self::AlbumArtist,
        Self::Date,
        Self::RecordingId,
        Self::ReleaseId,
        Self::Lyrics,
        Self::Track,
        Self::Disc,
    ];

    pub(crate) fn supplied_by(self, tags: &EditableTags) -> bool {
        match self {
            Self::Genre => tags.genre.is_some(),
            Self::Composer => tags.composer.is_some(),
            Self::Lyricist => tags.lyricist.is_some(),
            Self::Conductor => tags.conductor.is_some(),
            Self::Isrc => tags.isrc.is_some(),
            Self::Publisher => tags.publisher.is_some(),
            Self::Copyright => tags.copyright.is_some(),
            Self::Title => tags.title.is_some(),
            Self::Artist => tags.artist.is_some(),
            Self::Album => tags.album.is_some(),
            Self::AlbumArtist => tags.album_artist.is_some(),
            Self::Date => tags.date.is_some(),
            Self::RecordingId => tags.recording_id.is_some(),
            Self::ReleaseId => tags.release_id.is_some(),
            Self::Lyrics => tags.lyrics.is_some(),
            Self::Track => tags.track.is_some(),
            Self::Disc => tags.disc.is_some(),
        }
    }

    pub(crate) const fn release_common(self) -> bool {
        matches!(
            self,
            Self::Album | Self::AlbumArtist | Self::Date | Self::ReleaseId
        )
    }
}

impl EditableTags {
    pub(crate) fn select(&self, included: impl Fn(EditField) -> bool) -> Self {
        use EditField::*;
        Self {
            genre: included(Genre).then(|| self.genre.clone()).flatten(),
            composer: included(Composer).then(|| self.composer.clone()).flatten(),
            lyricist: included(Lyricist).then(|| self.lyricist.clone()).flatten(),
            conductor: included(Conductor)
                .then(|| self.conductor.clone())
                .flatten(),
            isrc: included(Isrc).then(|| self.isrc.clone()).flatten(),
            publisher: included(Publisher)
                .then(|| self.publisher.clone())
                .flatten(),
            copyright: included(Copyright)
                .then(|| self.copyright.clone())
                .flatten(),
            title: included(Title).then(|| self.title.clone()).flatten(),
            artist: included(Artist).then(|| self.artist.clone()).flatten(),
            album: included(Album).then(|| self.album.clone()).flatten(),
            album_artist: included(AlbumArtist)
                .then(|| self.album_artist.clone())
                .flatten(),
            date: included(Date).then(|| self.date.clone()).flatten(),
            recording_id: included(RecordingId)
                .then(|| self.recording_id.clone())
                .flatten(),
            release_id: included(ReleaseId)
                .then(|| self.release_id.clone())
                .flatten(),
            lyrics: included(Lyrics).then(|| self.lyrics.clone()).flatten(),
            track: self.track.filter(|_| included(Track)),
            disc: self.disc.filter(|_| included(Disc)),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LyricVersion {
    pub id: String,
    pub language: Option<String>,
    pub kind: String,
    pub timed: bool,
    pub text: Option<String>,
    pub editable: bool,
    /// Present for a read-only adjacent lyric file.
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LyricEdit {
    /// Omit to add a version.
    pub id: Option<String>,
    pub language: Option<String>,
    pub kind: String,
    /// Omit to remove the identified version.
    pub text: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TagPatch {
    #[serde(default)]
    #[schema(default)]
    pub set: EditableTags,
    #[serde(default)]
    #[schema(default)]
    pub clear: Vec<EditField>,
    /// Single file only. Base64 JPEG or PNG (up to 5 MiB), empty to remove, omitted to keep.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lyric_edits: Vec<LyricEdit>,
}

impl TagPatch {
    pub(crate) fn touches(&self, field: EditField) -> bool {
        field.supplied_by(&self.set)
            || self.clear.contains(&field)
            || (field == EditField::Lyrics && !self.lyric_edits.is_empty())
    }

    pub(crate) fn cover_artwork(&self) -> anyhow::Result<Option<Artwork>> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        const LIMIT: usize = 5 * 1024 * 1024;

        let Some(encoded) = self.cover.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        anyhow::ensure!(encoded.len() <= LIMIT.div_ceil(3) * 4, "cover too large");
        let data = STANDARD.decode(encoded)?;
        anyhow::ensure!(data.len() <= LIMIT, "cover too large");
        let mime = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if data.starts_with(b"\xff\xd8") {
            "image/jpeg"
        } else {
            anyhow::bail!("unsupported cover format");
        };
        Ok(Some(Artwork {
            mime: mime.into(),
            data,
        }))
    }

    pub fn valid(&self) -> bool {
        use EditField::*;
        let values = &self.set;
        let mut changed: HashSet<_> = self.clear.iter().copied().collect();
        if changed.len() != self.clear.len() {
            return false;
        }
        for (field, value) in [
            (Genre, &values.genre),
            (Composer, &values.composer),
            (Lyricist, &values.lyricist),
            (Conductor, &values.conductor),
            (Isrc, &values.isrc),
            (Publisher, &values.publisher),
            (Copyright, &values.copyright),
            (Title, &values.title),
            (Artist, &values.artist),
            (Album, &values.album),
            (AlbumArtist, &values.album_artist),
            (Date, &values.date),
            (RecordingId, &values.recording_id),
            (ReleaseId, &values.release_id),
            (Lyrics, &values.lyrics),
        ] {
            let Some(value) = value else { continue };
            if !changed.insert(field)
                || value.trim().is_empty()
                || value.contains('\0')
                || (matches!(field, RecordingId | ReleaseId)
                    && !Uuid::parse_str(value).is_ok_and(|id| !id.is_nil()))
            {
                return false;
            }
        }
        for (field, number) in [(Track, values.track), (Disc, values.disc)] {
            if let Some(number) = number
                && (number == 0 || !changed.insert(field))
            {
                return false;
            }
        }
        if !self.lyric_edits.is_empty() {
            let mut ids = HashSet::new();
            if !changed.insert(Lyrics) || self.lyric_edits.len() > 64 {
                return false;
            }
            for edit in &self.lyric_edits {
                if edit
                    .id
                    .as_ref()
                    .is_some_and(|id| id.is_empty() || id.len() > 128 || !ids.insert(id))
                    || (edit.id.is_none() && edit.text.is_none())
                    || !matches!(
                        edit.kind.as_str(),
                        "lyrics" | "translation" | "romanization" | "subtitles"
                    )
                    || edit.text.as_ref().is_some_and(|text| {
                        text.len() > 256 * 1024
                            || text.trim().is_empty()
                            || text.contains('\0')
                            || edit.language.as_deref().is_some_and(|code| {
                                code.len() != 3 || !code.bytes().all(|b| b.is_ascii_lowercase())
                            })
                    })
                {
                    return false;
                }
            }
        }
        (!changed.is_empty() || self.cover.is_some()) && self.cover_artwork().is_ok()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct RefinementFile {
    pub path: String,
    /// Opaque version of the inspected local file. Submit it with an edit.
    pub revision: String,
    pub tags: EditableTags,
    pub has_cover: bool,
    /// Whether the primary tag contains a front picture, even when it cannot be previewed.
    #[serde(default)]
    pub has_front_cover: bool,
    #[serde(default)]
    pub front_cover_unavailable: bool,
    pub lyrics_bytes: Option<u64>,
    #[serde(default)]
    pub lyric_versions: Vec<LyricVersion>,
    #[serde(skip)]
    #[schema(ignore)]
    pub(crate) duration_ms: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RefinementFileView {
    pub file_id: String,
    #[serde(default)]
    pub locked_fields: Vec<TagField>,
    #[serde(flatten)]
    pub file: RefinementFile,
}

pub(crate) const fn prefer_cache_default() -> bool {
    true
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RefinementRequest {
    BulkPatch {
        #[schema(min_items = 1)]
        file_ids: Vec<String>,
        patch: TagPatch,
    },
    Release {
        #[schema(min_items = 1)]
        file_ids: Vec<String>,
        release: ReleaseReference,
        matches: Vec<ReleaseMatch>,
        scope: ReleaseScope,
        #[schema(min_items = 1)]
        fields: Vec<EditField>,
        /// Use a valid cached release detail before requesting a fresh copy. Defaults to true.
        #[serde(default = "prefer_cache_default")]
        prefer_cache: bool,
    },
    SingleFile {
        file_id: String,
        revision: String,
        patch: TagPatch,
    },
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReference {
    pub source: Catalog,
    pub id: String,
    pub revision: String,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseMatch {
    pub file_id: String,
    /// Zero-based index in the versioned release's track list.
    pub track_index: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseScope {
    Matched,
    All,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RefinementPreview {
    /// Submit this exact confirmation to queue the reviewed change.
    pub confirmation_id: Option<String>,
    pub selected_count: usize,
    pub target_count: usize,
    pub matched_count: usize,
    pub unavailable_file_ids: Vec<String>,
    pub field_counts: Vec<RefinementFieldCount>,
    #[serde(default)]
    pub cover_changed: bool,
    #[serde(default)]
    pub cover_replaced: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RefinementFieldCount {
    pub field: EditField,
    pub count: usize,
    pub replaced_count: usize,
}

#[derive(Debug)]
pub struct RevisionChanged;

impl std::fmt::Display for RevisionChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("file changed since it was opened for editing")
    }
}
impl std::error::Error for RevisionChanged {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Catalog {
    Musicbrainz,
    Discogs,
    Qqmusic,
    Netease,
    Kugou,
    Migu,
    Kuwo,
}

#[derive(Clone, Copy, Debug)]
pub enum CatalogAccessError {
    VerificationRequired,
    RateLimited,
}

impl CatalogAccessError {
    pub fn code(self) -> &'static str {
        match self {
            Self::VerificationRequired => "catalog_verification_required",
            Self::RateLimited => "catalog_rate_limited",
        }
    }
}

impl std::fmt::Display for CatalogAccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CatalogAccessError {}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    #[default]
    Album,
    Track,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReleaseSummary {
    pub source: Catalog,
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub date: Option<String>,
    pub country: Option<String>,
    pub catalog_number: Option<String>,
    pub format: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReleaseDetail {
    pub release: ReleaseSummary,
    pub tracks: Vec<EditableTags>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct VersionedRelease {
    pub release: ReleaseSummary,
    pub tracks: Vec<EditableTags>,
    /// Public song pages in track order. Some catalogs only expose release pages.
    pub track_urls: Vec<Option<String>>,
    pub revision: String,
    #[serde(skip)]
    #[schema(ignore)]
    pub(crate) track_ids: Vec<Option<String>>,
}

impl Catalog {
    fn track_url(self, id: &str) -> Option<String> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        let numeric = id.bytes().all(|b| b.is_ascii_digit());
        match self {
            Self::Musicbrainz => Some(format!("https://musicbrainz.org/recording/{id}")),
            Self::Netease if numeric => Some(format!("https://music.163.com/song?id={id}")),
            Self::Kuwo if numeric => Some(format!("https://www.kuwo.cn/play_detail/{id}")),
            Self::Qqmusic if id.len() == 14 => {
                Some(format!("https://y.qq.com/n/ryqq/songDetail/{id}"))
            }
            Self::Kugou if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                Some(format!("https://www.kugou.com/song/#hash={id}"))
            }
            _ => None,
        }
    }
}

impl ReleaseDetail {
    pub(crate) fn versioned(
        self,
        track_ids: Vec<Option<String>>,
    ) -> anyhow::Result<VersionedRelease> {
        anyhow::ensure!(
            self.tracks.len() == track_ids.len(),
            "release track identities do not align with its track list"
        );
        let revision = blake3::hash(&serde_json::to_vec(&(&self, &track_ids))?)
            .to_hex()
            .to_string();
        Ok(VersionedRelease {
            track_urls: track_ids
                .iter()
                .map(|id| {
                    id.as_deref()
                        .and_then(|id| self.release.source.track_url(id))
                })
                .collect(),
            release: self.release,
            tracks: self.tracks,
            revision,
            track_ids,
        })
    }
}

impl VersionedRelease {
    pub(crate) fn patch(
        &self,
        track_index: Option<usize>,
        fields: &HashSet<EditField>,
    ) -> TagPatch {
        let common = EditableTags {
            album: Some(self.release.title.clone()),
            album_artist: self.release.artist.clone(),
            date: self.release.date.clone(),
            release_id: (self.release.source == Catalog::Musicbrainz)
                .then(|| self.release.id.clone()),
            ..Default::default()
        };
        let mut set = common.select(|field| fields.contains(&field));
        if let Some(track) = track_index.and_then(|index| self.tracks.get(index)) {
            let track = track.select(|field| !field.release_common() && fields.contains(&field));
            set.title = track.title;
            set.artist = track.artist;
            set.recording_id = track.recording_id;
            set.lyrics = track.lyrics;
            set.track = track.track;
            set.disc = track.disc;
        }
        TagPatch {
            set,
            clear: Vec::new(),
            cover: None,
            lyric_edits: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use utoipa::PartialSchema;

    #[test]
    fn patches_only_touch_explicit_fields_and_reject_contradictory_edits() {
        let patch = |json| serde_json::from_str::<TagPatch>(json).unwrap().valid();
        assert!(patch(r#"{"set":{"track":2},"clear":["date"]}"#));
        assert!(patch(r#"{"clear":["lyrics"]}"#));
        for invalid in [
            "{}",
            r#"{"set":{"artist":" "}}"#,
            r#"{"set":{"disc":0}}"#,
            r#"{"set":{"recording_id":"not-a-recording"}}"#,
            r#"{"set":{"track":2},"clear":["track"]}"#,
            r#"{"clear":["title","title"]}"#,
        ] {
            assert!(!patch(invalid), "{invalid}");
        }
        assert!(
            serde_json::from_str::<RefinementRequest>(
                r#"{"kind":"single_file","file_id":"x","revision":"v","patch":{"set":{"title":"t"}},"unknown":"x"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn only_release_preview_accepts_a_cache_preference() {
        let mut input = json!({
            "kind": "release",
            "file_ids": ["file"],
            "release": {"source": "musicbrainz", "id": "album", "revision": "old"},
            "matches": [{"file_id": "file", "track_index": 0}],
            "scope": "matched",
            "fields": ["title"]
        });
        let default = serde_json::from_value::<RefinementRequest>(input.clone()).unwrap();
        assert!(matches!(
            default,
            RefinementRequest::Release {
                prefer_cache: true,
                ..
            }
        ));
        input["prefer_cache"] = json!(false);
        let refresh = serde_json::from_value::<RefinementRequest>(input).unwrap();
        assert!(matches!(
            refresh,
            RefinementRequest::Release {
                prefer_cache: false,
                ..
            }
        ));
        for input in [
            json!({"kind":"single_file","file_id":"file","revision":"old"}),
            json!({"kind":"bulk_patch","file_ids":["file"]}),
        ] {
            let mut input = input;
            input["patch"] = json!({"set":{"title":"new"}});
            assert!(serde_json::from_value::<RefinementRequest>(input.clone()).is_ok());
            input["prefer_cache"] = json!(false);
            assert!(serde_json::from_value::<RefinementRequest>(input).is_err());
        }

        let schema = serde_json::to_value(RefinementRequest::schema()).unwrap();
        let variants = schema["oneOf"].as_array().unwrap();
        let with_preference = variants
            .iter()
            .filter(|variant| variant["properties"].get("prefer_cache").is_some())
            .collect::<Vec<_>>();
        assert_eq!(with_preference.len(), 1);
        assert_eq!(
            with_preference[0]["properties"]["prefer_cache"]["type"],
            "boolean"
        );
        assert!(
            !with_preference[0]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("prefer_cache"))
        );
    }

    #[test]
    fn provider_track_identity_changes_invalidate_the_revision() {
        let detail = ReleaseDetail {
            release: ReleaseSummary {
                source: Catalog::Qqmusic,
                id: "release".into(),
                title: "Album".into(),
                artist: None,
                date: None,
                country: None,
                catalog_number: None,
                format: None,
            },
            tracks: vec![EditableTags {
                title: Some("Track".into()),
                ..Default::default()
            }],
        };
        assert!(detail.clone().versioned(vec![]).is_err());
        let first = detail
            .clone()
            .versioned(vec![Some("song-a".into())])
            .unwrap();
        let second = detail.versioned(vec![Some("song-b".into())]).unwrap();
        assert_ne!(first.revision, second.revision);
        assert_eq!(first.tracks, second.tracks);
        assert!(
            serde_json::to_value(first)
                .unwrap()
                .get("track_ids")
                .is_none()
        );
    }
}
