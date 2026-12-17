use std::{future::Future, sync::Mutex};

use tokio::{sync::watch, task::JoinSet};

pub(super) struct Shutdown {
    signal: watch::Sender<bool>,
    tasks: Mutex<JoinSet<()>>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            signal: watch::Sender::new(false),
            tasks: Mutex::new(JoinSet::new()),
        }
    }
}

impl Shutdown {
    pub(super) fn requested(&self) -> bool {
        *self.signal.borrow()
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<bool> {
        self.signal.subscribe()
    }

    pub(super) async fn wait(&self) {
        let _ = self.subscribe().wait_for(|stop| *stop).await;
    }

    pub(super) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap();
        if self.requested() {
            return;
        }
        while let Some(result) = tasks.try_join_next() {
            log_background_exit(result);
        }
        tasks.spawn(task);
    }

    pub(super) async fn drain(&self) {
        let mut tasks = {
            let mut tasks = self.tasks.lock().unwrap();
            self.signal.send_replace(true);
            std::mem::take(&mut *tasks)
        };
        while let Some(result) = tasks.join_next().await {
            log_background_exit(result);
        }
    }
}

fn log_background_exit(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result {
        tracing::error!(%error, "background service stopped unexpectedly");
    }
}
