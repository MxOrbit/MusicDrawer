use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{sync::watch, time::Instant};

use super::EntryStamp;

// Allow for delayed and duplicate native notifications, including overlapping
// watches. The event timestamp, not time spent in the listener queue, matters.
const DELIVERY: Duration = Duration::from_secs(5);
const CAPACITY: usize = 16_384;

#[derive(Clone, Default)]
pub(crate) struct Publications(Arc<Mutex<Recent>>);

#[derive(Default)]
struct Recent {
    pending: HashMap<String, watch::Sender<()>>,
    entries: HashMap<String, Receipt>,
    order: VecDeque<(String, Instant)>,
}

#[derive(Clone)]
pub(crate) struct Receipt {
    pub before: Option<EntryStamp>,
    pub after: Option<EntryStamp>,
    // Keep the incoming inode through a subsequent verified tag exchange.
    pub arrival: Option<EntryStamp>,
    started_at: i64,
    confirmed: Instant,
}

tokio::task_local! {
    // Installed only for the synchronous part of a publication worker.
    static WRITES: (Publications, i64);
}

impl Publications {
    pub(crate) fn scope<T>(&self, operation: impl FnOnce() -> T) -> T {
        WRITES.sync_scope(
            (self.clone(), jiff::Timestamp::now().as_millisecond()),
            operation,
        )
    }

    pub(crate) fn verified(
        &self,
        path: &str,
        before: Option<EntryStamp>,
        after: Option<EntryStamp>,
    ) {
        let started_at = WRITES
            .try_with(|(_, start)| *start)
            .unwrap_or_else(|_| jiff::Timestamp::now().as_millisecond());
        self.record(path, before, after, started_at);
    }

    fn record(
        &self,
        path: &str,
        before: Option<EntryStamp>,
        after: Option<EntryStamp>,
        started_at: i64,
    ) {
        if path.is_empty() || before == after {
            return;
        }
        let mut recent = self.0.lock().expect("publication receipts");
        let now = Instant::now();
        while recent.order.front().is_some_and(|(_, at)| {
            recent.order.len() >= CAPACITY || now.duration_since(*at) > DELIVERY
        }) {
            let (old, at) = recent.order.pop_front().unwrap();
            if recent
                .entries
                .get(&old)
                .is_some_and(|entry| entry.confirmed == at)
            {
                recent.entries.remove(&old);
            }
        }
        // A freshly created directory can appear again as the parent of the
        // next mkdir in the same proof. Keep the creation and its start time.
        let previous = recent.entries.get(path);
        if after.is_some() && previous.is_some_and(|entry| entry.after == after) {
            return;
        }
        let mut receipt = Receipt {
            arrival: if before.is_none() {
                after.clone()
            } else {
                None
            },
            before,
            after,
            started_at,
            confirmed: now,
        };
        if let Some(previous) = previous
            && previous.after.is_some()
            && previous.after == receipt.before
        {
            receipt.started_at = previous.started_at;
            receipt.arrival.clone_from(&previous.arrival);
        }
        recent.order.push_back((path.into(), now));
        recent.entries.insert(path.into(), receipt);
    }

    pub(crate) async fn receipt(
        &self,
        path: &str,
        first_at: i64,
        last: Instant,
    ) -> Option<Receipt> {
        loop {
            let mut pending = {
                let recent = self.0.lock().expect("publication receipts");
                let Some(pending) = recent.pending.get(path) else {
                    let entry = recent.entries.get(path)?;
                    return (first_at >= entry.started_at && last <= entry.confirmed + DELIVERY)
                        .then(|| entry.clone());
                };
                pending.subscribe()
            };
            // A kernel event can run ahead of the post-rename checks. A
            // failed check drops the sender without issuing any receipt.
            let _ = tokio::time::timeout(DELIVERY, pending.changed())
                .await
                .ok()?;
        }
    }

    pub(crate) fn invalidate(&self, path: &str, receipt: &Receipt) {
        let mut recent = self.0.lock().expect("publication receipts");
        if recent
            .entries
            .get(path)
            .is_some_and(|entry| entry.confirmed == receipt.confirmed)
        {
            recent.entries.remove(path);
        }
    }
}

pub(crate) struct Publication {
    path: String,
    started_at: i64,
    active: Option<(Publications, watch::Sender<()>)>,
}

pub(crate) fn publishing(path: &str) -> Publication {
    let active = WRITES
        .try_with(|(writes, _)| {
            let (sender, _) = watch::channel(());
            writes
                .0
                .lock()
                .expect("publication receipts")
                .pending
                .insert(path.into(), sender.clone());
            (writes.clone(), sender)
        })
        .ok();
    Publication {
        path: path.into(),
        active,
        started_at: jiff::Timestamp::now().as_millisecond(),
    }
}

impl Publication {
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn confirm(self, before: Option<EntryStamp>, after: Option<EntryStamp>) {
        if let Some((writes, _)) = &self.active {
            writes.record(&self.path, before, after, self.started_at);
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        if let Some((writes, sender)) = &self.active {
            let mut recent = writes.0.lock().expect("publication receipts");
            if recent
                .pending
                .get(&self.path)
                .is_some_and(|tx| sender.same_channel(tx))
            {
                recent.pending.remove(&self.path);
            }
        }
    }
}
