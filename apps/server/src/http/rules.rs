use axum::{
    Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{
    ApiError, ErrorBody, internal, validate_catalog, validate_cleanup, validate_music_archive,
};
use crate::{
    application::Application,
    domain::rules::{RuleConfig, RuleReference, TaskRule},
    infrastructure::storage::{RuleConflict, RuleDirectoryConflict, RuleInUse},
};

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/rules", get(list).post(create))
        .route("/rules/{id}", get(detail).put(update).delete(delete))
        .route("/rules/{id}/references", get(references))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateRule {
    name: String,
    config: RuleConfig,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateRule {
    version: i64,
    name: String,
    config: RuleConfig,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SavedRule {
    #[serde(flatten)]
    rule: TaskRule,
    affected_runs: Vec<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct RuleVersion {
    version: i64,
}

fn invalid() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_rule")
}

pub(super) fn write_error(error: anyhow::Error) -> ApiError {
    if error.is::<RuleConflict>() {
        ApiError(StatusCode::CONFLICT, "rule_changed")
    } else if error.is::<RuleDirectoryConflict>() {
        ApiError(StatusCode::CONFLICT, "rule_directory_conflict")
    } else if error.is::<RuleInUse>() {
        ApiError(StatusCode::CONFLICT, "rule_in_use")
    } else {
        internal(error)
    }
}

async fn lookup(app: &Application, id: &str) -> Result<TaskRule, ApiError> {
    app.store
        .task_rule(id)
        .await
        .map_err(internal)?
        .ok_or(ApiError(StatusCode::NOT_FOUND, "rule_not_found"))
}

async fn validate(app: &Application, rule: &mut TaskRule) -> Result<(), ApiError> {
    rule.name = rule.name.trim().to_owned();
    if rule.name.is_empty()
        || rule.name.chars().count() > 128
        || rule.name.contains(char::is_control)
    {
        return Err(invalid());
    }
    validate_config(app, &mut rule.config, "").await
}

pub(super) async fn validate_config(
    app: &Application,
    config: &mut RuleConfig,
    directory: &str,
) -> Result<(), ApiError> {
    match config {
        RuleConfig::Tag { tagging } => validate_catalog(app, tagging),
        RuleConfig::CleanupScan { cleanup_scan } => validate_cleanup(cleanup_scan),
        RuleConfig::ArchiveMusic { archive_music } => {
            let mut options = (**archive_music).clone().into();
            app.normalize_archive_paths(None, Some(&mut options))
                .await
                .map_err(internal)?;
            options.normalize();
            validate_music_archive(app, &options, directory).await?;
            **archive_music = options.into();
            Ok(())
        }
    }
}

#[utoipa::path(get, operation_id="list_task_rules", path="/api/rules", responses((status=200, body=Vec<TaskRule>)))]
pub(super) async fn list(State(app): State<Application>) -> Result<impl IntoResponse, ApiError> {
    let rules = app.store.task_rules().await.map_err(internal)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(rules)))
}

#[utoipa::path(get, operation_id="detail_task_rule", path="/api/rules/{id}", params(("id"=String, Path)), responses(
    (status=200, body=TaskRule), (status=404, body=ErrorBody)))]
pub(super) async fn detail(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(lookup(&app, &id).await?),
    ))
}

#[utoipa::path(get, operation_id="references_task_rule", path="/api/rules/{id}/references", params(("id"=String, Path)), responses(
    (status=200, body=Vec<RuleReference>), (status=404, body=ErrorBody)))]
pub(super) async fn references(
    State(app): State<Application>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    lookup(&app, &id).await?;
    let references = app
        .store
        .task_rule_references(&id)
        .await
        .map_err(internal)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(references)))
}

#[utoipa::path(post, operation_id="create_task_rule", path="/api/rules", request_body=CreateRule, responses(
    (status=201, body=TaskRule), (status=400, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn create(
    State(app): State<Application>,
    input: Result<Json<CreateRule>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(input) = input.map_err(|_| invalid())?;
    let mut rule = TaskRule {
        id: Uuid::new_v4().to_string(),
        version: 1,
        name: input.name,
        config: input.config,
    };
    validate(&app, &mut rule).await?;
    app.store
        .create_task_rule(&rule)
        .await
        .map_err(write_error)?;
    Ok((StatusCode::CREATED, Json(rule)))
}

#[utoipa::path(put, operation_id="update_task_rule", path="/api/rules/{id}", params(("id"=String, Path)), request_body=UpdateRule, responses(
    (status=200, body=SavedRule), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn update(
    State(app): State<Application>,
    Path(id): Path<String>,
    input: Result<Json<UpdateRule>, JsonRejection>,
) -> Result<Json<SavedRule>, ApiError> {
    let Json(input) = input.map_err(|_| invalid())?;
    let current = lookup(&app, &id).await?;
    if current.config.kind() != input.config.kind() {
        return Err(invalid());
    }
    if current.version != input.version {
        return Err(ApiError(StatusCode::CONFLICT, "rule_changed"));
    }
    let mut rule = TaskRule {
        id,
        version: input.version.checked_add(1).ok_or_else(invalid)?,
        name: input.name,
        config: input.config,
    };
    validate(&app, &mut rule).await?;
    let affected_runs = app
        .store
        .update_task_rule(&rule)
        .await
        .map_err(write_error)?;
    Ok(Json(SavedRule {
        rule,
        affected_runs,
    }))
}

#[utoipa::path(delete, operation_id="delete_task_rule", path="/api/rules/{id}", params(("id"=String, Path), RuleVersion), responses(
    (status=200, body=super::sources::RunImpact), (status=204), (status=400, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn delete(
    State(app): State<Application>,
    Path(id): Path<String>,
    query: Result<Query<RuleVersion>, QueryRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Query(query) = query.map_err(|_| invalid())?;
    let affected_runs = app
        .store
        .delete_task_rule(&id, query.version)
        .await
        .map_err(write_error)?;
    Ok(if affected_runs.is_empty() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Json(super::sources::RunImpact { affected_runs }).into_response()
    })
}
