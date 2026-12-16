use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Pool, Store};
use crate::domain::{
    jobs::{ArchivePreferences, Job, JobKind, PreferenceUpdate, TaggingPreferences},
    refinement::Catalog,
    tagging::MatchMode,
};

const SOURCES: &str = "sources";
const TAG_MATCH_MODE: &str = "tag_match_mode";
const ARCHIVE_MATCH_MODE: &str = "archive_match_mode";
const ALBUM_DIRECTORY: &str = "album_directory";
const ALBUM_FILENAME: &str = "album_filename";
const TRACK_DIRECTORY: &str = "track_directory";
const TRACK_FILENAME: &str = "track_filename";

#[derive(Deserialize, Serialize)]
struct DirectoryTemplate<T> {
    template: T,
    custom: bool,
    fallback: Option<T>,
}

#[derive(Deserialize, Serialize)]
struct FilenameTemplate<T> {
    template: Option<T>,
    custom: bool,
    skip_missing: bool,
}

fn online_options(job: &Job) -> Option<(&[Catalog], MatchMode)> {
    match job.kind {
        JobKind::Tag => Some((&job.tagging.catalogs, job.tagging.match_mode)),
        JobKind::ArchiveMusic => job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
            .filter(|rule| rule.lookup_enabled())
            .map(|rule| (rule.catalogs.as_slice(), rule.match_mode)),
        _ => None,
    }
}

