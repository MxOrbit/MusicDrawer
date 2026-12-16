use anyhow::{Context, Result, bail, ensure};
use jiff::{
    Timestamp,
    civil::{Date, date},
    tz::{AmbiguousOffset, TimeZone},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// A recurring trigger with a saved IANA time zone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Schedule {
    Interval {
        timezone: String,
        #[schema(minimum = 1)]
        minutes: u32,
        /// First tick in UTC epoch milliseconds.
        anchor_ms: i64,
    },
    Hourly {
        timezone: String,
        #[schema(maximum = 59)]
        minute: u8,
    },
    Daily {
        timezone: String,
        /// Local time in HH:MM.
        time: String,
    },
    Weekly {
        timezone: String,
        /// Local time in HH:MM.
        time: String,
        /// ISO weekdays from 1 (Monday) to 7 (Sunday).
        weekdays: Vec<u8>,
    },
    Monthly {
        timezone: String,
        /// Local time in HH:MM.
        time: String,
        /// A day of the month, with 0 selecting the last day. Missing dates are skipped.
        #[schema(maximum = 31)]
        day: u8,
    },
    Cron {
        timezone: String,
        /// Minute, hour, day of month, month and weekday.
        expression: String,
    },
}

impl Schedule {
    pub fn validate(&self) -> Result<()> {
        self.parse().map(|_| ())
    }

    /// Returns the first tick strictly after the supplied UTC epoch milliseconds.
    /// Calendar schedules skip gaps and use the first occurrence in a fold.
    pub fn next_after(&self, epoch_millis: i64) -> Result<i64> {
        let (zone, recurrence) = self.parse()?;
        match recurrence {
            Recurrence::Interval { minutes, anchor_ms } => {
                if epoch_millis < anchor_ms {
                    return Ok(anchor_ms);
                }
                let anchor = i128::from(anchor_ms);
                let period = i128::from(minutes) * 60_000;
                let periods = (i128::from(epoch_millis) - anchor) / period + 1;
                i64::try_from(anchor + periods * period)
                    .context("next interval tick overflows epoch milliseconds")
            }
            Recurrence::Calendar(calendar) => {
                let after = Timestamp::from_millisecond(epoch_millis)
                    .context("schedule timestamp is outside the supported range")?;
                calendar.next_after(after, &zone)
            }
        }
    }

    fn parse(&self) -> Result<(TimeZone, Recurrence)> {
        let (timezone, recurrence) = match self {
            Self::Interval {
                timezone,
                minutes,
                anchor_ms,
            } => {
                ensure!(*minutes > 0, "interval minutes must be positive");
                (
                    timezone,
                    Recurrence::Interval {
                        minutes: *minutes,
                        anchor_ms: *anchor_ms,
                    },
                )
            }
            Self::Hourly { timezone, minute } => {
                ensure!(*minute < 60, "hourly minute must be between 0 and 59");
                let calendar = Calendar {
                    minutes: Field::only(*minute),
                    ..Calendar::EVERY_MINUTE
                };
                (timezone, Recurrence::Calendar(calendar))
            }
            Self::Daily { timezone, time } => {
                (timezone, Recurrence::Calendar(Calendar::daily(time)?))
            }
            Self::Weekly {
                timezone,
                time,
                weekdays,
            } => {
                ensure!(
                    !weekdays.is_empty(),
                    "weekly schedule needs at least one weekday"
                );
                let mut calendar = Calendar::daily(time)?;
                calendar.weekdays = Field(0);
                for &weekday in weekdays {
                    ensure!(
                        (1..=7).contains(&weekday),
                        "weekly weekday must be between 1 and 7"
                    );
                    calendar.weekdays.insert(weekday % 7);
                }
                (timezone, Recurrence::Calendar(calendar))
            }
            Self::Monthly {
                timezone,
                time,
                day,
            } => {
                ensure!(*day <= 31, "monthly day must be between 0 and 31");
                let mut calendar = Calendar::daily(time)?;
                if *day == 0 {
                    calendar.day_match = DayMatch::LastOfMonth;
                } else {
                    calendar.month_days = Field::only(*day);
                }
                (timezone, Recurrence::Calendar(calendar))
            }
            Self::Cron {
                timezone,
                expression,
            } => (timezone, Recurrence::Calendar(Calendar::cron(expression)?)),
        };
        let zone = TimeZone::get(timezone).context("invalid schedule time zone")?;
        Ok((zone, recurrence))
    }
}

