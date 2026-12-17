//! Bounded backoff for ordinary retries. HTTP 429 and resource waits follow
//! the engine's wait policies.

use crate::Timestamp;
use serde::{Deserialize, Deserializer, Serialize};

const MAX_TOTAL_EXTRA: u8 = 5;

/// Failure classes eligible for bounded retries.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[repr(u8)]
pub enum RetryClass {
    // These discriminants are indices in the persisted counts array.
    FileIo = 0,
    DatabaseConnection = 1,
    DatabaseDeadlock = 2,
    Network = 3,
    Upstream = 4,
    /// An unclassified failure. The caller verifies any prior write before retrying.
    Unknown = 5,
    /// A file identity or version change that requires revalidation.
    FileChanged = 6,
}

impl RetryClass {
    const ALL: [Self; 7] = [
        Self::FileIo,
        Self::DatabaseConnection,
        Self::DatabaseDeadlock,
        Self::Network,
        Self::Upstream,
        Self::Unknown,
        Self::FileChanged,
    ];

    /// Maximum extra attempts for this class, subject to the shared cap.
    pub const fn max_extra(self) -> u8 {
        self.delays_ms().len() as u8
    }

    const fn delays_ms(self) -> &'static [u64] {
        match self {
            Self::FileIo => &[1_000, 3_000, 10_000],
            Self::DatabaseConnection => &[2_000, 5_000, 15_000, 30_000, 60_000],
            Self::DatabaseDeadlock => &[100, 300, 1_000],
            Self::Network => &[2_000, 5_000, 15_000],
            Self::Upstream => &[5_000, 15_000, 30_000],
            Self::Unknown => &[2_000],
            Self::FileChanged => &[1_000, 3_000, 5_000],
        }
    }
}

type RetryCounts = [u8; RetryClass::ALL.len()];

/// Counts scheduled extra attempts for one operation. Each count is bounded by
/// its class limit, and their sum is at most five. Only the counts are stored.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RetryBudget {
    #[serde(deserialize_with = "deserialize_counts")]
    counts: RetryCounts,
}

impl RetryBudget {
    /// Number of extra attempts scheduled for `class`.
    pub fn used(&self, class: RetryClass) -> u8 {
        self.counts[class as usize]
    }

    /// Number of extra attempts scheduled across all classes.
    pub fn total(&self) -> u8 {
        self.counts.iter().sum()
    }

    /// Maximum cumulative extra attempts if subsequent failures have this class.
    pub fn limit_for(&self, class: RetryClass) -> u8 {
        let used = self.total();
        used + (MAX_TOTAL_EXTRA - used).min(class.max_extra() - self.used(class))
    }

    /// Schedules an extra attempt at a deadline in Unix milliseconds.
    ///
    /// The class count selects the next base delay. Jitter in milliseconds is
    /// `jitter_sample % (base_ms / 10 + 1)`, giving a delay from 100% through
    /// 110% of the base. Pass a random sample in production. Zero gives the
    /// exact base delay.
    ///
    /// A returned deadline spends one count for `class`. `None` signals an
    /// exhausted limit or an unrepresentable deadline. Persist the returned
    /// deadline alongside the updated budget to resume a pending retry.
    pub fn schedule(
        &mut self,
        class: RetryClass,
        now: Timestamp,
        jitter_sample: u64,
    ) -> Option<Timestamp> {
        if self.total() == self.limit_for(class) {
            return None;
        }

        let base_ms = *class.delays_ms().get(usize::from(self.used(class)))?;
        let jitter_ms = jitter_sample % (base_ms / 10 + 1);
        let deadline = now.checked_add_unsigned(base_ms + jitter_ms)?;

        self.counts[class as usize] += 1;
        Some(deadline)
    }
}

