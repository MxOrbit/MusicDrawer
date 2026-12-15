use anyhow::{Context, Result, bail};
use jiff::{
    Timestamp,
    civil::Time,
    tz::{AmbiguousOffset, TimeZone},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use std::path::Path;

use super::{
    duplicates::DuplicateOptions,
    jobs::{JobKind, RenameOptions},
    organization::{ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions, MusicArchiveOptions},
    tagging::TaggingOptions,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Source {
    pub id: String,
    pub config: SourceConfig,
    #[serde(skip)]
    #[schema(ignore)]
    pub root_key: String,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
    /// Directory relative to the library root. Empty selects the root.
    pub directory: String,
    #[serde(default)]
    pub watch: bool,
    #[serde(default = "default_watch_quiet_seconds")]
    #[schema(default = 10, minimum = 1)]
    pub watch_quiet_seconds: u32,
    #[serde(default = "default_grace_seconds")]
    #[schema(default = 300)]
    pub grace_seconds: u32,
    #[serde(default)]
    pub actions: Vec<SourceRule>,
    /// Actions explicitly turned off before any options have been saved. Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_unconfigured_actions: Vec<JobKind>,
}

const fn default_grace_seconds() -> u32 {
    300
}

const fn default_watch_quiet_seconds() -> u32 {
    10
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            directory: String::new(),
            watch: false,
            watch_quiet_seconds: default_watch_quiet_seconds(),
            grace_seconds: default_grace_seconds(),
            actions: Vec::new(),
            disabled_unconfigured_actions: Vec::new(),
        }
    }
}

impl SourceConfig {
    pub fn rule(&self, kind: JobKind) -> Option<&SourceRule> {
        self.actions.iter().find(|rule| rule.action.kind() == kind)
    }

    pub fn action_enabled(&self, kind: JobKind) -> bool {
        self.rule(kind).map_or_else(
            || !self.disabled_unconfigured_actions.contains(&kind),
            |rule| rule.enabled,
        )
    }