type Update = (&'static str, Option<String>);

fn remember(
    updates: &mut Vec<Update>,
    key: &'static str,
    remember: Option<bool>,
    value: impl Serialize,
) -> Result<()> {
    if let Some(save) = remember {
        let value = save.then(|| serde_json::to_string(&value)).transpose()?;
        updates.push((key, value));
    }
    Ok(())
}

pub(super) fn updates(job: &Job, preferences: &PreferenceUpdate) -> Result<Vec<Update>> {
    let mut updates = Vec::new();
    // Acquire preference keys in the same order in every submission.
    if let Some((catalogs, mode)) = online_options(job) {
        remember(&mut updates, SOURCES, preferences.sources, catalogs)?;
        let key = if job.kind == JobKind::Tag {
            TAG_MATCH_MODE
        } else {
            ARCHIVE_MATCH_MODE
        };
        remember(&mut updates, key, preferences.remember_match_mode, mode)?;
    }
    if job.kind == JobKind::ArchiveMusic
        && let Some(options) = &job.archive_music
    {
        if let Some(rule) = &options.albums {
            remember(
                &mut updates,
                ALBUM_DIRECTORY,
                preferences.album_directory_template,
                DirectoryTemplate {
                    template: rule.directory_template.as_str(),
                    custom: rule.custom_directory,
                    fallback: rule.fallback_directory.as_deref(),
                },
            )?;
            remember(
                &mut updates,
                ALBUM_FILENAME,
                preferences.album_filename_template,
                FilenameTemplate {
                    template: rule.filename_template.as_deref(),
                    custom: rule.custom_filename,
                    skip_missing: rule.skip_missing_filename,
                },
            )?;
        }
        if let Some(rule) = &options.tracks {
            remember(
                &mut updates,
                TRACK_DIRECTORY,
                preferences.track_directory_template,
                DirectoryTemplate {
                    template: rule.directory_template.as_str(),
                    custom: rule.custom_directory,
                    fallback: rule.fallback_directory.as_deref(),
                },
            )?;
            remember(
                &mut updates,
                TRACK_FILENAME,
                preferences.track_filename_template,
                FilenameTemplate {
                    template: rule.filename_template.as_deref(),
                    custom: rule.custom_filename,
                    skip_missing: rule.skip_missing_filename,
                },
            )?;
        }
    }
    Ok(updates)
}

macro_rules! update {
    ($conn:expr, $job:expr, $preferences:expr) => {
        for (key, value) in
            $crate::infrastructure::storage::preferences::updates($job, &$preferences)?
        {
            // A clear writes NULL on the same key so it serializes with a concurrent save.
            sqlx::query(
                "INSERT INTO job_preferences (preference_key, value) VALUES ($1, $2)
                 ON CONFLICT (preference_key) DO UPDATE SET value = excluded.value",
            )
            .bind(key)
            .bind(value)
            .execute($conn)
            .await?;
        }
    };
}

pub(super) use update;

impl Store {
    async fn saved_preferences(&self) -> Result<Vec<(String, String)>> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let entries = sqlx::query_as(
                "SELECT preference_key, value FROM job_preferences WHERE value IS NOT NULL",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(entries)
        })
    }

    pub(crate) async fn archive_preferences(&self) -> Result<ArchivePreferences> {
        let mut preferences = ArchivePreferences::default();
        for (key, value) in self.saved_preferences().await? {
            match key.as_str() {
                ALBUM_DIRECTORY => {
                    let saved: DirectoryTemplate<String> = serde_json::from_str(&value)?;
                    preferences.album_directory_template = Some(saved.template);
                    preferences.album_custom_directory = Some(saved.custom);
                    preferences.album_fallback_directory = saved.fallback;
                }
                ALBUM_FILENAME => {
                    let saved: FilenameTemplate<String> = serde_json::from_str(&value)?;
                    preferences.album_filename_template = saved.template;
                    preferences.album_custom_filename = Some(saved.custom);
                    preferences.album_skip_missing_filename = Some(saved.skip_missing);
                }
                TRACK_DIRECTORY => {
                    let saved: DirectoryTemplate<String> = serde_json::from_str(&value)?;
                    preferences.track_directory_template = Some(saved.template);
                    preferences.track_custom_directory = Some(saved.custom);
                    preferences.track_fallback_directory = saved.fallback;
                }
                TRACK_FILENAME => {
                    let saved: FilenameTemplate<String> = serde_json::from_str(&value)?;
                    preferences.track_filename_template = saved.template;
                    preferences.track_custom_filename = Some(saved.custom);
                    preferences.track_skip_missing_filename = Some(saved.skip_missing);
                }
                ARCHIVE_MATCH_MODE => preferences.match_mode = Some(serde_json::from_str(&value)?),
                _ => {}
            }
        }
        Ok(preferences)
    }

    pub(crate) async fn tagging_preferences(&self) -> Result<TaggingPreferences> {
        let mut preferences = TaggingPreferences::default();
        for (key, value) in self.saved_preferences().await? {
            match key.as_str() {
                SOURCES => preferences.catalogs = Some(serde_json::from_str(&value)?),
                TAG_MATCH_MODE => preferences.match_mode = Some(serde_json::from_str(&value)?),
                _ => {}
            }
        }
        Ok(preferences)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{
            inventory::{InventoryObservation, ObservationChange},
            media::Media,
        },
    };

    const CATALOGS: [Catalog; 3] = [Catalog::Netease, Catalog::Discogs, Catalog::Musicbrainz];

    fn remember_sources(remember: bool) -> PreferenceUpdate {
        PreferenceUpdate {
            sources: Some(remember),
            ..Default::default()
        }
    }

    fn tag_job() -> Result<Job> {
        let mut job = queued(JobKind::Tag, String::new())?;
        job.tagging.catalogs = CATALOGS.to_vec();
        Ok(job)
    }

    #[tokio::test]
    async fn preferences_persist_across_roots_and_reopens() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let store = Store::connect(&url).await?;
        let initial = store.tagging_preferences().await?;
        assert_eq!(initial.catalogs, None);
        assert_eq!(initial.match_mode, None);
        let mut saved = tag_job()?;
        saved.tagging.match_mode = MatchMode::Relaxed;
        store
            .create_scoped_with_preferences(
                &saved,
                "first-root",
                PreferenceUpdate {
                    remember_match_mode: Some(true),
                    ..remember_sources(true)
                },
            )
            .await?;
        drop(store);

        let store = Store::connect(&url).await?;
        let mut other = tag_job()?;
        other.tagging.catalogs = vec![Catalog::Qqmusic];
        store.create_scoped(&other, "second-root").await?;
        let clear = || PreferenceUpdate {
            remember_match_mode: Some(false),
            ..remember_sources(false)
        };
        let scan = queued(JobKind::Scan, String::new())?;
        store
            .create_scoped_with_preferences(&scan, "second-root", clear())
            .await?;
        let saved_preferences = store.tagging_preferences().await?;
        assert_eq!(saved_preferences.catalogs, Some(CATALOGS.to_vec()));
        assert_eq!(saved_preferences.match_mode, Some(MatchMode::Relaxed));
        assert_eq!(store.archive_preferences().await?.match_mode, None);
        assert!(
            store
                .create_scoped_with_preferences(&saved, "first-root", clear())
                .await
                .is_err()
        );
        let preserved = store.tagging_preferences().await?;
        assert_eq!(preserved.catalogs, saved_preferences.catalogs);
        assert_eq!(preserved.match_mode, saved_preferences.match_mode);
        let cleared = tag_job()?;
        store
            .create_scoped_with_preferences(&cleared, "second-root", clear())
            .await?;
        assert_eq!(
            store.get(&cleared.id).await?.unwrap().tagging.catalogs,
            CATALOGS
        );
        drop(store);
        let reopened = Store::connect(&url).await?.tagging_preferences().await?;
        assert_eq!(reopened.catalogs, None);
        assert_eq!(reopened.match_mode, None);
        Ok(())
    }

    #[tokio::test]
    async fn inventory_preference_and_frozen_job_commit_together() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        let root = "root";
        let path = "track.wav";
        store
            .observe_file(
                root,
                &InventoryObservation {
                    path: path.into(),
                    expected: None,
                    change: ObservationChange::Read {
                        identity: "identity".into(),
                        version: "version".into(),
                        media: Media::default(),
                    },
                },
            )
            .await?;
        let file = store.inventory_path(root, path).await?.unwrap();
        let selection = [file.id];
        let mut job = tag_job()?;
        job.tagging.match_mode = MatchMode::Relaxed;
        let preferences = || PreferenceUpdate {
            remember_match_mode: Some(true),
            ..remember_sources(true)
        };
        assert!(
            store
                .create_inventory_job_with_preferences(
                    &job,
                    root,
                    &["missing-id".into()],
                    preferences(),
                )
                .await
                .is_err()
        );
        assert_eq!(store.tagging_preferences().await?.catalogs, None);

        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_preference BEFORE INSERT ON job_preferences
             WHEN NEW.preference_key = 'tag_match_mode'
             BEGIN SELECT RAISE(ABORT, 'injected preference failure'); END;",
        )
        .execute(pool)
        .await?;
        let error = store
            .create_inventory_job_with_preferences(&job, root, &selection, preferences())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected preference failure"));
        assert!(store.get(&job.id).await?.is_none());
        assert!(
            store
                .job_inventory_inputs(&job.id, None, 10)
                .await?
                .is_empty()
        );
        let rolled_back = store.tagging_preferences().await?;
        assert_eq!(rolled_back.catalogs, None);
        assert_eq!(rolled_back.match_mode, None);

        sqlx::raw_sql("DROP TRIGGER reject_preference")
            .execute(pool)
            .await?;
        store
            .create_inventory_job_with_preferences(&job, root, &selection, preferences())
            .await?;
        assert!(store.job_inputs_sealed(&job.id).await?);
        assert_eq!(
            store.job_inventory_inputs(&job.id, None, 10).await?[0]
                .file
                .id,
            selection[0]
        );
        let saved = store.tagging_preferences().await?;
        assert_eq!(saved.catalogs, Some(CATALOGS.to_vec()));
        assert_eq!(saved.match_mode, Some(MatchMode::Relaxed));
        Ok(())
    }

    #[tokio::test]
    async fn both_templates_and_the_archive_job_commit_together() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let store = Store::connect(&url).await?;
        let mut job = queued(JobKind::ArchiveMusic, String::new())?;
        job.archive_music = Some(serde_json::from_value(serde_json::json!({
            "tracks": {
                "destination": "Library",
                "directory_template": "Tracks/{artist}",
                "custom_directory": true,
                "filename_template": "{title} - {artist}",
                "custom_filename": true
            }
        }))?);
        let save_both = || PreferenceUpdate {
            track_directory_template: Some(true),
            track_filename_template: Some(true),
            ..Default::default()
        };
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_second_template BEFORE INSERT ON job_preferences
             WHEN NEW.preference_key = 'track_filename'
             BEGIN SELECT RAISE(ABORT, 'second template rejected'); END;",
        )
        .execute(pool)
        .await?;
        let error = store
            .create_scoped_with_preferences(&job, "root", save_both())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("second template rejected"));
        assert!(store.get(&job.id).await?.is_none());
        let templates = store.archive_preferences().await?;
        assert!(templates.track_directory_template.is_none());
        assert!(templates.track_filename_template.is_none());
        sqlx::raw_sql("DROP TRIGGER reject_second_template")
            .execute(pool)
            .await?;
        store
            .create_scoped_with_preferences(&job, "root", save_both())
            .await?;
        drop(store);

        let store = Store::connect(&url).await?;
        let saved = store.archive_preferences().await?;
        assert_eq!(
            saved.track_directory_template.as_deref(),
            Some("Tracks/{artist}")
        );
        assert_eq!(
            saved.track_filename_template.as_deref(),
            Some("{title} - {artist}")
        );
        assert_eq!(
            store.get(&job.id).await?.unwrap().archive_music,
            job.archive_music
        );
        Ok(())
    }

    #[tokio::test]
    async fn album_job_sources_and_mode_roll_back_if_saving_the_template_fails() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        store
            .create_scoped_with_preferences(&tag_job()?, "root", remember_sources(true))
            .await?;
        let mut job = queued(JobKind::ArchiveMusic, String::new())?;
        job.archive_music = Some(serde_json::from_value(serde_json::json!({
            "albums": {
                "destination": "Library",
                "directory_template": "{date}/{album}",
                "custom_directory": true,
                "catalogs": ["musicbrainz", "netease"],
                "match_mode": "relaxed"
            }
        }))?);
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_template BEFORE INSERT ON job_preferences
             WHEN NEW.preference_key = 'album_directory'
             BEGIN SELECT RAISE(ABORT, 'template rejected'); END;",
        )
        .execute(pool)
        .await?;
        let error = store
            .create_scoped_with_preferences(
                &job,
                "root",
                PreferenceUpdate {
                    sources: Some(true),
                    album_directory_template: Some(true),
                    remember_match_mode: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("template rejected"));
        assert!(store.get(&job.id).await?.is_none());
        assert_eq!(
            store.tagging_preferences().await?.catalogs,
            Some(CATALOGS.to_vec())
        );
        let archive = store.archive_preferences().await?;
        assert_eq!(archive.match_mode, None);
        assert_eq!(archive.album_directory_template, None);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_preference_save_and_clear_commit_consistently() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let writer = Store::connect(&url).await?;
        let clearer = Store::connect(&url).await?;
        let mut saved = tag_job()?;
        saved.tagging.match_mode = MatchMode::Relaxed;
        let cleared = tag_job()?;
        let remember_both = |remember| PreferenceUpdate {
            remember_match_mode: Some(remember),
            ..remember_sources(remember)
        };
        tokio::try_join!(
            writer.create_scoped_with_preferences(&saved, "first-root", remember_both(true)),
            clearer.create_scoped_with_preferences(&cleared, "second-root", remember_both(false)),
        )?;
        assert!(writer.get(&saved.id).await?.is_some());
        assert!(writer.get(&cleared.id).await?.is_some());
        let result = writer.tagging_preferences().await?;
        match result.catalogs {
            Some(catalogs) => {
                assert_eq!(catalogs, CATALOGS);
                assert_eq!(result.match_mode, Some(MatchMode::Relaxed));
            }
            None => assert_eq!(result.match_mode, None),
        }

        let mut source_job = tag_job()?;
        source_job.tagging.catalogs = vec![Catalog::Qqmusic];
        let mode_job = tag_job()?;
        tokio::try_join!(
            writer.create_scoped_with_preferences(
                &source_job,
                "first-root",
                remember_sources(true)
            ),
            clearer.create_scoped_with_preferences(
                &mode_job,
                "second-root",
                PreferenceUpdate {
                    remember_match_mode: Some(true),
                    ..Default::default()
                }
            ),
        )?;
        let result = writer.tagging_preferences().await?;
        assert_eq!(result.catalogs, Some(vec![Catalog::Qqmusic]));
        assert_eq!(result.match_mode, Some(MatchMode::Strict));
        Ok(())
    }
}
