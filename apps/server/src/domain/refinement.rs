use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EditableTags {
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

impl EditField {
    pub(crate) const ALL: [Self; 10] = [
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TagPatch {
    pub set: EditableTags,
    pub clear: Vec<EditField>,
}

impl TagPatch {
    pub(crate) fn touches(&self, field: EditField) -> bool {
        field.supplied_by(&self.set) || self.clear.contains(&field)
    }

    pub fn valid(&self) -> bool {
        use EditField::*;
        let values = &self.set;
        let mut changed: HashSet<_> = self.clear.iter().copied().collect();
        if changed.len() != self.clear.len() {
            return false;
        }
        for (field, value) in [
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
        !changed.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct RefinementFile {
    pub path: String,
    /// Opaque version of the inspected local file. Submit it with an edit.
    pub revision: String,
    pub tags: EditableTags,
    pub has_cover: bool,
    pub lyrics_bytes: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RefinementFileView {
    pub file_id: String,
    #[serde(flatten)]
    pub file: RefinementFile,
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
    pub revision: String,
}

impl ReleaseDetail {
    pub(crate) fn versioned(self) -> anyhow::Result<VersionedRelease> {
        let revision = blake3::hash(&serde_json::to_vec(&self)?)
            .to_hex()
            .to_string();
        Ok(VersionedRelease {
            release: self.release,
            tracks: self.tracks,
            revision,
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