fn deserialize_counts<'de, D>(deserializer: D) -> Result<RetryCounts, D::Error>
where
    D: Deserializer<'de>,
{
    let counts = RetryCounts::deserialize(deserializer)?;
    let total: u16 = counts.iter().copied().map(u16::from).sum();
    if total > u16::from(MAX_TOTAL_EXTRA) {
        return Err(serde::de::Error::custom(
            "retry counts exceed the shared limit",
        ));
    }
    for class in RetryClass::ALL {
        if counts[class as usize] > class.max_extra() {
            return Err(serde::de::Error::custom(format_args!(
                "retry count exceeds the {class:?} limit"
            )));
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::{RetryBudget, RetryClass, Timestamp};

    #[test]
    fn each_class_uses_its_delays_and_exhausts() {
        let cases: [(RetryClass, &[Timestamp]); 7] = [
            (RetryClass::FileIo, &[1_000, 3_000, 10_000]),
            (
                RetryClass::DatabaseConnection,
                &[2_000, 5_000, 15_000, 30_000, 60_000],
            ),
            (RetryClass::DatabaseDeadlock, &[100, 300, 1_000]),
            (RetryClass::Network, &[2_000, 5_000, 15_000]),
            (RetryClass::Upstream, &[5_000, 15_000, 30_000]),
            (RetryClass::Unknown, &[2_000]),
            (RetryClass::FileChanged, &[1_000, 3_000, 5_000]),
        ];
        let now = 42_000;
        for (class, delays) in cases {
            let mut budget = RetryBudget::default();
            assert_eq!(budget.used(class), 0, "{class:?}");
            assert_eq!(budget.total(), 0, "{class:?}");
            assert_eq!(usize::from(class.max_extra()), delays.len(), "{class:?}");
            for (index, &delay) in delays.iter().enumerate() {
                assert_eq!(
                    budget.schedule(class, now, 0),
                    Some(now + delay),
                    "{class:?}"
                );
                assert_eq!(usize::from(budget.used(class)), index + 1, "{class:?}");
                assert_eq!(budget.total(), budget.used(class), "{class:?}");
            }

            let exhausted = budget.clone();
            assert_eq!(budget.schedule(class, now, 0), None, "{class:?}");
            assert_eq!(budget, exhausted);
        }
    }

    #[test]
    fn alternating_classes_share_five_extra_attempts() {
        use RetryClass::{FileIo, Network, Upstream};

        let mut budget = RetryBudget::default();
        for (index, class) in [FileIo, Network, FileIo, Network, Upstream]
            .into_iter()
            .enumerate()
        {
            assert!(budget.schedule(class, 0, 0).is_some());
            assert_eq!(usize::from(budget.total()), index + 1);
        }
        assert_eq!(budget.used(FileIo), 2);
        assert_eq!(budget.used(Network), 2);
        assert_eq!(budget.used(Upstream), 1);

        let exhausted = budget.clone();
        for class in RetryClass::ALL {
            assert_eq!(budget.schedule(class, 0, 0), None, "{class:?}");
        }
        assert_eq!(budget, exhausted);
    }

    #[test]
    fn unknown_limit_survives_switching_classes() {
        use RetryClass::{FileChanged, Unknown};

        let mut budget = RetryBudget::default();
        assert_eq!(budget.schedule(Unknown, 0, 0), Some(2_000));
        assert_eq!(budget.schedule(Unknown, 0, 0), None);
        assert_eq!(budget.schedule(FileChanged, 0, 0), Some(1_000));
        assert_eq!(budget.schedule(Unknown, 0, 0), None);
        assert_eq!(budget.used(Unknown), 1);
        assert_eq!(budget.total(), 2);
    }

    #[test]
    fn jitter_stays_within_inclusive_bounds() {
        for class in RetryClass::ALL {
            let now = -50;
            let base_ms = class.delays_ms()[0] as Timestamp;
            let max_jitter_ms = base_ms / 10;
            let earliest = now + base_ms;
            let latest = earliest + max_jitter_ms;

            assert_eq!(
                RetryBudget::default().schedule(class, now, 0),
                Some(earliest)
            );
            assert_eq!(
                RetryBudget::default().schedule(class, now, max_jitter_ms as u64),
                Some(latest),
            );
            for sample in [1, 17, u64::MAX / 2, u64::MAX] {
                let deadline = RetryBudget::default().schedule(class, now, sample).unwrap();
                assert!(
                    (earliest..=latest).contains(&deadline),
                    "{class:?}, {sample}"
                );
            }
        }
    }

    #[test]
    fn deadline_overflow_preserves_budget() {
        let mut budget = RetryBudget::default();
        let class = RetryClass::DatabaseDeadlock;
        assert_eq!(budget.schedule(class, Timestamp::MAX - 99, 0), None);
        assert_eq!(budget.schedule(class, Timestamp::MAX - 100, 1), None);
        assert_eq!(budget, RetryBudget::default());
        assert_eq!(
            budget.schedule(class, Timestamp::MAX - 110, 10),
            Some(Timestamp::MAX)
        );
        assert_eq!(budget.used(class), 1);
    }

    #[test]
    fn serialized_counts_preserve_retry_sequence_and_budget() {
        use RetryClass::{DatabaseConnection, FileIo, Upstream};

        let mut budget = RetryBudget::default();
        assert_eq!(budget.schedule(DatabaseConnection, 0, 0), Some(2_000));
        assert_eq!(budget.schedule(FileIo, 0, 0), Some(1_000));
        assert_eq!(budget.schedule(DatabaseConnection, 0, 0), Some(5_000));

        let stored = serde_json::to_string(&budget).unwrap();
        let mut restored: RetryBudget = serde_json::from_str(&stored).unwrap();
        assert_eq!(restored, budget);
        assert_eq!(restored.total(), 3);
        assert_eq!(restored.schedule(FileIo, 10_000, 7), Some(13_007));
        assert_eq!(
            restored.schedule(DatabaseConnection, 10_000, 0),
            Some(25_000)
        );
        assert_eq!(restored.total(), 5);
        assert_eq!(restored.schedule(Upstream, 10_000, 0), None);
    }

    #[test]
    fn deserialization_rejects_counts_outside_the_limits() {
        for counts in [[0, 0, 0, 0, 0, 2, 0], [2, 0, 2, 2, 0, 0, 0], [255; 7]] {
            let stored = serde_json::json!({ "counts": counts });
            assert!(
                serde_json::from_value::<RetryBudget>(stored).is_err(),
                "{counts:?}"
            );
        }
    }
}
