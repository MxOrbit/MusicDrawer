use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post, put},
};
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::{
    application::{Application, SourceChanged, root_key},
    domain::{
        jobs::{Job, JobKind},
        sources::{Source, SourceAction, SourceConfig},
    },
};

use super::{
    ApiError, ErrorBody, internal, require_directory, validate_archive_albums,
    validate_group_albums, validate_music_archive,
};

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/sources", get(list).post(create))
        .route("/sources/{id}", put(update).delete(delete))
        .route("/sources/{id}/scan", post(scan))
        .route("/sources/{id}/backfill", post(backfill))
        .route("/sources/{id}/run/{kind}", post(run))
}

#[utoipa::path(get, path="/api/sources", responses((status=200, body=Vec<Source>)))]
pub(super) async fn list(State(app): State<Application>) -> Result<Json<Vec<Source>>, ApiError> {
    let Some(root) = current_root(&app).await? else {
        return Ok(Json(Vec::new()));
    };
    Ok(Json(
        app.store.sources_for_root(&root).await.map_err(internal)?,
    ))
}

#[utoipa::path(post, path="/api/sources", request_body=SourceConfig, responses(
    (status=201, body=Source), (status=400, body=ErrorBody), (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn create(
    State(app): State<Application>,
    input: Result<Json<SourceConfig>, JsonRejection>,
) -> Result<(StatusCode, Json<Source>), ApiError> {
    let config = source_config(&app, input).await?;
    let root_key = current_root(&app)
        .await?
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))?;
    validate(&app, &config, None).await?;
    let mut source = Source {
        id: Uuid::new_v4().to_string(),
        config,
        revision: 1,
        root_key,
    };
    if !app.create_source(&mut source).await.map_err(internal)? {
        return Err(ApiError(StatusCode::CONFLICT, "source_directory_in_use"));
    }
    app.sources_changed().await;
    Ok((StatusCode::CREATED, Json(source)))
}

#[utoipa::path(put, path="/api/sources/{id}", params(("id"=String, Path)), request_body=SourceConfig, responses(
    (status=200, body=Source), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn update(
    State(app): State<Application>,
    Path(id): Path<String>,
    input: Result<Json<SourceConfig>, JsonRejection>,
) -> Result<Json<Source>, ApiError> {
    let mut config = source_config(&app, input).await?;
    let mut source = lookup(&app, &id).await?;
    require_source_root(&app, &source).await?;
    let mut saved_directory = source.config.directory.clone();
    app.normalize_directory_paths([&mut saved_directory])
        .await
        .map_err(internal)?;
    if config.directory != saved_directory {
        return Err(ApiError(StatusCode::CONFLICT, "source_directory_locked"));
    }
    validate(&app, &config, Some(&source.config)).await?;
    config.directory.clone_from(&source.config.directory);
    source.config = config;
    if !app.store.update_source(&source).await.map_err(internal)? {
        return Err(ApiError(StatusCode::CONFLICT, "source_conflict"));
    }
    source.revision += 1;
    app.sources_changed().await;
    Ok(Json(source))
}

#[utoipa::path(delete, path="/api/sources/{id}", params(("id"=String, Path)), responses(
    (status=204, description="Source deleted"), (status=404, body=ErrorBody)))]
