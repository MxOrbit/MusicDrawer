use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::domain::{media::Media, refinement::Catalog, tagging::MatchMode};

use super::{
    AlbumTags, ArchiveReleaseTrack, ArchiveReleaseTrackError, AttachmentPolicy, MAX_PATH_BYTES,
    Part, ReleaseIdentity, ReleaseMode, albums, archive, archive_albums, filename_with_extension,
    relative_component, tag, trim_component,
};
use ArchiveReleaseTrackError::{Missing, Skipped};

const INVALID: ArchiveReleaseTrackError = Skipped("invalid_filename");
const TRACK_TITLE: &str = "{track} - {title}";
const DISC_TRACK_TITLE: &str = "{disc}-{track} - {title}";
const ARTIST_TITLE: &str = "{artist} - {title}";
const TITLE: &str = "{title}";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveMode {
    Full,
    Database,
    #[default]
    Scan,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MusicArchiveOptions {
    #[serde(default)]
    pub mode: ArchiveMode,
    #[serde(default)]
    pub include_target_extras: bool,
    #[serde(default)]
    pub albums: Option<AlbumRule>,
    #[serde(default)]
    pub tracks: Option<TrackRule>,
    #[serde(default = "super::update_cue_by_default")]
    pub update_cue: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AlbumRule {
    #[serde(default)]
    pub destination: Option<String>,
    #[serde(default)]
    pub output: ArchiveOutput,
    #[serde(default)]
    pub conflict: OutputConflict,
    #[serde(default = "archive_albums::default_directory_template")]
    pub directory_template: String,
    #[serde(default)]
    pub custom_directory: bool,
    #[serde(default)]
    pub fallback_directory: Option<String>,
    #[serde(default)]
    pub disc_mode: DiscMode,
    #[serde(default)]
    pub disc_template: Option<String>,
    #[serde(default)]
    pub fallback_disc: Option<String>,
    #[serde(default)]
    pub filename_template: Option<String>,
    #[serde(default)]
    pub custom_filename: bool,
    #[serde(default)]
    pub skip_missing_filename: bool,
    #[serde(default = "enabled")]
    pub merge_albums: bool,
    #[serde(default)]
    pub unit_selection: UnitSelection,
    #[serde(default)]
    pub unify_album_metadata: bool,
    #[serde(default)]
    pub album_metadata_preference: MetadataPreference,
    #[serde(default = "link")]
    pub release_mode: ReleaseMode,
    #[serde(default)]
    pub additional_directory: Option<String>,
    #[serde(default)]
    pub attachment_policy: AttachmentPolicy,
    #[serde(default)]
    pub lookup_release_date: bool,
    #[serde(default = "archive_albums::default_catalogs")]
    pub catalogs: Vec<Catalog>,
    #[serde(default)]
    pub match_mode: MatchMode,
    #[serde(default = "enabled")]
    pub prefer_cache: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackRule {
    #[serde(default)]
    pub destination: Option<String>,
    #[serde(default)]
    pub output: ArchiveOutput,
    #[serde(default)]
    pub conflict: OutputConflict,
    #[serde(default = "archive::default_directory_template")]
    pub directory_template: String,
    #[serde(default)]
    pub custom_directory: bool,
    #[serde(default)]
    pub fallback_directory: Option<String>,
    #[serde(default)]
    pub filename_template: Option<String>,
    #[serde(default)]
    pub custom_filename: bool,
    #[serde(default)]
    pub skip_missing_filename: bool,
    #[serde(default)]
    pub include_album_tracks: bool,
    #[serde(default)]
    pub unit_selection: UnitSelection,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnitStrategy {
    #[default]
    Independent,
    Best,
    Merge,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoserDisposition {
    StandardPath,
    MoveToDirectory,
    #[default]
    Keep,
    Delete,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UnitSelection {
    #[serde(default)]
    pub strategy: UnitStrategy,
    #[serde(default)]
    pub disposition: LoserDisposition,
    #[serde(default)]
    pub directory: Option<String>,
}

impl UnitSelection {
    fn normalize(&mut self, output: ArchiveOutput, organizes: bool) {
        if !organizes || (output == ArchiveOutput::Link && self.strategy == UnitStrategy::Merge) {
            self.strategy = UnitStrategy::Independent;
        }
        if self.strategy == UnitStrategy::Independent || output != ArchiveOutput::Move {
            self.disposition = LoserDisposition::Keep;
        }
        if self.disposition != LoserDisposition::MoveToDirectory {
            self.directory = None;
        }
    }

    pub(crate) fn move_directory(&self) -> Option<&str> {
        self.directory
            .as_deref()
            .filter(|_| self.disposition == LoserDisposition::MoveToDirectory)
    }

    fn valid(&self) -> bool {
        self.disposition != LoserDisposition::MoveToDirectory
            || self.move_directory().is_some_and(|directory| {
                !directory.is_empty() && albums::valid_directory(directory)
            })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MetadataPreference {
    #[default]
    Target,
    Source,
    Online,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveOutput {
    #[default]
    Move,
    Copy,
    Link,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OutputConflict {
    #[default]
    Skip,
    KeepBoth,
}

impl ArchiveOutput {
    fn for_destination(self, destination: Option<&str>) -> Self {
        destination.map_or(Self::Move, |_| self)
    }

    pub fn effective_conflict(self, conflict: OutputConflict) -> OutputConflict {
        match self {
            Self::Move => OutputConflict::KeepBoth,
            Self::Copy | Self::Link => conflict,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiscMode {
    #[default]
    Auto,
    Flat,
    Custom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicBranch {
    Album,
    Track,
}

/// The job already contains normalized rules. Each destination carries the
/// applicable decision, including whether it owns shared attachments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OutputPolicy {
    pub mode: ArchiveOutput,
    pub conflict: OutputConflict,
    pub sidecars: Option<MusicBranch>,
}

impl TrackRule {
    pub(crate) fn primary_output(&self) -> OutputPolicy {
        OutputPolicy {
            mode: self.output,
            conflict: self.conflict,
            sidecars: (self.destination.is_some()
                && (self.output != ArchiveOutput::Move || self.include_album_tracks))
                .then_some(MusicBranch::Track),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MusicTarget {
    pub path: String,
    pub missing: Vec<String>,
    pub kept_filename: bool,
}

fn enabled() -> bool {
    true
}

fn link() -> ReleaseMode {
    ReleaseMode::Link
}

impl Default for MusicArchiveOptions {
    fn default() -> Self {
        Self {
            mode: ArchiveMode::default(),
            include_target_extras: false,
            albums: None,
            tracks: None,
            update_cue: true,
        }
    }
}

impl Default for AlbumRule {
    fn default() -> Self {
        Self {
            destination: None,
            output: ArchiveOutput::default(),
            conflict: OutputConflict::default(),
            directory_template: archive_albums::default_directory_template(),
            custom_directory: false,
            fallback_directory: None,
            disc_mode: DiscMode::Auto,
            disc_template: None,
            fallback_disc: None,
            filename_template: None,
            custom_filename: false,
            skip_missing_filename: false,
            merge_albums: true,
            unit_selection: UnitSelection::default(),
            unify_album_metadata: false,
            album_metadata_preference: MetadataPreference::default(),
            release_mode: ReleaseMode::Link,
            additional_directory: None,
            attachment_policy: AttachmentPolicy::Best,
            lookup_release_date: false,
            catalogs: archive_albums::default_catalogs(),
            match_mode: MatchMode::Strict,
            prefer_cache: true,
        }
    }
}

impl Default for TrackRule {
    fn default() -> Self {
        Self {
            destination: None,
            output: ArchiveOutput::default(),
            conflict: OutputConflict::default(),
            directory_template: archive::default_directory_template(),
            custom_directory: false,
            fallback_directory: None,
            filename_template: None,
            custom_filename: false,
            skip_missing_filename: false,
            include_album_tracks: false,
            unit_selection: UnitSelection::default(),
        }
    }
}

impl MusicArchiveOptions {
    pub fn normalize_scope(&mut self, source: &str, selected: bool) {
        if selected {
            self.mode = ArchiveMode::Scan;
        }
        self.include_target_extras &= !selected
            && self.mode == ArchiveMode::Scan
            && self.destinations().any(|target| target != source);
    }

    /// Additional link folders only receive aliases. They never grant
    /// permission to reorganize the music that already lives there.
    pub(crate) fn destinations(&self) -> impl Iterator<Item = &str> {
        self.albums
            .iter()
            .filter_map(|r| r.destination.as_deref())
            .chain(self.tracks.iter().filter_map(|r| r.destination.as_deref()))
    }

    pub(crate) fn disposition_directories(&self) -> impl Iterator<Item = &str> {
        self.albums
            .iter()
            .filter_map(|rule| rule.unit_selection.move_directory())
            .chain(
                self.tracks
                    .iter()
                    .filter_map(|rule| rule.unit_selection.move_directory()),
            )
    }

    pub(crate) fn keeps_disposition_outside(&self, source: &str) -> bool {
        use crate::domain::admission::normalized_path;

        let source = normalized_path(source);
        self.disposition_directories().all(|folder| {
            let folder = normalized_path(folder);
            !source.starts_with(&folder)
                && self
                    .destinations()
                    .chain(
                        self.albums
                            .iter()
                            .filter_map(|rule| rule.additional_directory.as_deref()),
                    )
                    .all(|destination| {
                        let target = normalized_path(destination);
                        !target.starts_with(&folder)
                            && (destination.is_empty() || !folder.starts_with(target))
                    })
        })
    }

    pub(crate) fn is_disposition_path(&self, path: &str) -> bool {
        use crate::domain::admission::normalized_path;

        let path = normalized_path(path);
        self.disposition_directories()
            .any(|folder| path.starts_with(normalized_path(folder)))
    }

    pub(crate) fn unit_selection(&self, branch: MusicBranch) -> Option<&UnitSelection> {
        match branch {
            MusicBranch::Album => self.albums.as_ref().map(|rule| &rule.unit_selection),
            MusicBranch::Track => self.tracks.as_ref().map(|rule| &rule.unit_selection),
        }
    }

    pub fn branch(&self, media: &Media, tags: &AlbumTags) -> Option<MusicBranch> {
        let has_album =
            tag(&media.album).is_some() || tags.albums.iter().any(|title| !title.trim().is_empty());
        if has_album && self.albums.is_some() {
            return Some(MusicBranch::Album);
        }
        self.tracks
            .as_ref()
            .filter(|rule| !has_album || rule.include_album_tracks)
            .map(|_| MusicBranch::Track)
    }

    pub fn normalize(&mut self) {
        if self.mode != ArchiveMode::Scan {
            self.include_target_extras = false;
        }
        if let Some(rule) = &mut self.albums {
            rule.output = rule.output.for_destination(rule.destination.as_deref());
            rule.unit_selection
                .normalize(rule.output, rule.destination.is_some());
            rule.unify_album_metadata &= rule.unit_selection.strategy == UnitStrategy::Merge;
            if !rule.unify_album_metadata
                || (rule.album_metadata_preference == MetadataPreference::Online
                    && !rule.lookup_release_date)
            {
                rule.album_metadata_preference = MetadataPreference::Target;
            }
            if rule.album_metadata_preference == MetadataPreference::Online {
                rule.match_mode = MatchMode::Strict;
            }
            rule.conflict = rule.output.effective_conflict(rule.conflict);
            rule.release_mode = rule.effective_release_mode();
            if rule.destination.is_none() {
                rule.custom_directory = false;
                rule.directory_template = archive_albums::default_directory_template();
                rule.disc_mode = DiscMode::Flat;
                rule.merge_albums = false;
            } else {
                rule.custom_directory |= !matches!(
                    rule.directory_template.as_str(),
                    "{album_artist}/{album}"
                        | "{album_artist}/{album} ({date})"
                        | "{album} ({date}) - {album_artist}"
                        | "{album} ({date})"
                );
            }
            if !rule.merge_albums || rule.output != ArchiveOutput::Move {
                rule.attachment_policy = AttachmentPolicy::KeepAll;
            }
            if !rule.custom_directory {
                rule.fallback_directory = None;
            }
            if rule.disc_mode != DiscMode::Custom {
                rule.disc_template = None;
                rule.fallback_disc = None;
            }
            if rule.release_mode != ReleaseMode::Link {
                rule.additional_directory = None;
            }
            rule.custom_filename =
                custom_filename(rule.filename_template.as_deref(), rule.custom_filename);
            rule.skip_missing_filename &= rule.custom_filename;
            if !rule.lookup_enabled() {
                rule.lookup_release_date = false;
                rule.catalogs = archive_albums::default_catalogs();
                rule.match_mode = MatchMode::Strict;
                rule.prefer_cache = true;
            }
        }
        if let Some(rule) = &mut self.tracks {
            rule.output = rule.output.for_destination(rule.destination.as_deref());
            rule.unit_selection
                .normalize(rule.output, rule.destination.is_some());
            rule.conflict = rule.output.effective_conflict(rule.conflict);
            if rule.destination.is_none() {
                rule.custom_directory = false;
                rule.directory_template = archive::default_directory_template();
            } else {
                rule.custom_directory |=
                    !matches!(rule.directory_template.as_str(), "" | "{artist}");
            }
            if !rule.custom_directory {
                rule.fallback_directory = None;
            }
            rule.custom_filename =
                custom_filename(rule.filename_template.as_deref(), rule.custom_filename);
            rule.skip_missing_filename &= rule.custom_filename;
            rule.include_album_tracks &= self.albums.is_none();
        }
    }
}

fn custom_filename(template: Option<&str>, custom: bool) -> bool {
    template.is_some_and(|value| {
        custom || !matches!(value, TRACK_TITLE | DISC_TRACK_TITLE | ARTIST_TITLE | TITLE)
    })
}

pub fn valid_music_archive_options(options: &MusicArchiveOptions) -> bool {
    (options.albums.is_some() || options.tracks.is_some())
        && options.albums.as_ref().is_none_or(AlbumRule::valid)
        && options.tracks.as_ref().is_none_or(TrackRule::valid)
}

fn valid_filename(template: Option<&str>) -> bool {
    template.is_none_or(|value| archive::parse_component(value).is_some())
}

fn disc_template(template: &str) -> bool {
    !template.is_empty()
        && archive::parse_directories("", template).is_some_and(|components| {
            components
                .iter()
                .flatten()
                .all(|part| matches!(part, Part::Literal(_) | Part::Field("disc")))
        })
}

impl AlbumRule {
    pub(crate) fn primary_output(&self) -> OutputPolicy {
        OutputPolicy {
            mode: self.output,
            conflict: self.conflict,
            sidecars: self.destination.as_ref().map(|_| MusicBranch::Album),
        }
    }

    pub(crate) fn secondary_output(&self) -> Option<OutputPolicy> {
        let mode = match self.release_mode {
            ReleaseMode::First => return None,
            ReleaseMode::Copy => ArchiveOutput::Copy,
            ReleaseMode::Link => ArchiveOutput::Link,
        };
        Some(OutputPolicy {
            mode,
            conflict: self.conflict,
            // A moved album takes its public files to the primary only.
            sidecars: (self.output != ArchiveOutput::Move).then_some(MusicBranch::Album),
        })
    }

    pub fn effective_release_mode(&self) -> ReleaseMode {
        if self.destination.is_none() || self.release_mode == ReleaseMode::First {
            return ReleaseMode::First;
        }
        match self.output {
            ArchiveOutput::Move => self.release_mode,
            ArchiveOutput::Copy => ReleaseMode::Copy,
            ArchiveOutput::Link => ReleaseMode::Link,
        }
    }

    fn valid(&self) -> bool {
        if !valid_filename(self.filename_template.as_deref()) || !self.unit_selection.valid() {
            return false;
        }
        let Some(destination) = &self.destination else {
            return true;
        };
        let valid_folder =
            |value: &str| archive_albums::parse_template(destination, value).is_some();
        valid_folder(&self.directory_template)
            && (!self.custom_directory
                || self.fallback_directory.as_deref().is_none_or(valid_folder))
            && (self.disc_mode != DiscMode::Custom
                || self.disc_template.as_deref().is_some_and(disc_template)
                    && self.fallback_disc.as_deref().is_none_or(disc_template))
            && self
                .additional_directory
                .as_deref()
                .is_none_or(albums::valid_directory)
    }

    pub fn lookup_enabled(&self) -> bool {
        self.lookup_release_date
            && self.destination.is_some()
            && (self.unify_album_metadata
                && self.album_metadata_preference == MetadataPreference::Online
                || [
                    Some(self.directory_template.as_str()),
                    self.fallback_directory
                        .as_deref()
                        .filter(|_| self.custom_directory),
                ]
                .into_iter()
                .flatten()
                .any(|template| template.contains("{date}") || template.contains("{album_artist}")))
    }

    pub fn directory(&self, release: &ReleaseIdentity) -> Result<String, ArchiveReleaseTrackError> {
        let Some(destination) = &self.destination else {
            return Ok(String::new());
        };
        render_with_fallback(
            &self.directory_template,
            self.fallback_directory
                .as_deref()
                .filter(|_| self.custom_directory),
            |template| {
                archive_albums::album_directory(
                    destination,
                    template,
                    self.custom_directory,
                    release.title(),
                    release.date(),
                    release.naming_artist(),
                )
            },
        )
    }

    pub fn target(
        &self,
        path: &str,
        media: &Media,
        track: &ArchiveReleaseTrack,
        release: &ReleaseIdentity,
        directory: &str,
        multi_disc: bool,
    ) -> Result<MusicTarget, ArchiveReleaseTrackError> {
        let fields = Media {
            title: media.title.clone(),
            artist: media.artist.clone(),
            album: Some(release.title().to_owned()),
            album_artist: release.naming_artist().map(str::to_owned),
            date: release.date().map(str::to_owned),
            track: track.track(),
            disc: track.disc(),
            ..Default::default()
        };
        let directory = match self.disc_mode {
            _ if self.destination.is_none() => parent(path).to_owned(),
            DiscMode::Flat => directory.to_owned(),
            DiscMode::Auto if multi_disc || track.multi_disc() => {
                let disc = fields
                    .disc
                    .map_or_else(|| "Unknown Disc".into(), |number| format!("CD{number}"));
                albums::join(directory, &disc)
            }
            DiscMode::Auto => directory.to_owned(),
            DiscMode::Custom => {
                let template = self.disc_template.as_deref().ok_or(INVALID)?;
                render_with_fallback(template, self.fallback_disc.as_deref(), |value| {
                    if !disc_template(value) {
                        return Err(INVALID);
                    }
                    render_directory(directory, value, &fields)
                })?
            }
        };
        render_target(
            path,
            &fields,
            &directory,
            self.destination.is_none(),
            self.filename_template.as_deref(),
            self.custom_filename,
            self.skip_missing_filename,
        )
    }
}

impl TrackRule {
    fn valid(&self) -> bool {
        if !valid_filename(self.filename_template.as_deref()) || !self.unit_selection.valid() {
            return false;
        }
        let Some(destination) = &self.destination else {
            return true;
        };
        let valid_folder = |value: &str| archive::parse_directories(destination, value).is_some();
        valid_folder(&self.directory_template)
            && (!self.custom_directory
                || !self.directory_template.is_empty()
                    && self
                        .fallback_directory
                        .as_deref()
                        .is_none_or(|fallback| !fallback.is_empty() && valid_folder(fallback)))
    }

    pub fn target(
        &self,
        path: &str,
        media: &Media,
        tags: &AlbumTags,
    ) -> Result<MusicTarget, ArchiveReleaseTrackError> {
        if !self.include_album_tracks
            && (tag(&media.album).is_some()
                || tags.albums.iter().any(|title| !title.trim().is_empty()))
        {
            return Err(Skipped("album_track_excluded"));
        }
        let fields = Media {
            title: media.title.clone(),
            artist: media.artist.clone(),
            album: media.album.clone(),
            album_artist: media.album_artist.clone(),
            date: super::release::primary_date(tags).map(str::to_owned),
            track: media.track,
            disc: media.disc,
            ..Default::default()
        };
        let directory = if let Some(destination) = &self.destination {
            render_with_fallback(
                &self.directory_template,
                self.fallback_directory
                    .as_deref()
                    .filter(|_| self.custom_directory),
                |template| render_directory(destination, template, &fields),
            )?
        } else {
            parent(path).to_owned()
        };
        render_target(
            path,
            &fields,
            &directory,
            self.destination.is_none(),
            self.filename_template.as_deref(),
            self.custom_filename,
            self.skip_missing_filename,
        )
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn render_with_fallback(
    template: &str,
    fallback: Option<&str>,
    render: impl Fn(&str) -> Result<String, ArchiveReleaseTrackError>,
) -> Result<String, ArchiveReleaseTrackError> {
    match (render(template), fallback) {
        (Err(Missing(mut missing)), Some(alternative)) => match render(alternative) {
            Err(Missing(fields)) => {
                for field in fields {
                    if !missing.contains(&field) {
                        missing.push(field);
                    }
                }
                Err(Missing(missing))
            }
            result => result,
        },
        (result, _) => result,
    }
}

fn render_directory(
    destination: &str,
    template: &str,
    media: &Media,
) -> Result<String, ArchiveReleaseTrackError> {
    let parts = archive::parse_directories(destination, template).ok_or(INVALID)?;
    let mut missing = Vec::new();
    let mut directory = destination.to_owned();
    for part in parts {
        let rendered = archive::render_component(part, media, &mut missing);
        let component = trim_component(&rendered);
        if missing.is_empty() {
            if !relative_component(component) {
                return Err(INVALID);
            }
            directory = albums::join(&directory, component);
            if directory.len() > MAX_PATH_BYTES {
                return Err(INVALID);
            }
        }
    }
    if !missing.is_empty() {
        return Err(Missing(missing));
    }
    Ok(directory)
}

fn render_target(
    path: &str,
    media: &Media,
    directory: &str,
    in_place: bool,
    template: Option<&str>,
    custom: bool,
    skip_missing: bool,
) -> Result<MusicTarget, ArchiveReleaseTrackError> {
    if !path.split('/').all(relative_component) || !albums::valid_directory(directory) {
        return Err(INVALID);
    }
    let original = path.rsplit('/').next().ok_or(INVALID)?;
    let mut missing = Vec::new();
    let mut kept_filename = false;
    let mut filename = original.to_owned();
    if let Some(template) = template {
        let parts = archive::parse_component(template).ok_or(INVALID)?;
        let mut stem = archive::render_component(parts, media, &mut missing);
        if !missing.is_empty() {
            let custom = custom_filename(Some(template), custom);
            if custom && skip_missing {
                return Err(Missing(missing));
            }
            if custom || missing.iter().any(|field| field == "title") {
                if in_place {
                    return Err(Missing(missing));
                }
                kept_filename = true;
            } else {
                let fallback =
                    if template == DISC_TRACK_TITLE && media.track.is_some_and(|value| value > 0) {
                        TRACK_TITLE
                    } else {
                        TITLE
                    };
                stem = archive::render_component(
                    archive::parse_component(fallback).ok_or(INVALID)?,
                    media,
                    &mut Vec::new(),
                );
            }
        }
        if !kept_filename {
            filename = filename_with_extension(original, &stem).ok_or(INVALID)?;
        }
    }
    let target = albums::placement(directory, &filename, None).ok_or(INVALID)?;
    Ok(MusicTarget {
        path: target.path,
        missing,
        kept_filename,
    })
}

#[cfg(test)]
mod tests {
    use super::super::music_releases;
    use super::*;
    use serde_json::{from_value, json};
    use utoipa::PartialSchema;

    fn options(value: serde_json::Value) -> MusicArchiveOptions {
        let mut options: MusicArchiveOptions = from_value(value).unwrap();
        options.normalize();
        options
    }

    fn song() -> Media {
        Media {
            title: Some("One / Two".into()),
            date: Some("1999".into()),
            ..Default::default()
        }
    }

    fn album_tags() -> AlbumTags {
        AlbumTags {
            albums: vec!["Record".into()],
            release_dates: Some(vec![]),
            ..Default::default()
        }
    }

    fn target(
        rule: &AlbumRule,
        track: &ArchiveReleaseTrack,
        multi: bool,
    ) -> Result<MusicTarget, ArchiveReleaseTrackError> {
        let directory = rule.directory(track.release())?;
        rule.target(
            "Inbox/old.FLAC",
            &song(),
            track,
            track.release(),
            &directory,
            multi,
        )
    }

    #[test]
    fn wire_defaults_are_optional_and_unknown_settings_fail() {
        let defaults: MusicArchiveOptions = from_value(json!({"albums":{}, "tracks":{}})).unwrap();
        let albums = defaults.albums.unwrap();
        assert!(!albums.lookup_release_date);
        assert_eq!(albums, AlbumRule::default());
        assert_eq!(defaults.tracks.unwrap(), TrackRule::default());
        assert!(defaults.update_cue);
        for lookup_release_date in [true, false] {
            let rule: AlbumRule =
                from_value(json!({"lookup_release_date": lookup_release_date})).unwrap();
            assert_eq!(rule.lookup_release_date, lookup_release_date);
            let serialized = json!(&rule);
            assert_eq!(serialized["lookup_release_date"], lookup_release_date);
            assert_eq!(from_value::<AlbumRule>(serialized).unwrap(), rule);
        }
        for schema in [
            MusicArchiveOptions::schema(),
            AlbumRule::schema(),
            TrackRule::schema(),
        ] {
            let schema = json!(schema);
            assert!(schema.get("required").is_none(), "{schema}");
            for property in schema["properties"].as_object().unwrap().values() {
                assert!(property.get("default").is_none(), "{property}");
            }
        }
        for invalid in [
            json!({"extra":false}),
            json!({"albums":{"mode":"copy"}}),
            json!({"tracks":{"disc_mode":"auto"}}),
            json!({"albums":{"disc_mode":"unknown"}}),
            json!({"albums":{"output":"Move"}}),
            json!({"tracks":{"conflict":"overwrite"}}),
        ] {
            assert!(from_value::<MusicArchiveOptions>(invalid).is_err());
        }
    }

    #[test]
    fn release_output_defaults_follow_the_primary_and_preserve_first() {
        for (output, requested, release_mode, conflict) in [
            (
                ArchiveOutput::Move,
                None,
                ReleaseMode::Link,
                OutputConflict::KeepBoth,
            ),
            (
                ArchiveOutput::Move,
                Some(ReleaseMode::Copy),
                ReleaseMode::Copy,
                OutputConflict::KeepBoth,
            ),
            (
                ArchiveOutput::Copy,
                None,
                ReleaseMode::Copy,
                OutputConflict::Skip,
            ),
            (
                ArchiveOutput::Copy,
                Some(ReleaseMode::Link),
                ReleaseMode::Copy,
                OutputConflict::Skip,
            ),
            (
                ArchiveOutput::Copy,
                Some(ReleaseMode::First),
                ReleaseMode::First,
                OutputConflict::Skip,
            ),
            (
                ArchiveOutput::Link,
                None,
                ReleaseMode::Link,
                OutputConflict::Skip,
            ),
            (
                ArchiveOutput::Link,
                Some(ReleaseMode::Copy),
                ReleaseMode::Link,
                OutputConflict::Skip,
            ),
            (
                ArchiveOutput::Link,
                Some(ReleaseMode::First),
                ReleaseMode::First,
                OutputConflict::Skip,
            ),
        ] {
            let mut raw = json!({"albums": {
                "destination":"Albums", "output":output, "additional_directory":"Aliases",
                "attachment_policy":"best", "merge_albums":true
            }});
            if let Some(mode) = requested {
                raw["albums"]["release_mode"] = json!(mode);
            }
            let normalized = options(raw);
            assert!(valid_music_archive_options(&normalized));
            let album = normalized.albums.as_ref().unwrap();
            assert_eq!(album.output, output);
            assert_eq!(album.conflict, conflict);
            assert_eq!(album.release_mode, release_mode);
            assert_eq!(
                album.additional_directory.is_some(),
                release_mode == ReleaseMode::Link
            );
            assert!(album.merge_albums);
            assert_eq!(
                album.attachment_policy,
                if output == ArchiveOutput::Move {
                    AttachmentPolicy::Best
                } else {
                    AttachmentPolicy::KeepAll
                }
            );
            assert_eq!(options(json!(normalized)), normalized);
        }
    }

    #[test]
    fn output_rules_are_independent_and_only_effective_targets_enter_scope() {
        let mixed = options(json!({
            "albums":{"destination":"Albums","output":"copy","additional_directory":"../Aliases"},
            "tracks":{"destination":"Singles","output":"link","conflict":"keep_both"},
        }));
        assert!(valid_music_archive_options(&mixed));
        assert_eq!(
            mixed.target_directories().collect::<Vec<_>>(),
            ["Albums", "Singles"]
        );
        let track = mixed.tracks.as_ref().unwrap();
        assert_eq!(
            (track.output, track.conflict),
            (ArchiveOutput::Link, OutputConflict::KeepBoth)
        );

        let linked = options(json!({
            "albums":{"destination":"Albums","output":"link","release_mode":"copy","additional_directory":""},
            "tracks":{"output":"copy","conflict":"skip","filename_template":"{title}"},
        }));
        assert!(valid_music_archive_options(&linked));
        assert_eq!(
            linked.target_directories().collect::<Vec<_>>(),
            ["Albums", ""]
        );
        let track = linked.tracks.as_ref().unwrap();
        assert_eq!(
            (track.output, track.conflict),
            (ArchiveOutput::Move, OutputConflict::KeepBoth)
        );
        assert_eq!(
            track
                .target("Inbox/old.wav", &song(), &AlbumTags::default())
                .unwrap()
                .path,
            "Inbox/One _ Two.wav"
        );

        let in_place = options(json!({
            "albums":{"output":"link","release_mode":"link","additional_directory":"Aliases","conflict":"skip"}
        }));
        let album = in_place.albums.as_ref().unwrap();
        assert_eq!(
            (album.output, album.conflict, album.release_mode),
            (
                ArchiveOutput::Move,
                OutputConflict::KeepBoth,
                ReleaseMode::First
            )
        );
        assert!(in_place.target_directories().next().is_none());
        assert!(!album.merge_albums);
        assert!(!valid_music_archive_options(&options(json!({
            "albums":{"destination":"Albums","output":"link","release_mode":"copy","additional_directory":"../Aliases"}
        }))));
    }

    #[test]
    fn routes_once_even_with_an_unresolvable_album_and_canonicalizes_hidden_settings() {
        let neither = options(json!({}));
        assert!(!valid_music_archive_options(&neither));
        let both = options(json!({
            "albums": {"destination":null,"directory_template":"{invalid}","fallback_directory":"..",
                "disc_mode":"custom","disc_template":"../","release_mode":"copy",
                "additional_directory":"../", "skip_missing_filename":true,
                "lookup_release_date":true,"catalogs":[],"match_mode":"relaxed","prefer_cache":false},
            "tracks":{"include_album_tracks":true,"destination":"","directory_template":""},
            "update_cue":false,
        }));
        assert!(valid_music_archive_options(&both));
        assert!(!both.update_cue);
        let albums = both.albums.as_ref().unwrap();
        assert!(!albums.lookup_enabled());
        assert_eq!(albums.match_mode, MatchMode::Strict);
        assert!(albums.prefer_cache);
        assert_eq!(albums.disc_mode, DiscMode::Flat);
        assert_eq!(albums.release_mode, ReleaseMode::First);
        assert_eq!(albums.attachment_policy, AttachmentPolicy::KeepAll);
        assert!(albums.additional_directory.is_none() && albums.disc_template.is_none());
        assert!(!albums.skip_missing_filename);
        assert!(!both.tracks.as_ref().unwrap().include_album_tracks);
        let mut ambiguous = album_tags();
        ambiguous.albums.push(String::new());
        assert!(music_releases(&ambiguous).is_err());
        assert_eq!(both.branch(&song(), &ambiguous), Some(MusicBranch::Album));
        let loose = AlbumTags::default();
        assert_eq!(both.branch(&song(), &loose), Some(MusicBranch::Track));
        let albums = options(json!({"albums":{"destination":"Music"}}));
        assert_eq!(albums.branch(&song(), &loose), None);
        let mut tracks = options(json!({"tracks":{}}));
        assert_eq!(tracks.branch(&song(), &ambiguous), None);
        tracks.tracks.as_mut().unwrap().include_album_tracks = true;
        assert_eq!(tracks.branch(&song(), &ambiguous), Some(MusicBranch::Track));
        assert_eq!(options(json!(both)), both);
    }

    #[test]
    fn validates_templates_by_layer_and_only_effective_fallbacks() {
        for invalid in [
            json!({"albums":{"destination":"../Music"}}),
            json!({"albums":{"destination":"","directory_template":"{disc}"}}),
            json!({"albums":{"destination":"","directory_template":"{artist}"}}),
            json!({"albums":{"destination":"","directory_template":"{album}","fallback_directory":"../"}}),
            json!({"albums":{"destination":"","disc_mode":"custom"}}),
            json!({"albums":{"destination":"","disc_mode":"custom","disc_template":"{disc_title}"}}),
            json!({"albums":{"destination":"","disc_mode":"custom","disc_template":"CD{disc}","fallback_disc":"{track}"}}),
            json!({"albums":{"destination":"","additional_directory":"../Aliases"}}),
            json!({"tracks":{"destination":"","directory_template":"{album}//{title}"}}),
            json!({"tracks":{"destination":"","directory_template":"{title}","fallback_directory":".." }}),
            json!({"tracks":{"filename_template":"{artist}/{title}"}}),
            json!({"tracks":{"filename_template":"{artist}\\.mp3"}}),
        ] {
            assert!(
                !valid_music_archive_options(&options(invalid.clone())),
                "{invalid}"
            );
        }
        let album = options(
            json!({"albums":{"destination":"","directory_template":"{album}",
                "fallback_directory":"{date}","lookup_release_date":true}}),
        );
        assert!(album.albums.as_ref().unwrap().lookup_enabled());
        let hidden = options(
            json!({"albums":{"destination":"","directory_template":"{album}","custom_directory":true,
            "lookup_release_date":true,"disc_mode":"flat","disc_template":"..",
            "merge_albums":false,"attachment_policy":"best"}}),
        );
        assert!(valid_music_archive_options(&hidden));
        let rule = hidden.albums.unwrap();
        assert!(!rule.lookup_enabled());
        assert_eq!(rule.attachment_policy, AttachmentPolicy::KeepAll);
    }

    #[test]
    fn only_release_artist_and_precise_release_date_feed_album_presets() {
        let track = music_releases(&album_tags()).unwrap().remove(0);
        for (template, bare, named) in [
            (
                "{album_artist}/{album}",
                "Various Artists/Record",
                "Artist/Record",
            ),
            (
                "{album_artist}/{album} ({date})",
                "Various Artists/Record",
                "Artist/Record (2024-05)",
            ),
            (
                "{album} ({date}) - {album_artist}",
                "Record",
                "Record (2024-05) - Artist",
            ),
            ("{album} ({date})", "Record", "Record (2024-05)"),
        ] {
            let mut rule = AlbumRule {
                destination: Some(String::new()),
                directory_template: template.into(),
                ..Default::default()
            };
            assert_eq!(rule.directory(track.release()).unwrap(), bare);
            let release = track
                .release()
                .with_date(Some("2024-05"))
                .with_artist(Some("Artist"));
            assert_eq!(rule.directory(&release).unwrap(), named);
            rule.custom_directory = true;
            assert!(matches!(rule.directory(track.release()), Err(Missing(_))));
            rule.fallback_directory = Some("{album}".into());
            assert_eq!(rule.directory(track.release()).unwrap(), "Record");
            rule.fallback_directory = Some("{date}".into());
            assert!(
                matches!(rule.directory(track.release()), Err(Missing(fields)) if fields.contains(&"date".into()))
            );
        }
    }

    #[test]
    fn each_release_uses_its_own_position_and_disc_evidence() {
        let mut tags = AlbumTags {
            albums: vec!["Record".into(), "Record".into(), "Collection".into()],
            discs: vec![Some(1), Some(1), Some(2)],
            tracks: vec![Some(9), Some(9), Some(5)],
            disc_totals: vec![Some(1), Some(1), Some(3)],
            ..Default::default()
        };
        let rule = AlbumRule {
            destination: Some("Music".into()),
            directory_template: "{album}".into(),
            filename_template: Some(DISC_TRACK_TITLE.into()),
            ..Default::default()
        };
        let tracks = music_releases(&tags).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[1].slot(), 2);
        assert_eq!(tracks[1].disc_total(), Some(3));
        assert_eq!(
            target(&rule, &tracks[0], false).unwrap().path,
            "Music/Record/1-09 - One _ Two.FLAC"
        );
        assert_eq!(
            target(&rule, &tracks[1], false).unwrap().path,
            "Music/Collection/CD2/2-05 - One _ Two.FLAC"
        );
        tags.tracks.truncate(1);
        tags.discs.truncate(1);
        tags.disc_totals = vec![Some(2)];
        let tracks = music_releases(&tags).unwrap();
        assert!(tracks[0].multi_disc());
        assert!(!tracks[1].multi_disc());
        assert_eq!(
            target(&rule, &tracks[0], false).unwrap().path,
            "Music/Record/CD1/1-09 - One _ Two.FLAC"
        );
        let secondary = target(&rule, &tracks[1], true).unwrap();
        assert_eq!(
            secondary.path,
            "Music/Collection/Unknown Disc/One _ Two.FLAC"
        );
        assert_eq!(secondary.missing, ["disc", "track"]);
    }

    #[test]
    fn custom_disc_and_filename_policies_are_independent() {
        let mut tags = album_tags();
        tags.tracks = vec![Some(5)];
        let track = music_releases(&tags).unwrap().remove(0);
        let mut rule = AlbumRule {
            destination: Some("Music".into()),
            directory_template: "{album}".into(),
            filename_template: Some(DISC_TRACK_TITLE.into()),
            disc_mode: DiscMode::Custom,
            disc_template: Some("Volume {disc}".into()),
            ..Default::default()
        };
        assert_eq!(
            target(&rule, &track, true),
            Err(Missing(vec!["disc".into()]))
        );
        rule.fallback_disc = Some("Extras".into());
        assert_eq!(
            target(&rule, &track, true).unwrap().path,
            "Music/Record/Extras/05 - One _ Two.FLAC"
        );
        rule.custom_filename = true;
        let retained = target(&rule, &track, true).unwrap();
        assert_eq!(retained.path, "Music/Record/Extras/old.FLAC");
        assert!(retained.kept_filename);
        assert_eq!(retained.missing, ["disc"]);
        rule.skip_missing_filename = true;
        assert_eq!(
            target(&rule, &track, true),
            Err(Missing(vec!["disc".into()]))
        );
        rule.skip_missing_filename = false;
        rule.destination = None;
        assert_eq!(
            target(&rule, &track, true),
            Err(Missing(vec!["disc".into()]))
        );
        rule.filename_template = Some(TRACK_TITLE.into());
        assert_eq!(
            target(&rule, &track, true).unwrap().path,
            "Inbox/05 - One _ Two.FLAC"
        );
    }

    #[test]
    fn loose_track_root_fallback_preserve_and_in_place_rename() {
        let tags = AlbumTags::default();
        let mut rule = TrackRule {
            destination: Some(String::new()),
            directory_template: "{date}".into(),
            custom_directory: true,
            fallback_directory: Some("{artist}".into()),
            filename_template: Some(ARTIST_TITLE.into()),
            ..Default::default()
        };
        let render = |rule: &TrackRule, media: &Media| rule.target("in/old.mp3", media, &tags);
        assert_eq!(
            render(&rule, &song()),
            Err(Missing(vec!["date".into(), "artist".into()]))
        );
        rule.fallback_directory = Some("Singles".into());
        assert_eq!(
            render(&rule, &song()).unwrap().path,
            "Singles/One _ Two.mp3"
        );
        rule.custom_directory = false;
        rule.directory_template.clear();
        let result = render(&rule, &Media::default()).unwrap();
        assert_eq!(result.path, "old.mp3");
        assert!(result.kept_filename);
        assert_eq!(result.missing, ["artist", "title"]);
        rule.destination = None;
        assert_eq!(render(&rule, &song()).unwrap().path, "in/One _ Two.mp3");
        assert!(matches!(render(&rule, &Media::default()), Err(Missing(_))));
    }

    #[test]
    fn unit_selection_clears_disallowed_disposition_and_metadata() {
        let mut selection = options(json!({
            "albums": {
                "destination": "Albums",
                "output": "link",
                "unit_selection": {"strategy":"merge", "disposition":"delete"},
                "unify_album_metadata": true,
                "album_metadata_preference": "online"
            },
            "tracks": {
                "destination": "Singles",
                "output": "copy",
                "unit_selection": {"strategy":"best", "disposition":"move_to_directory", "directory":"Holding"}
            }
        }));
        selection.normalize();
        let album = selection.albums.as_ref().unwrap();
        assert_eq!(album.unit_selection, UnitSelection::default());
        assert!(!album.unify_album_metadata);
        assert_eq!(album.album_metadata_preference, MetadataPreference::Target);
        assert_eq!(
            selection.tracks.as_ref().unwrap().unit_selection,
            UnitSelection {
                strategy: UnitStrategy::Best,
                ..UnitSelection::default()
            }
        );
        assert_eq!(
            selection.target_directories().collect::<Vec<_>>(),
            ["Albums", "Singles"]
        );
    }

    #[test]
    fn only_effective_move_aside_directory_is_reserved_and_excluded() {
        let mut selection = options(json!({
            "albums": {
                "destination": "Albums",
                "unit_selection": {"strategy":"best", "disposition":"move_to_directory", "directory":"Inbox/Holding"}
            }
        }));
        selection.normalize();
        assert!(valid_music_archive_options(&selection));
        assert!(selection.keeps_disposition_outside("Inbox"));
        assert!(selection.is_disposition_path("Inbox/Holding/Track.flac"));
        assert_eq!(
            selection.target_directories().collect::<Vec<_>>(),
            ["Albums", "Inbox/Holding"]
        );
        assert!(!selection.keeps_disposition_outside("inbox/holding"));
        selection.albums.as_mut().unwrap().unit_selection.directory = Some("ALBUMS/holding".into());
        assert!(!selection.keeps_disposition_outside("Inbox"));
    }
}
