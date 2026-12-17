use anyhow::Result;

use super::{Application, Job, Journal, Mode, Outcome, State, advance};
use crate::application::queue::{Stopping, check_shutdown};

impl Application {
    /// During cancellation the worker has drained and the caller supplies
    /// its terminal view. Background repair only sees terminal jobs.
    pub(in crate::application) async fn repair_archive_dispositions(
        &self,
        cancelled: Option<&Job>,
    ) -> Result<()> {
        check_shutdown()?;
        let root = self.inventory_root_key()?;
        for (id, winner) in self
            .store
            .archive_disposition_repairs(root, cancelled.map(|job| job.id.as_str()))
            .await?
        {
            check_shutdown()?;
            let result = async {
                let _guard = self.mutation.lock().await;
                check_shutdown()?;
                let job = match cancelled {
                    Some(job) => job.clone(),
                    None => {
                        let Some(job) = self
                            .store
                            .snapshot(&id)
                            .await?
                            .filter(|job| job.status.is_terminal())
                        else {
                            return Ok(());
                        };
                        job
                    }
                };
                self.reconcile_archive_disposition(&job, &winner).await
            }
            .await;
            if let Err(error) = result {
                if error.is::<Stopping>() {
                    return Err(error);
                }
                tracing::warn!(job = %id, %winner, %error, "archive disposition awaits reconciliation");
            }
        }
        Ok(())
    }

    async fn reconcile_archive_disposition(&self, job: &Job, winner: &str) -> Result<()> {
        let (_, Some(work)) = Journal::load(self, job, winner).await? else {
            return Ok(());
        };
        let paths = work
            .states
            .iter()
            .filter(|(path, state)| {
                !matches!(state, State::Waiting) && !work.reported.contains(*path)
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        for loser in paths {
            check_shutdown()?;
            if let Err(error) = self.reconcile_archive_loser(job, winner, &loser).await {
                if error.is::<Stopping>() {
                    return Err(error);
                }
                tracing::warn!(job = %job.id, %winner, %loser, %error, "archive loser awaits reconciliation");
            }
        }
        Ok(())
    }

    async fn reconcile_archive_loser(&self, job: &Job, winner: &str, loser: &str) -> Result<()> {
        let (mut journal, Some(mut work)) = Journal::load(self, job, winner).await? else {
            return Ok(());
        };
        let result = Box::pin(advance(&mut journal, &mut work, loser, Mode::Reconcile)).await?;
        if matches!(result, Outcome::Moved(_) | Outcome::Deleted) {
            super::super::selection::repair_other_copy(self, job, winner, loser, result).await?;
            work.reported.insert(loser.to_owned());
            journal.save(&work, None, false).await?;
        }
        Ok(())
    }
}

pub(in crate::application::albums::music) async fn acknowledge(
    app: &Application,
    job: &Job,
    winner: &str,
    loser: &str,
) -> Result<()> {
    let _guard = app.mutation.lock().await;
    let (mut journal, Some(mut work)) = Journal::load(app, job, winner).await? else {
        return Ok(());
    };
    if matches!(
        work.states.get(loser),
        Some(State::Finished(Outcome::Moved(_) | Outcome::Deleted))
    ) && work.reported.insert(loser.to_owned())
    {
        journal.save(&work, None, false).await?;
    }
    Ok(())
}
