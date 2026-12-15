use anyhow::Result;

use super::{Pool, Store};
use crate::domain::{
    jobs::{ArchivePreferences, Job, JobKind, PreferenceUpdate, TaggingPreferences},
    refinement::Catalog,
    tagging::MatchMode,
};

const ALBUM_DIRECTORY: &str = "album_directory";
const ALBUM_FILENAME: &str = "album_filename";
const ALBUM_CUSTOM_DIRECTORY: &str = "album_custom_directory";
const ALBUM_FALLBACK_DIRECTORY: &str = "album_fallback_directory";
const ALBUM_CUSTOM_FILENAME: &str = "album_custom_filename";
const ALBUM_SKIP_MISSING_FILENAME: &str = "album_skip_missing_filename";
const TRACK_DIRECTORY: &str = "track_directory";
const TRACK_FILENAME: &str = "track_filename";
const TRACK_CUSTOM_DIRECTORY: &str = "track_custom_directory";
const TRACK_FALLBACK_DIRECTORY: &str = "track_fallback_directory";
const TRACK_CUSTOM_FILENAME: &str = "track_custom_filename";
const TRACK_SKIP_MISSING_FILENAME: &str = "track_skip_missing_filename";
const TAG_MATCH_MODE: &str = "tag_match_mode";
const ALBUM_MATCH_MODE: &str = "album_match_mode";

fn online_options(job: &Job) -> Option<(&[Catalog], MatchMode)> {
    match job.kind {
        JobKind::Tag => Some((&job.tagging.catalogs, job.tagging.match_mode)),
        JobKind::ArchiveAlbums => job
            .archive_albums
            .as_ref()
            .filter(|options| options.lookup_enabled())
            .map(|options| (options.catalogs.as_slice(), options.match_mode)),
        JobKind::ArchiveMusic => job
            .archive_music
            .as_ref()
            .and_then(|options| options.albums.as_ref())
            .filter(|rule| rule.lookup_enabled())
            .map(|rule| (rule.catalogs.as_slice(), rule.match_mode)),
        _ => None,
    }
}

pub(super) fn source_catalogs(job: &Job) -> Option<&[Catalog]> {
    online_options(job).map(|(catalogs, _)| catalogs)
}

fn boolean(enabled: bool) -> &'static str {
    if enabled { "true" } else { "false" }
}

type Update<'a> = (&'static str, Option<&'a str>);

fn remember_template<'a>(
    updates: &mut Vec<Update<'a>>,
    remember: Option<bool>,
    entries: [Update<'a>; 3],
) {
    if let Some(save) = remember {
        updates.extend(entries.map(|(key, value)| (key, value.filter(|_| save))));
    }
}