    pub fn watch_enabled(&self) -> bool {
        self.watch && self.action_enabled(JobKind::Scan)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceRule {
    pub action: SourceAction,
    #[serde(default = "enabled_by_default")]
    #[schema(default = true)]
    pub enabled: bool,
    #[serde(default)]
    pub schedules: Vec<DailySchedule>,
    #[serde(default)]
    pub on_discovery: bool,
    #[serde(default)]
    pub scope: SourceScope,
}

const fn enabled_by_default() -> bool {
    true
}

impl Default for SourceRule {
    fn default() -> Self {
        Self {
            action: SourceAction::default(),
            enabled: enabled_by_default(),
            schedules: Vec::new(),
            on_discovery: false,
            scope: SourceScope::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceScope {
    #[default]
    Incremental,
    WholeDirectory,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DailySchedule {
    /// Local wall time, in HH:MM.
    pub time: String,
    /// IANA time zone. Defaults to UTC.
    #[serde(default = "utc")]
    pub timezone: String,
}

fn utc() -> String {
    "UTC".into()
}

impl DailySchedule {
    pub fn validate(&self) -> Result<()> {
        self.clock().map(|_| ())
    }

    fn clock(&self) -> Result<(Time, TimeZone)> {
        let [
            h1 @ b'0'..=b'9',
            h2 @ b'0'..=b'9',
            b':',
            m1 @ b'0'..=b'9',
            m2 @ b'0'..=b'9',
        ] = self.time.as_bytes()
        else {
            bail!("expected a clock time in HH:MM");
        };
        let hour = ((h1 - b'0') * 10 + (h2 - b'0')) as i8;
        let minute = ((m1 - b'0') * 10 + (m2 - b'0')) as i8;
        let time = Time::new(hour, minute, 0, 0).context("invalid schedule time")?;
        let zone = TimeZone::get(&self.timezone).context("invalid schedule time zone")?;
        Ok((time, zone))
    }

    /// Compute the first scheduled instant strictly after the supplied UTC epoch
    /// milliseconds. A gap skips the day and a fold uses the first occurrence.
    pub fn next_after(&self, epoch_millis: i64) -> Result<i64> {
        let (time, zone) = self.clock()?;
        let after = Timestamp::from_millisecond(epoch_millis)?;
        let mut day = zone.to_datetime(after).date();
        loop {
            let candidate = zone.to_ambiguous_timestamp(time.to_datetime(day));
            if !matches!(candidate.offset(), AmbiguousOffset::Gap { .. }) {
                let first = candidate.earlier()?;
                if first > after {
                    return Ok(first.as_millisecond());
                }
            }
            day = day.tomorrow()?;
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceAction {
    #[default]
    Scan,
    Tag {
        tagging: TaggingOptions,
    },
    Rename {
        options: RenameOptions,
    },
    GroupAlbums {
        group_albums: GroupAlbumsOptions,
    },
    ArchiveAlbums {
        archive_albums: ArchiveAlbumsOptions,
    },
    ArchiveTracks {
        archive: ArchiveOptions,
    },
    ArchiveMusic {
        archive_music: Box<MusicArchiveOptions>,
    },
    FindDuplicates {
        duplicates: DuplicateOptions,
    },
}

impl SourceAction {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Scan => JobKind::Scan,
            Self::Tag { .. } => JobKind::Tag,
            Self::Rename { .. } => JobKind::Rename,
            Self::GroupAlbums { .. } => JobKind::GroupAlbums,
            Self::ArchiveAlbums { .. } => JobKind::ArchiveAlbums,
            Self::ArchiveTracks { .. } => JobKind::ArchiveTracks,
            Self::ArchiveMusic { .. } => JobKind::ArchiveMusic,
            Self::FindDuplicates { .. } => JobKind::FindDuplicates,
        }
    }

    pub fn supports_discovery(&self) -> bool {
        !matches!(self, Self::Scan | Self::FindDuplicates { .. })
    }
}

pub fn contains_path(directory: &str, path: &str) -> bool {
    Path::new(path).starts_with(directory)
}

pub fn closest_source<'a>(sources: &'a [Source], path: &str) -> Option<&'a Source> {
    sources
        .iter()
        .filter(|source| contains_path(&source.config.directory, path))
        .max_by_key(|source| source.config.directory.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Manual,
    Watch,
    Schedule,
    Discovery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobOrigin {
    pub source_id: String,
    pub trigger: Trigger,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn millis(date: &str) -> i64 {
        date.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn new_york(time: &str) -> DailySchedule {
        DailySchedule {
            time: time.into(),
            timezone: "America/New_York".into(),
        }
    }

    #[test]
    fn defaults_and_schedule_validation() -> Result<()> {
        let config: SourceConfig = serde_json::from_str(r#"{"directory":""}"#)?;
        assert!(!config.watch);
        assert!(config.actions.is_empty());
        assert!(config.disabled_unconfigured_actions.is_empty());
        assert!(config.action_enabled(JobKind::Scan));
        assert!(config.action_enabled(JobKind::Tag));
        assert_eq!(config.grace_seconds, 300);
        assert_eq!(config.watch_quiet_seconds, 10);
        let mut schedule: DailySchedule = serde_json::from_str(r#"{"time":"05:00"}"#)?;
        assert_eq!(schedule.timezone, "UTC");
        assert_eq!(
            schedule.next_after(millis("2026-01-01T05:00:00Z"))?,
            millis("2026-01-02T05:00:00Z")
        );
        for time in ["5:00", "05:01:00", "24:00", "12:60", " 05:00"] {
            schedule.time = time.into();
            assert!(schedule.validate().is_err(), "{time}");
        }
        schedule.time = "05:00".into();
        schedule.timezone = "Mars/Olympus_Mons".into();
        assert!(schedule.validate().is_err());
        Ok(())
    }

    #[test]
    fn action_switches_default_on_without_automatic_triggers() -> Result<()> {
        let mut config: SourceConfig = serde_json::from_value(serde_json::json!({
            "directory": "",
            "watch": true,
            "actions": [
                { "action": { "kind": "scan" } },
                { "action": { "kind": "find_duplicates", "duplicates": {} }, "enabled": false }
            ],
            "disabled_unconfigured_actions": ["tag"]
        }))?;
        assert_eq!(config.rule(JobKind::Scan), Some(&SourceRule::default()));
        assert!(config.watch_enabled());
        assert!(!config.action_enabled(JobKind::FindDuplicates));
        assert!(!config.action_enabled(JobKind::Tag));
        assert!(config.action_enabled(JobKind::Rename));

        config.actions.clear();
        assert!(config.watch_enabled());
        config.disabled_unconfigured_actions.push(JobKind::Scan);
        assert!(!config.watch_enabled());
        Ok(())
    }

    #[test]
    fn skips_dst_gap() -> Result<()> {
        assert_eq!(
            new_york("02:30").next_after(millis("2026-03-08T05:00:00Z"))?,
            millis("2026-03-09T06:30:00Z")
        );
        Ok(())
    }

    #[test]
    fn chooses_once_in_the_dst_fold() -> Result<()> {
        let schedule = new_york("01:30");
        assert_eq!(
            schedule.next_after(millis("2026-11-01T04:59:00Z"))?,
            millis("2026-11-01T05:30:00Z")
        );
        assert_eq!(
            schedule.next_after(millis("2026-11-01T05:30:00Z"))?,
            millis("2026-11-02T06:30:00Z")
        );
        assert_eq!(
            schedule.next_after(millis("2026-11-01T06:00:00Z"))?,
            millis("2026-11-02T06:30:00Z")
        );
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SourceRunMode {
    Incremental,
    WholeDirectory,
    Imported,
}

impl SourceRunMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Incremental => "incremental",
            Self::WholeDirectory => "whole_directory",
            Self::Imported => "imported",
        }
    }
}