enum Recurrence {
    Interval { minutes: u32, anchor_ms: i64 },
    Calendar(Calendar),
}

struct Calendar {
    minutes: Field,
    hours: Field,
    month_days: Field,
    months: Field,
    weekdays: Field,
    day_match: DayMatch,
}

#[derive(Clone, Copy)]
enum DayMatch {
    Both,
    Either,
    LastOfMonth,
}

impl Calendar {
    const EVERY_MINUTE: Self = Self {
        minutes: Field::range(0, 59),
        hours: Field::range(0, 23),
        month_days: Field::range(1, 31),
        months: Field::range(1, 12),
        weekdays: Field::range(0, 6),
        day_match: DayMatch::Both,
    };

    fn daily(time: &str) -> Result<Self> {
        let [
            h1 @ b'0'..=b'9',
            h2 @ b'0'..=b'9',
            b':',
            m1 @ b'0'..=b'9',
            m2 @ b'0'..=b'9',
        ] = time.as_bytes()
        else {
            bail!("expected a clock time in HH:MM");
        };
        let hour = (h1 - b'0') * 10 + (h2 - b'0');
        let minute = (m1 - b'0') * 10 + (m2 - b'0');
        ensure!(hour < 24 && minute < 60, "invalid schedule time");
        Ok(Self {
            hours: Field::only(hour),
            minutes: Field::only(minute),
            ..Self::EVERY_MINUTE
        })
    }

    fn cron(expression: &str) -> Result<Self> {
        let mut fields = expression.split_whitespace();
        let [
            Some(minute),
            Some(hour),
            Some(month_day),
            Some(month),
            Some(weekday),
            None,
        ] = std::array::from_fn(|_| fields.next())
        else {
            bail!("expected five cron fields");
        };

        // Vixie cron uses OR between day fields when neither starts with '*'.
        let day_match = if month_day.starts_with('*') || weekday.starts_with('*') {
            DayMatch::Both
        } else {
            DayMatch::Either
        };
        let minutes = Field::parse(minute, 0, 59, &[]).context("invalid cron minute")?;
        let hours = Field::parse(hour, 0, 23, &[]).context("invalid cron hour")?;
        let month_days =
            Field::parse(month_day, 1, 31, &[]).context("invalid cron day of month")?;
        let months = Field::parse(
            month,
            1,
            12,
            &[
                "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
            ],
        )
        .context("invalid cron month")?;
        let mut weekdays = Field::parse(
            weekday,
            0,
            7,
            &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
        )
        .context("invalid cron weekday")?;
        if weekdays.contains(7) {
            weekdays.insert(0);
        }

        // Every Gregorian month/day, including February 29, falls on every weekday over
        // the 400-year cycle. The month lengths in a leap year suffice for this check.
        if matches!(day_match, DayMatch::Both) {
            let has_date = months.values_from(1).any(|month| {
                let last_day = date(2000, month as i8, 1).days_in_month() as u8;
                month_days
                    .values_from(1)
                    .next()
                    .is_some_and(|day| day <= last_day)
            });
            ensure!(has_date, "cron expression has no matching calendar date");
        }

        Ok(Self {
            minutes,
            hours,
            month_days,
            months,
            weekdays,
            day_match,
        })
    }

    fn matches_day(&self, date: Date) -> bool {
        let month_day = self.month_days.contains(date.day() as u8);
        let weekday = || {
            self.weekdays
                .contains(date.weekday().to_sunday_zero_offset() as u8)
        };
        match self.day_match {
            DayMatch::Both => month_day && weekday(),
            DayMatch::Either => month_day || weekday(),
            DayMatch::LastOfMonth => date.day() == date.days_in_month(),
        }
    }

