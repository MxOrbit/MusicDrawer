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
        jobs::Job,
        sources::{Source, SourceAction, SourceConfig},
    },
};

use super::{
    ApiError, ErrorBody, internal, require_directory, validate_archive, validate_archive_albums,
    validate_group_albums, validate_rename_options,
};

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/sources", get(list).post(create))
        .route("/sources/{id}", put(update).delete(delete))
        .route("/sources/{id}/scan", post(scan))
}

#[utoipa::path(get, path="/api/sources", responses((status=200, body=Vec<Source>)))]
pub(super) async fn list(State(app): State<Application>) -> Result<Json<Vec<Source>>, ApiError> {
    Ok(Json(app.store.sources().await.map_err(internal)?))
}

#[utoipa::path(post, path="/api/sources", request_body=SourceConfig, responses(
    (status=201, body=Source), (status=400, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn create(
    State(app): State<Application>,
    input: Result<Json<SourceConfig>, JsonRejection>,
) -> Result<(StatusCode, Json<Source>), ApiError> {
    let config = source_config(input)?;
    let root_key = current_root(&app)
        .await?
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))?;
    validate(&app, &config).await?;
    let source = Source {
        id: Uuid::new_v4().to_string(),
        config,
        revision: 1,
        root_key,
    };
    app.store.create_source(&source).await.map_err(internal)?;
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
    let config = source_config(input)?;
    let mut source = lookup(&app, &id).await?;
    require_source_root(&app, &source).await?;
    if config.directory != source.config.directory {
        return Err(ApiError(StatusCode::CONFLICT, "source_directory_locked"));
    }
    validate(&app, &config).await?;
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
    validate_directories_and_action(&app, &source.config).await?;
    let job = app.scan_source(&source).await.map_err(|error| {
        if error.downcast_ref::<SourceChanged>().is_some() {
            ApiError(StatusCode::CONFLICT, "source_conflict")
        } else {
            internal(error)
        }
    })?;
    Ok((StatusCode::ACCEPTED, Json(job)))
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

fn source_config(
    input: Result<Json<SourceConfig>, JsonRejection>,
) -> Result<SourceConfig, ApiError> {
    input
        .map(|Json(config)| config)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_source"))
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

async fn validate(app: &Application, config: &SourceConfig) -> Result<(), ApiError> {
    if let Some(schedule) = &config.schedule {
        schedule
            .next_after(jiff::Timestamp::now().as_millisecond())
            .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_schedule"))?;
    }
    validate_directories_and_action(app, config).await
}

async fn validate_directories_and_action(
    app: &Application,
    config: &SourceConfig,
) -> Result<(), ApiError> {
    require_directory(app, &config.directory).await?;
    match &config.action {
        SourceAction::Scan => Ok(()),
        SourceAction::Tag { tagging } => super::validate_catalog(app, tagging),
        SourceAction::Rename { options } => validate_rename_options(options),
        SourceAction::ArchiveTracks { archive } => validate_archive(app, archive).await,
        SourceAction::GroupAlbums { group_albums } => {
            validate_group_albums(app, group_albums).await
        }
        SourceAction::ArchiveAlbums { archive_albums } => {
            validate_archive_albums(app, archive_albums).await
        }
    }
}