pub(super) fn keyed_updates<'a>(job: &'a Job, preferences: &PreferenceUpdate) -> Vec<Update<'a>> {
    let mut updates = Vec::new();
    // The existing keyed table can store modes independently of the shared source order.
    if preferences.remember_match_mode
        && let Some((_, mode)) = online_options(job)
    {
        let key = if job.kind == JobKind::Tag {
            TAG_MATCH_MODE
        } else {
            ALBUM_MATCH_MODE
        };
        let value = match mode {
            MatchMode::Strict => "strict",
            MatchMode::Relaxed => "relaxed",
        };
        updates.push((key, Some(value)));
    }
    if let Some(options) = &job.archive_albums {
        remember_template(
            &mut updates,
            preferences.directory_template,
            [
                (ALBUM_DIRECTORY, Some(&options.directory_template)),
                (ALBUM_CUSTOM_DIRECTORY, None),
                (ALBUM_FALLBACK_DIRECTORY, None),
            ],
        );
    }
    if let Some(options) = &job.archive {
        remember_template(
            &mut updates,
            preferences.directory_template,
            [
                (TRACK_DIRECTORY, Some(&options.directory_template)),
                (TRACK_CUSTOM_DIRECTORY, None),
                (TRACK_FALLBACK_DIRECTORY, None),
            ],
        );
        remember_template(
            &mut updates,
            preferences.filename_template,
            [
                (TRACK_FILENAME, options.filename_template.as_deref()),
                (TRACK_CUSTOM_FILENAME, None),
                (TRACK_SKIP_MISSING_FILENAME, None),
            ],
        );
    }
    if let Some(options) = &job.archive_music {
        if let Some(rule) = &options.albums {
            remember_template(
                &mut updates,
                preferences.album_directory_template,
                [
                    (ALBUM_DIRECTORY, Some(&rule.directory_template)),
                    (ALBUM_CUSTOM_DIRECTORY, Some(boolean(rule.custom_directory))),
                    (ALBUM_FALLBACK_DIRECTORY, rule.fallback_directory.as_deref()),
                ],
            );
            remember_template(
                &mut updates,
                preferences.album_filename_template,
                [
                    (ALBUM_FILENAME, rule.filename_template.as_deref()),
                    (ALBUM_CUSTOM_FILENAME, Some(boolean(rule.custom_filename))),
                    (
                        ALBUM_SKIP_MISSING_FILENAME,
                        Some(boolean(rule.skip_missing_filename)),
                    ),
                ],
            );
        }
        if let Some(rule) = &options.tracks {
            remember_template(
                &mut updates,
                preferences.track_directory_template,
                [
                    (TRACK_DIRECTORY, Some(&rule.directory_template)),
                    (TRACK_CUSTOM_DIRECTORY, Some(boolean(rule.custom_directory))),
                    (TRACK_FALLBACK_DIRECTORY, rule.fallback_directory.as_deref()),
                ],
            );
            remember_template(
                &mut updates,
                preferences.track_filename_template,
                [
                    (TRACK_FILENAME, rule.filename_template.as_deref()),
                    (TRACK_CUSTOM_FILENAME, Some(boolean(rule.custom_filename))),
                    (
                        TRACK_SKIP_MISSING_FILENAME,
                        Some(boolean(rule.skip_missing_filename)),
                    ),
                ],
            );
        }
    }
    updates
}

macro_rules! update {
    ($conn:expr, $job:expr, $preferences:expr) => {
        if let Some(remember) = $preferences.sources
            && let Some(catalogs) =
                $crate::infrastructure::storage::preferences::source_catalogs($job)
        {
            let catalogs = remember
                .then(|| serde_json::to_string(catalogs))
                .transpose()?;
            // A clear writes NULL on the same key so it serializes with saves even
            // when the database has never stored a preference.
            sqlx::query(
                "INSERT INTO tagging_preferences (singleton, catalogs) VALUES (1, $1)
                 ON CONFLICT (singleton) DO UPDATE SET catalogs = excluded.catalogs",
            )
            .bind(catalogs)
            .execute($conn)
            .await?;
        }
        for (key, value) in
            $crate::infrastructure::storage::preferences::keyed_updates($job, &$preferences)
        {
            sqlx::query(
                "INSERT INTO archive_preferences (template_key, template) VALUES ($1, $2)
                 ON CONFLICT (template_key) DO UPDATE SET template = excluded.template",
            )
            .bind(key)
            .bind(value)
            .execute($conn)
            .await?;
        }
    };
}

pub(super) use update;

fn decode_match_mode(value: String) -> Result<MatchMode> {
    Ok(serde_json::from_value(serde_json::Value::String(value))?)
}