    fn next_after(&self, after: Timestamp, zone: &TimeZone) -> Result<i64> {
        let local = zone.to_datetime(after);
        let start = local.date();
        for year in start.year()..=Date::MAX.year() {
            let start_month = if year == start.year() {
                start.month() as u8
            } else {
                1
            };
            for month in self.months.values_from(start_month) {
                let same_month = year == start.year() && month == start.month() as u8;
                let start_day = if same_month { start.day() } else { 1 };
                let end_day = Date::new(year, month as i8, 1)?.days_in_month();
                for day in start_day..=end_day {
                    let date = Date::new(year, month as i8, day)?;
                    if !self.matches_day(date) {
                        continue;
                    }
                    let start_minute = if date == start {
                        local.hour() as u16 * 60 + local.minute() as u16 + 1
                    } else {
                        0
                    };
                    if let Some(tick) = self.next_on_date(date, start_minute, after, zone)? {
                        return Ok(tick.as_millisecond());
                    }
                }
            }
        }
        bail!("schedule has no future tick in the supported timestamp range")
    }

    fn next_on_date(
        &self,
        date: Date,
        start_minute: u16,
        after: Timestamp,
        zone: &TimeZone,
    ) -> Result<Option<Timestamp>> {
        let start_hour = (start_minute / 60) as u8;
        for hour in self.hours.values_from(start_hour) {
            let minute = if hour == start_hour {
                (start_minute % 60) as u8
            } else {
                0
            };
            for minute in self.minutes.values_from(minute) {
                let wall = zone.to_ambiguous_timestamp(date.at(hour as i8, minute as i8, 0, 0));
                if matches!(wall.offset(), AmbiguousOffset::Gap { .. }) {
                    continue;
                }
                let first = wall
                    .earlier()
                    .context("next schedule tick is outside the supported timestamp range")?;
                // During the second occurrence of a fold, even later wall times can be past.
                if first > after {
                    return Ok(Some(first));
                }
            }
        }
        Ok(None)
    }
}

/// The allowed values in a calendar field, all in 0..=59.
#[derive(Clone, Copy)]
struct Field(u64);

impl Field {
    const fn range(first: u8, last: u8) -> Self {
        Self((1u64 << (last + 1)) - (1u64 << first))
    }

    const fn only(value: u8) -> Self {
        Self(1 << value)
    }

    fn insert(&mut self, value: u8) {
        self.0 |= Self::only(value).0;
    }

    fn contains(self, value: u8) -> bool {
        self.0 & Self::only(value).0 != 0
    }

    fn values_from(self, first: u8) -> impl Iterator<Item = u8> {
        let mut remaining = self.0 & (u64::MAX << first);
        std::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            let value = remaining.trailing_zeros() as u8;
            remaining &= !Self::only(value).0;
            Some(value)
        })
    }

    fn parse(input: &str, first: u8, last: u8, names: &[&str]) -> Result<Self> {
        let value = |text: &str| -> Result<u8> {
            if let Some(index) = names
                .iter()
                .position(|name| text.eq_ignore_ascii_case(name))
            {
                return Ok(first + index as u8);
            }
            let number = cron_number(text)?;
            ensure!(
                (u32::from(first)..=u32::from(last)).contains(&number),
                "expected a value between {first} and {last}"
            );
            Ok(number as u8)
        };

        let mut field = Self(0);
        for part in input.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((range, step)) => {
                    ensure!(
                        range == "*" || range.contains('-'),
                        "cron step requires a range or wildcard"
                    );
                    let step = cron_number(step)?;
                    ensure!(step > 0, "cron step must be positive");
                    (range, step)
                }
                None => (part, 1),
            };
            let (start, end) = if range == "*" {
                (first, last)
            } else if let Some((start, end)) = range.split_once('-') {
                (value(start)?, value(end)?)
            } else {
                let start = value(range)?;
                (start, start)
            };
            ensure!(start <= end, "cron range must be in ascending order");
            for value in (start..=end).step_by(step as usize) {
                field.insert(value);
            }
        }
        Ok(field)
    }
}