pub(super) async fn delete(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if !app.store.delete_source(&id).await.map_err(internal)? {
        return Err(source_not_found());
    }
    app.sources_changed().await;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(post, path="/api/sources/{id}/scan", params(("id"=String, Path)), responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn scan(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let source = lookup(&app, &id).await?;
    require_source_root(&app, &source).await?;
    require_directory(&app, &source.config.directory).await?;
    let job = app.scan_source(&source).await.map_err(submit_error)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[utoipa::path(post, path="/api/sources/{id}/backfill", params(("id"=String, Path)), responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn backfill(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let source = lookup(&app, &id).await?;
    require_source_root(&app, &source).await?;
    require_directory(&app, &source.config.directory).await?;
    let rule = source.config.rule(JobKind::Tag).ok_or(ApiError(
        StatusCode::BAD_REQUEST,
        "source_action_unavailable",
    ))?;
    validate_action(&app, &rule.action).await?;
    let job = app
        .backfill_source(&source, rule)
        .await
        .map_err(submit_error)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

#[utoipa::path(post, path="/api/sources/{id}/run/{kind}", params(("id"=String, Path), ("kind"=JobKind, Path)), responses(
    (status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn run(
    State(app): State<Application>,
    path: Result<Path<(String, JobKind)>, axum::extract::rejection::PathRejection>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let Path((id, kind)) =
        path.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "source_action_unavailable"))?;
    let source = lookup(&app, &id).await?;
    require_source_root(&app, &source).await?;
    require_directory(&app, &source.config.directory).await?;
    let rule = source.config.rule(kind).ok_or(ApiError(
        StatusCode::BAD_REQUEST,
        "source_action_unavailable",
    ))?;
    validate_action(&app, &rule.action).await?;
    let job = app
        .run_source_rule(&source, rule)
        .await
        .map_err(submit_error)?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

fn submit_error(error: anyhow::Error) -> ApiError {
    if error.downcast_ref::<SourceChanged>().is_some() {
        ApiError(StatusCode::CONFLICT, "source_conflict")
    } else {
        internal(error)
    }
}

fn source_not_found() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "source_not_found")
}

async fn lookup(app: &Application, id: &str) -> Result<Source, ApiError> {
    app.store
        .source(id)
        .await
        .map_err(internal)?
        .ok_or_else(source_not_found)
}

async fn source_config(
    app: &Application,
    input: Result<Json<SourceConfig>, JsonRejection>,
) -> Result<SourceConfig, ApiError> {
    let Json(mut config) =
        input.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_source"))?;
    app.normalize_directory_paths([&mut config.directory])
        .await
        .map_err(internal)?;
    for rule in &mut config.actions {
        let (group, archive, music) = match &mut rule.action {
            SourceAction::GroupAlbums { group_albums } => (Some(group_albums), None, None),
            SourceAction::ArchiveAlbums { archive_albums } => (None, Some(archive_albums), None),
            SourceAction::ArchiveMusic { archive_music } => {
                (None, None, Some(archive_music.as_mut()))
            }
            _ => continue,
        };
        app.normalize_archive_paths(None, group, archive, music)
            .await
            .map_err(internal)?;
        if let SourceAction::ArchiveMusic { archive_music } = &mut rule.action {
            archive_music.normalize();
            archive_music.normalize_scope(&config.directory, false);
            rule.scope = Default::default();
        }
    }
    Ok(config)
}

async fn current_root(app: &Application) -> Result<Option<String>, ApiError> {
    let root = app.root.clone();
    spawn_blocking(move || root_key(&root).ok())
        .await
        .map_err(internal)
}

async fn require_source_root(app: &Application, source: &Source) -> Result<(), ApiError> {
    if current_root(app).await?.as_deref() != Some(source.root_key.as_str()) {
        return Err(ApiError(StatusCode::CONFLICT, "music_root_changed"));
    }
    Ok(())
}

async fn validate(
    app: &Application,
    config: &SourceConfig,
    previous: Option<&SourceConfig>,
) -> Result<(), ApiError> {
    if config.watch_quiet_seconds == 0 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_source"));
    }
    require_directory(app, &config.directory).await?;
    let now = jiff::Timestamp::now().as_millisecond();
    let editing = previous.is_some_and(|saved| saved != config);
    let mut kinds = Vec::new();
    for &kind in &config.disabled_unconfigured_actions {
        if !matches!(
            kind,
            JobKind::Scan
                | JobKind::Tag
                | JobKind::GroupAlbums
                | JobKind::ArchiveAlbums
                | JobKind::ArchiveMusic
                | JobKind::FindDuplicates
        ) || kinds.contains(&kind)
        {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_source"));
        }
        kinds.push(kind);
    }
    for rule in &config.actions {
        let kind = rule.action.kind();
        let saved = previous.and_then(|config| config.rule(kind));
        // A saved legacy schedule may round-trip while editing unrelated
        // actions. Duplicate comparisons can only be started manually.
        if kind == JobKind::FindDuplicates && !rule.schedules.is_empty() && saved != Some(rule) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_schedule"));
        }
        if kinds.contains(&kind) || (rule.on_discovery && !rule.action.supports_discovery()) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_source"));
        }
        kinds.push(kind);
        let mut times = HashSet::new();
        for schedule in &rule.schedules {
            if !times.insert((&schedule.time, &schedule.timezone)) {
                return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_schedule"));
            }
            schedule
                .next_after(now)
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_schedule"))?;
        }
        let preserve_legacy = editing
            && matches!(kind, JobKind::GroupAlbums | JobKind::ArchiveAlbums)
            && saved.is_some_and(|old| {
                (old.enabled || !rule.enabled)
                    && old.action == rule.action
                    && old.schedules == rule.schedules
                    && old.on_discovery == rule.on_discovery
                    && old.scope == rule.scope
            });
        if !preserve_legacy {
            validate_action(app, &rule.action).await?;
        }
    }
    Ok(())
}

async fn validate_action(app: &Application, action: &SourceAction) -> Result<(), ApiError> {
    match action {
        SourceAction::Scan {} | SourceAction::FindDuplicates { .. } => Ok(()),
        SourceAction::Tag { tagging } => super::validate_catalog(app, tagging),
        SourceAction::ArchiveMusic { archive_music } => {
            validate_music_archive(app, archive_music).await
        }
        SourceAction::GroupAlbums { group_albums } => {
            validate_group_albums(app, group_albums).await
        }
        SourceAction::ArchiveAlbums { archive_albums } => {
            validate_archive_albums(app, archive_albums).await
        }
    }
}

#[tokio::test]
async fn edits_preserve_unavailable_legacy_actions_but_runs_and_changes_revalidate()
-> anyhow::Result<()> {
    use crate::infrastructure::{providers::Providers, storage::Store};
    use serde_json::json;

    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    std::fs::create_dir(root.join("Inbox"))?;
    let store = Store::connect("sqlite::memory:").await?;
    let source = Source {
        id: "saved".into(),
        root_key: root_key(&root)?,
        revision: 1,
        config: serde_json::from_value(json!({
            "directory":"Inbox",
            "actions":[
                {"action":{"kind":"group_albums","group_albums":{
                    "destination":"Missing","release_mode":"copy"
                }},"schedules":[{"time":"05:30"}]},
                {"action":{"kind":"archive_albums","archive_albums":{
                    "destination":"","catalogs":["discogs"]
                }}}
            ]
        }))?,
    };
    assert!(store.create_folder_automation(&source).await?);
    let app = Application::start(root, store.clone(), Providers::new()?);
    let edit = |config| {
        update(
            State(app.clone()),
            Path(source.id.clone()),
            Ok(Json(config)),
        )
    };
    let mut config = source.config.clone();
    assert!(matches!(
        edit(config.clone()).await,
        Err(ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))
    ));
    config.grace_seconds = 60;
    assert!(edit(config.clone()).await.is_ok());
    config.actions.push(serde_json::from_value(json!({
        "action":{"kind":"archive_music","archive_music":{"tracks":{"destination":""}}}
    }))?);
    assert!(edit(config.clone()).await.is_ok());
    config.actions[0].enabled = false;
    assert!(edit(config.clone()).await.is_ok());
    config.actions[1].enabled = false;
    assert!(edit(config.clone()).await.is_ok());
    let saved = store.source(&source.id).await?.unwrap();
    for (index, rule) in source.config.actions.iter().enumerate() {
        assert_eq!(saved.config.actions[index].action, rule.action);
        assert!(!saved.config.actions[index].enabled);
    }
    assert_eq!(saved.config.actions[2].action.kind(), JobKind::ArchiveMusic);
    for (kind, status, code) in [
        (
            JobKind::GroupAlbums,
            StatusCode::BAD_REQUEST,
            "directory_unavailable",
        ),
        (
            JobKind::ArchiveAlbums,
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
        ),
    ] {
        let mut enable = config.clone();
        enable
            .actions
            .iter_mut()
            .find(|rule| rule.action.kind() == kind)
            .unwrap()
            .enabled = true;
        assert!(
            matches!(edit(enable).await, Err(ApiError(actual, error)) if (actual, error) == (status, code))
        );
        let attempted = run(State(app.clone()), Ok(Path((source.id.clone(), kind)))).await;
        assert!(
            matches!(attempted, Err(ApiError(actual, error)) if (actual, error) == (status, code))
        );
    }
    let mut rescheduled = config.clone();
    rescheduled.actions[0].schedules[0].time = "06:30".into();
    let mut discovery = config.clone();
    discovery.actions[0].on_discovery = true;
    let mut scope = config.clone();
    scope.actions[0].scope = crate::domain::sources::SourceScope::WholeDirectory;
    for changed in [rescheduled, discovery, scope] {
        assert!(matches!(
            edit(changed).await,
            Err(ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))
        ));
    }
    let mut bad_schedule = config.clone();
    bad_schedule.actions[0].schedules[0].time = "25:00".into();
    assert!(matches!(
        edit(bad_schedule).await,
        Err(ApiError(_, "invalid_schedule"))
    ));
    assert!(matches!(
        create(State(app.clone()), Ok(Json(config.clone()))).await,
        Err(ApiError(_, "directory_unavailable"))
    ));
    if let SourceAction::GroupAlbums { group_albums } = &mut config.actions[0].action {
        group_albums.update_cue = false;
    }
    assert!(matches!(
        edit(config).await,
        Err(ApiError(_, "directory_unavailable"))
    ));
    assert_eq!(store.source(&source.id).await?, Some(saved));
    Ok(())
}