impl Store {
    pub(crate) async fn archive_preferences(&self) -> Result<ArchivePreferences> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let entries: Vec<(String, String)> = sqlx::query_as(
                "SELECT template_key, template FROM archive_preferences WHERE template IS NOT NULL",
            )
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            let mut preferences = ArchivePreferences::default();
            for (key, value) in entries {
                match key.as_str() {
                    ALBUM_DIRECTORY => preferences.album_directory_template = Some(value),
                    ALBUM_FILENAME => preferences.album_filename_template = Some(value),
                    ALBUM_CUSTOM_DIRECTORY => {
                        preferences.album_custom_directory = Some(value.parse()?)
                    }
                    ALBUM_FALLBACK_DIRECTORY => preferences.album_fallback_directory = Some(value),
                    ALBUM_CUSTOM_FILENAME => {
                        preferences.album_custom_filename = Some(value.parse()?)
                    }
                    ALBUM_SKIP_MISSING_FILENAME => {
                        preferences.album_skip_missing_filename = Some(value.parse()?)
                    }
                    TRACK_DIRECTORY => preferences.track_directory_template = Some(value),
                    TRACK_FILENAME => preferences.track_filename_template = Some(value),
                    TRACK_CUSTOM_DIRECTORY => {
                        preferences.track_custom_directory = Some(value.parse()?)
                    }
                    TRACK_FALLBACK_DIRECTORY => preferences.track_fallback_directory = Some(value),
                    TRACK_CUSTOM_FILENAME => {
                        preferences.track_custom_filename = Some(value.parse()?)
                    }
                    TRACK_SKIP_MISSING_FILENAME => {
                        preferences.track_skip_missing_filename = Some(value.parse()?)
                    }
                    ALBUM_MATCH_MODE => preferences.match_mode = Some(decode_match_mode(value)?),
                    _ => continue,
                }
            }
            Ok(preferences)
        })
    }

    pub async fn remembered_tagging_catalogs(&self) -> Result<Option<Vec<Catalog>>> {
        Ok(self.tagging_preferences().await?.catalogs)
    }

    pub(crate) async fn tagging_preferences(&self) -> Result<TaggingPreferences> {
        with_pool!(&self.pool, pool, {
            let mut tx = pool.begin().await?;
            let (catalogs, mode): (Option<String>, Option<String>) = sqlx::query_as(
                "SELECT (SELECT catalogs FROM tagging_preferences WHERE singleton = 1),
                        (SELECT template FROM archive_preferences WHERE template_key = $1)",
            )
            .bind(TAG_MATCH_MODE)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(TaggingPreferences {
                catalogs: catalogs.as_deref().map(serde_json::from_str).transpose()?,
                match_mode: mode.map(decode_match_mode).transpose()?,
            })
        })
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
            organization::{ArchiveAlbumsOptions, ArchiveOptions},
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
        assert_eq!(store.remembered_tagging_catalogs().await?, None);
        assert_eq!(store.tagging_preferences().await?.match_mode, None);
        let mut saved = tag_job()?;
        saved.tagging.match_mode = MatchMode::Relaxed;
        store
            .create_scoped_with_preferences(
                &saved,
                "first-root",
                PreferenceUpdate {
                    remember_match_mode: true,
                    ..remember_sources(true)
                },
            )
            .await?;
        drop(store);

        let store = Store::connect(&url).await?;
        let mut other = tag_job()?;
        other.tagging.catalogs = vec![Catalog::Qqmusic];
        store.create_scoped(&other, "second-root").await?;
        let rename = queued(JobKind::Rename, String::new())?;
        store
            .create_scoped_with_preferences(&rename, "second-root", remember_sources(false))
            .await?;
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        assert_eq!(
            store.tagging_preferences().await?.match_mode,
            Some(MatchMode::Relaxed)
        );
        assert_eq!(store.archive_preferences().await?.match_mode, None);
        assert!(
            store
                .create_scoped_with_preferences(&saved, "first-root", remember_sources(false))
                .await
                .is_err()
        );
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        let cleared = tag_job()?;
        store
            .create_scoped_with_preferences(&cleared, "second-root", remember_sources(false))
            .await?;
        assert_eq!(
            store.get(&cleared.id).await?.unwrap().tagging.catalogs,
            CATALOGS
        );
        drop(store);
        assert_eq!(
            Store::connect(&url)
                .await?
                .remembered_tagging_catalogs()
                .await?,
            None
        );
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
            remember_match_mode: true,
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
        assert_eq!(store.remembered_tagging_catalogs().await?, None);

        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_preference BEFORE INSERT ON archive_preferences
             WHEN NEW.template_key = 'tag_match_mode'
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
        assert_eq!(store.remembered_tagging_catalogs().await?, None);
        assert_eq!(store.tagging_preferences().await?.match_mode, None);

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
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        assert_eq!(
            store.tagging_preferences().await?.match_mode,
            Some(MatchMode::Relaxed)
        );
        Ok(())
    }

    #[tokio::test]
    async fn both_templates_and_the_archive_job_commit_together() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let store = Store::connect(&url).await?;
        let mut job = queued(JobKind::ArchiveTracks, String::new())?;
        job.archive = Some(ArchiveOptions {
            destination: "Library".into(),
            directory_template: "Tracks/{artist}".into(),
            filename_template: Some("{title} - {artist}".into()),
            include_album_tracks: false,
            update_cue: false,
        });
        let save_both = || PreferenceUpdate {
            directory_template: Some(true),
            filename_template: Some(true),
            ..Default::default()
        };
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_second_template BEFORE INSERT ON archive_preferences
             WHEN (SELECT COUNT(*) FROM archive_preferences) = 1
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
        assert_eq!(store.get(&job.id).await?.unwrap().archive, job.archive);
        Ok(())
    }

    #[tokio::test]
    async fn album_job_sources_and_mode_roll_back_if_saving_the_template_fails() -> Result<()> {
        let store = Store::connect("sqlite::memory:").await?;
        store
            .create_scoped_with_preferences(&tag_job()?, "root", remember_sources(true))
            .await?;
        let mut job = queued(JobKind::ArchiveAlbums, String::new())?;
        job.archive_albums = Some(ArchiveAlbumsOptions {
            destination: "Library".into(),
            directory_template: "{date}/{album}".into(),
            lookup_release_date: true,
            catalogs: vec![Catalog::Musicbrainz, Catalog::Netease],
            prefer_cache: true,
            match_mode: MatchMode::Relaxed,
            update_cue: false,
            attachment_policy: Default::default(),
        });
        let Pool::Sqlite(pool) = &store.pool else {
            unreachable!();
        };
        sqlx::raw_sql(
            "CREATE TRIGGER reject_template BEFORE INSERT ON archive_preferences
             WHEN NEW.template_key = 'album_directory'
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
                    directory_template: Some(true),
                    remember_match_mode: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("template rejected"));
        assert!(store.get(&job.id).await?.is_none());
        assert_eq!(
            store.remembered_tagging_catalogs().await?,
            Some(CATALOGS.to_vec())
        );
        assert_eq!(store.archive_preferences().await?.match_mode, None);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_save_and_clear_share_one_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let url = format!("sqlite://{}", dir.path().join("library.db").display());
        let writer = Store::connect(&url).await?;
        let clearer = Store::connect(&url).await?;
        let saved = tag_job()?;
        let cleared = tag_job()?;
        tokio::try_join!(
            writer.create_scoped_with_preferences(&saved, "first-root", remember_sources(true)),
            clearer.create_scoped_with_preferences(
                &cleared,
                "second-root",
                remember_sources(false)
            ),
        )?;
        assert!(writer.get(&saved.id).await?.is_some());
        assert!(writer.get(&cleared.id).await?.is_some());
        if let Some(preference) = writer.remembered_tagging_catalogs().await? {
            assert_eq!(preference, CATALOGS);
        }
        let Pool::Sqlite(pool) = &writer.pool else {
            unreachable!();
        };
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tagging_preferences")
            .fetch_one(pool)
            .await?;
        assert_eq!(rows, 1);
        Ok(())
    }
}