fn cron_number(text: &str) -> Result<u32> {
    ensure!(
        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid cron number {text:?}"
    );
    text.parse().context("cron number is out of range")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn millis(value: &str) -> i64 {
        value.parse::<Timestamp>().unwrap().as_millisecond()
    }

    fn cron(timezone: &str, expression: &str) -> Schedule {
        Schedule::Cron {
            timezone: timezone.into(),
            expression: expression.into(),
        }
    }

    fn assert_next(schedule: &Schedule, from: &str, expected: &str) {
        assert_eq!(
            schedule.next_after(millis(from)).unwrap(),
            millis(expected),
            "{schedule:?} after {from}",
        );
    }

    fn assert_invalid(schedule: &Schedule) {
        assert!(schedule.validate().is_err(), "{schedule:?}");
        assert!(schedule.next_after(0).is_err(), "{schedule:?}");
    }

    #[test]
    fn schedule_serialization_requires_the_tag_and_variant_fields() -> Result<()> {
        for mut value in [
            json!({"kind":"interval","timezone":"UTC","minutes":5,"anchor_ms":42}),
            json!({"kind":"hourly","timezone":"UTC","minute":15}),
            json!({"kind":"daily","timezone":"UTC","time":"10:15"}),
            json!({"kind":"weekly","timezone":"UTC","time":"10:15","weekdays":[1,7]}),
            json!({"kind":"monthly","timezone":"UTC","time":"10:15","day":0}),
            json!({"kind":"cron","timezone":"UTC","expression":"* * * * *"}),
        ] {
            let schedule: Schedule = serde_json::from_value(value.clone())?;
            schedule.validate()?;
            assert_eq!(serde_json::to_value(schedule)?, value);

            let mut extra = value.clone();
            extra["unexpected"] = json!(true);
            assert!(serde_json::from_value::<Schedule>(extra).is_err());

            let mut missing_tag = value.clone();
            missing_tag.as_object_mut().unwrap().remove("kind");
            assert!(serde_json::from_value::<Schedule>(missing_tag).is_err());

            value.as_object_mut().unwrap().remove("timezone");
            assert!(serde_json::from_value::<Schedule>(value).is_err());
        }
        Ok(())
    }

    #[test]
    fn interval_uses_absolute_time_and_preserves_the_anchor() -> Result<()> {
        let anchor_ms = millis("2026-03-07T07:30:00.123Z");
        let schedule = Schedule::Interval {
            timezone: "America/New_York".into(),
            minutes: 24 * 60,
            anchor_ms,
        };
        assert_eq!(schedule.next_after(anchor_ms - 1)?, anchor_ms);
        assert_next(
            &schedule,
            "2026-03-07T07:30:00.123Z",
            "2026-03-08T07:30:00.123Z",
        );
        assert_next(
            &schedule,
            "2026-03-08T07:30:00.123Z",
            "2026-03-09T07:30:00.123Z",
        );
        Ok(())
    }

    #[test]
    fn interval_checks_overflow_over_the_full_epoch_range() -> Result<()> {
        let schedule = Schedule::Interval {
            timezone: "UTC".into(),
            minutes: 1,
            anchor_ms: i64::MIN,
        };
        assert_eq!(schedule.next_after(i64::MIN)?, i64::MIN + 60_000);
        assert_eq!(schedule.next_after(0)?, 4192);
        assert!(schedule.next_after(i64::MAX).is_err());
        let future = Schedule::Interval {
            timezone: "UTC".into(),
            minutes: u32::MAX,
            anchor_ms: i64::MAX,
        };
        assert_eq!(future.next_after(i64::MAX - 1)?, i64::MAX);
        assert!(future.next_after(i64::MAX).is_err());
        Ok(())
    }

    #[test]
    fn hourly_daily_and_weekly_use_local_calendar_fields() {
        let hourly = Schedule::Hourly {
            timezone: "Asia/Kathmandu".into(),
            minute: 15,
        };
        assert_next(&hourly, "2026-01-01T00:29:59.999Z", "2026-01-01T00:30:00Z");
        assert_next(&hourly, "2026-01-01T00:30:00Z", "2026-01-01T01:30:00Z");

        let daily = Schedule::Daily {
            timezone: "Asia/Shanghai".into(),
            time: "05:00".into(),
        };
        assert_next(&daily, "2026-01-01T20:00:00Z", "2026-01-01T21:00:00Z");

        let weekly = Schedule::Weekly {
            timezone: "Asia/Shanghai".into(),
            time: "02:30".into(),
            weekdays: vec![7, 1],
        };
        assert_next(&weekly, "2026-01-03T12:00:00Z", "2026-01-03T18:30:00Z");
        assert_next(&weekly, "2026-01-03T18:30:00Z", "2026-01-04T18:30:00Z");
    }

    #[test]
    fn monthly_uses_month_end_or_skips_missing_days() {
        let last = Schedule::Monthly {
            timezone: "UTC".into(),
            time: "10:00".into(),
            day: 0,
        };
        assert_next(&last, "2024-01-31T10:00:00Z", "2024-02-29T10:00:00Z");
        assert_next(&last, "2026-01-31T10:00:00Z", "2026-02-28T10:00:00Z");
        let fixed = Schedule::Monthly {
            timezone: "UTC".into(),
            time: "10:00".into(),
            day: 31,
        };
        assert_next(&fixed, "2026-01-31T10:00:00Z", "2026-03-31T10:00:00Z");
    }

    #[test]
    fn cron_accepts_lists_ranges_steps_names_and_both_sundays() {
        let schedule = cron("UTC", "5,15-25/5 9-10 * jAn,mAr Mon-fRi");
        assert_next(&schedule, "2026-01-02T09:05:00Z", "2026-01-02T09:15:00Z");
        assert_next(&schedule, "2026-01-02T10:25:00Z", "2026-01-05T09:05:00Z");
        assert_next(&schedule, "2026-01-30T10:25:00Z", "2026-03-02T09:05:00Z");
        for expression in ["0 0 * * 0", "0 0 * * 7", "0 0 * * SUN"] {
            assert_next(
                &cron("UTC", expression),
                "2026-01-03T20:00:00Z",
                "2026-01-04T00:00:00Z",
            );
        }
        assert_next(
            &cron("UTC", "*/15 * * * *"),
            "2026-01-01T00:16:00Z",
            "2026-01-01T00:30:00Z",
        );
    }

    #[test]
    fn cron_combines_day_fields_using_vixie_rules() {
        let either_day = cron("UTC", "0 3 13 * FRI");
        assert_next(&either_day, "2026-01-01T00:00:00Z", "2026-01-02T03:00:00Z");
        assert_next(&either_day, "2026-01-09T03:00:00Z", "2026-01-13T03:00:00Z");
        assert_next(
            &cron("UTC", "0 3 31 FEB MON"),
            "2026-02-01T00:00:00Z",
            "2026-02-02T03:00:00Z",
        );
        assert_next(
            &cron("UTC", "0 3 */2 * MON"),
            "2026-01-11T00:00:00Z",
            "2026-01-19T03:00:00Z",
        );
    }

    #[test]
    fn cron_finds_sparse_dates_across_years() {
        assert_next(
            &cron("UTC", "0 0 29 FEB *"),
            "2096-02-29T00:00:00Z",
            "2104-02-29T00:00:00Z",
        );
        assert_next(
            &cron("UTC", "0 0 29 FEB */7"),
            "2050-01-01T00:00:00Z",
            "2060-02-29T00:00:00Z",
        );
    }

    #[test]
    fn calendar_skips_dst_and_full_day_gaps() {
        let hourly = Schedule::Hourly {
            timezone: "America/New_York".into(),
            minute: 30,
        };
        assert_next(&hourly, "2026-03-08T06:30:00Z", "2026-03-08T07:30:00Z");
        assert_next(
            &cron("America/New_York", "30 2 * * SUN"),
            "2026-03-08T05:00:00Z",
            "2026-03-15T06:30:00Z",
        );
        assert_next(
            &cron("Pacific/Apia", "0 0 * * *"),
            "2011-12-29T10:00:00Z",
            "2011-12-30T10:00:00Z",
        );
    }

    #[test]
    fn calendar_uses_only_the_first_occurrence_in_a_fold() {
        let hourly = Schedule::Hourly {
            timezone: "America/New_York".into(),
            minute: 30,
        };
        assert_next(&hourly, "2026-11-01T04:59:00Z", "2026-11-01T05:30:00Z");
        assert_next(&hourly, "2026-11-01T05:30:00Z", "2026-11-01T07:30:00Z");
        assert_next(&hourly, "2026-11-01T06:05:00Z", "2026-11-01T07:30:00Z");
        let every_minute = cron("America/New_York", "* * * * *");
        assert_next(
            &every_minute,
            "2026-11-01T05:59:00Z",
            "2026-11-01T07:00:00Z",
        );
        let half_hour_fold = cron("Australia/Lord_Howe", "45 1 * * *");
        assert_next(
            &half_hour_fold,
            "2026-04-04T14:44:00Z",
            "2026-04-04T14:45:00Z",
        );
        assert_next(
            &half_hour_fold,
            "2026-04-04T14:45:00Z",
            "2026-04-05T15:15:00Z",
        );
    }

    #[test]
    fn validates_schedule_parameters_on_both_entry_points() -> Result<()> {
        for value in [
            json!({"kind":"interval","timezone":"UTC","minutes":0,"anchor_ms":0}),
            json!({"kind":"interval","timezone":"Mars/Olympus_Mons","minutes":1,"anchor_ms":0}),
            json!({"kind":"hourly","timezone":"UTC","minute":60}),
            json!({"kind":"daily","timezone":"","time":"02:30"}),
            json!({"kind":"weekly","timezone":"UTC","time":"02:30","weekdays":[]}),
            json!({"kind":"weekly","timezone":"UTC","time":"02:30","weekdays":[0,1]}),
            json!({"kind":"weekly","timezone":"UTC","time":"02:30","weekdays":[8]}),
            json!({"kind":"monthly","timezone":"UTC","time":"02:30","day":32}),
        ] {
            assert_invalid(&serde_json::from_value(value)?);
        }
        for invalid in [
            "2:30",
            "02:3",
            "02:30:00",
            "24:00",
            "02:60",
            " 02:30",
            "０２:３０",
        ] {
            assert_invalid(&Schedule::Daily {
                timezone: "UTC".into(),
                time: invalid.into(),
            });
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_and_impossible_cron() {
        for expression in [
            "",
            "@daily",
            "0 0 * *",
            "0 0 * * * *",
            "60 0 * * *",
            "0 24 * * *",
            "0 0 0 * *",
            "0 0 * 13 *",
            "0 0 * * 8",
            "0 0 * * L",
            "*/0 0 * * *",
            "*/ 0 * * *",
            "5/3 0 * * *",
            "*/4294967296 0 * * *",
            "0, 0 * * *",
            "5-1 0 * * *",
            "+5 0 * * *",
            "0 0 31 FEB *",
            "0 0 30-31 FEB *",
            "0 0 31 APR,JUN *",
        ] {
            assert_invalid(&cron("UTC", expression));
        }
    }

    #[test]
    fn calendar_checks_timestamp_bounds() -> Result<()> {
        let schedule = cron("UTC", "* * * * *");
        assert!(schedule.next_after(i64::MIN).is_err());
        assert!(schedule.next_after(i64::MAX).is_err());
        assert!(
            schedule
                .next_after(Timestamp::MAX.as_millisecond())
                .is_err()
        );
        let leap_day = cron("UTC", "0 0 29 FEB *");
        assert!(leap_day.next_after(millis("9999-03-01T00:00:00Z")).is_err());
        let earliest = Timestamp::MIN.as_millisecond();
        let next_minute = (earliest.div_euclid(60_000) + 1) * 60_000;
        assert_eq!(schedule.next_after(earliest)?, next_minute);
        Ok(())
    }
}
