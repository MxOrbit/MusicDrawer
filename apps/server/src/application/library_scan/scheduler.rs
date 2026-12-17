use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

use anyhow::Result;
use tokio::{sync::mpsc, time::sleep};

use crate::{
    application::{
        queue::{interruptible, wait_for_task_slot},
        telemetry::{StageActivity, Telemetry, now_ms},
    },
    domain::jobs::JobPhase,
};

pub(in crate::application) enum ReadWork<E, T> {
    Discovered(E),
    Ready {
        path: String,
        input: T,
        restored: bool,
    },
}

/// Merge new discoveries with wake times returned by the task engine.
/// Callers retain only the input needed to verify a fresh read at that path.
pub(in crate::application) struct ReadSchedule<'a, T> {
    pending: BTreeMap<(i64, String), (T, bool)>,
    saved: HashMap<String, i64>,
    input_open: bool,
    telemetry: &'a Telemetry,
    reading: Option<StageActivity<'a>>,
    job_id: &'a str,
    discovered: i64,
    processed: i64,
    known_total: Option<i64>,
}

impl<'a, T> ReadSchedule<'a, T> {
    pub(in crate::application) fn new(
        saved: HashMap<String, i64>,
        telemetry: &'a Telemetry,
        job_id: &'a str,
        known_total: Option<i64>,
    ) -> Self {
        if known_total.is_some() {
            telemetry.set_progress(job_id, JobPhase::Executing, Some(0), known_total);
        }
        Self {
            pending: BTreeMap::new(),
            saved,
            input_open: true,
            telemetry,
            reading: None,
            job_id,
            discovered: 0,
            processed: 0,
            known_total,
        }
    }

    pub(in crate::application) fn discovered(&mut self) {
        self.discovered += 1;
        if self.known_total.is_none() {
            self.telemetry.advance_progress(self.job_id, 1);
            if self.reading.is_none() {
                self.reading = self
                    .telemetry
                    .active_stage(self.job_id, JobPhase::Executing);
                self.telemetry
                    .count_stage(self.job_id, JobPhase::Executing, self.processed);
            }
        }
    }

    pub(in crate::application) fn processed(&mut self) {
        self.processed += 1;
        self.telemetry
            .count_stage(self.job_id, JobPhase::Executing, self.processed);
    }

    pub(in crate::application) fn restore(&mut self, path: &str, input: T) -> Option<T> {
        if let Some(at) = self.saved.remove(path) {
            self.pending.insert((at, path.to_owned()), (input, true));
            None
        } else {
            Some(input)
        }
    }

    pub(in crate::application) fn into_undiscovered(self) -> impl Iterator<Item = String> {
        self.saved.into_keys()
    }

    pub(in crate::application) fn defer(&mut self, path: String, at: i64, input: T) {
        self.pending.insert((at, path), (input, false));
    }

    pub(in crate::application) async fn next<E>(
        &mut self,
        incoming: &mut mpsc::Receiver<E>,
    ) -> Result<Option<ReadWork<E, T>>> {
        while self.input_open || !self.pending.is_empty() {
            let now = now_ms();
            let delay = self
                .pending
                .first_key_value()
                .map(|((at, _), _)| Duration::from_millis(at.saturating_sub(now).max(0) as u64));
            if let Some(delay) = delay.filter(|delay| !self.input_open && !delay.is_zero()) {
                let _pause = self.telemetry.pause_progress(self.job_id);
                wait_for_task_slot(sleep(delay)).await?;
                continue;
            }
            tokio::select! {
                entry = interruptible(incoming.recv()), if self.input_open => {
                    match entry? {
                        Some(entry) => return Ok(Some(ReadWork::Discovered(entry))),
                        None => {
                            self.input_open = false;
                            if self.known_total.is_none() {
                                self.telemetry.set_progress(
                                    self.job_id,
                                    JobPhase::Executing,
                                    Some(self.processed),
                                    Some(self.discovered),
                                );
                                self.reading.take();
                            }
                        }
                    }
                }
                wake = interruptible(async {
                    if let Some(delay) = delay.filter(|delay| !delay.is_zero()) {
                        sleep(delay).await;
                    }
                }), if delay.is_some() => {
                    wake?;
                    let ((at, _), _) = self.pending.first_key_value().expect("has pending read");
                    if *at <= now_ms() {
                        let ((_, path), (input, restored)) =
                            self.pending.pop_first().expect("has pending read");
                        return Ok(Some(ReadWork::Ready { path, input, restored }));
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;
    use crate::infrastructure::storage::Store;

    #[tokio::test]
    async fn streaming_progress_pauses_only_after_discovery_drains() -> Result<()> {
        let telemetry = Telemetry::new(Store::connect("sqlite::memory:").await?);
        telemetry.set_progress("scan", JobPhase::Enumerating, Some(0), None);
        let mut schedule = ReadSchedule::new(HashMap::new(), &telemetry, "scan", None);
        schedule.discovered();
        schedule.discovered();
        schedule.processed();
        schedule.defer("locked".into(), now_ms() + 60_000, ());
        let (send, mut receive) = mpsc::channel::<()>(1);

        {
            let next = schedule.next(&mut receive);
            tokio::pin!(next);
            assert!(next.as_mut().now_or_never().is_none());
            let stages = telemetry.job_stages("scan", None);
            let progress = &stages[0];
            assert_eq!(progress.phase, JobPhase::Enumerating);
            assert_eq!((progress.completed, progress.total), (Some(2), None));
            assert_eq!(progress.state, crate::domain::jobs::StageState::Active);
            assert_eq!(stages[1].phase, JobPhase::Executing);
            assert_eq!(stages[1].completed, Some(1));
        }

        drop(send);
        {
            let next = schedule.next(&mut receive);
            tokio::pin!(next);
            assert!(next.as_mut().now_or_never().is_none());
            let stages = telemetry.job_stages("scan", None);
            let progress = stages
                .iter()
                .find(|stage| stage.phase == JobPhase::Executing)
                .unwrap();
            assert_eq!(progress.phase, JobPhase::Executing);
            assert_eq!((progress.completed, progress.total), (Some(1), Some(2)));
            assert_eq!(progress.state, crate::domain::jobs::StageState::Waiting);
        }
        assert!(
            telemetry
                .job_stages("scan", None)
                .iter()
                .any(|stage| stage.state == crate::domain::jobs::StageState::Active)
        );
        Ok(())
    }
}
