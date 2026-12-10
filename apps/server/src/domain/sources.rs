use anyhow::{Context, Result, bail};
use jiff::{
    Timestamp,
    civil::Time,
    tz::{AmbiguousOffset, TimeZone},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::{
    jobs::RenameOptions,
    organization::{ArchiveAlbumsOptions, ArchiveOptions, GroupAlbumsOptions},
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
    #[serde(default)]
    pub schedule: Option<DailySchedule>,
    #[serde(default)]
    pub action: SourceAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DailySchedule {
    /// Local wall time, in HH:MM.
    pub time: String,
    /// IANA time zone. Defaults to UTC.
    #[serde(default = "utc")]
    pub timezone: String,
    pub enabled: bool,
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
    /// The caller decides whether to run the schedule using `enabled`.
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Manual,
    Watch,
    Schedule,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JobOrigin {
    pub source_id: String,
    pub trigger: Trigger,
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
            enabled: true,
        }
    }

    #[test]
    fn defaults_and_disabled_validation() -> Result<()> {
        let config: SourceConfig = serde_json::from_str(
            r#"{"directory":"","schedule":{"time":"05:00","enabled":false}}"#,
        )?;
        assert!(!config.watch);
        assert_eq!(config.action, SourceAction::Scan);
        let mut schedule = config.schedule.unwrap();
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
