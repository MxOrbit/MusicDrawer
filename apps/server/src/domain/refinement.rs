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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TagPatch {
    pub set: EditableTags,
    pub clear: Vec<EditField>,
}

impl TagPatch {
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
#[serde(deny_unknown_fields)]
pub struct RefinementEdit {
    pub path: String,
    pub revision: String,
    #[serde(default)]
    pub set: EditableTags,
    #[serde(default)]
    pub clear: Vec<EditField>,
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

#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct RefinementFolder {
    pub directories: Vec<String>,
    pub files: Vec<String>,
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
            serde_json::from_str::<RefinementEdit>(
                r#"{"path":"x.mp3","revision":"v","set":{"title":"t"},"unknown":"x"}"#
            )
            .is_err()
        );
    }
}
