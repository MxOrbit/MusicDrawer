use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::{ApiError, ErrorBody, internal, require_directory, rules};
use crate::{
    application::{Application, SourceChanged, root_key},
    domain::{
        jobs::{Job, JobKind},
        sources::{
            PlanResult, Schedule, Source, SourceConfig, StepMode, StepTask, validate_ignore,
        },
    },
};

pub(super) fn routes() -> Router<Application> {
    Router::new()
        .route("/sources", get(list).post(create))
        .route("/sources/preview", post(preview))
        .route("/sources/{id}", put(update).delete(delete))
        .route(
            "/sources/{id}/plans/{plan_id}/triggers/{trigger_id}/run",
            post(run),
        )
}

#[derive(Serialize, ToSchema)]
pub(super) struct SourceView {
    #[serde(flatten)]
    source: Source,
    latest_runs: Vec<PlanResult>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateSource {
    revision: i64,
    config: SourceConfig,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SavedSource {
    #[serde(flatten)]
    source: Source,
    affected_runs: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct RunImpact {
    pub affected_runs: Vec<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceRevision {
    revision: i64,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SchedulePreview {
    next_at: i64,
}

#[utoipa::path(get, path="/api/sources", responses((status=200, body=Vec<SourceView>)))]
pub(super) async fn list(
    State(app): State<Application>,
) -> Result<Json<Vec<SourceView>>, ApiError> {
    let Some(root) = current_root(&app).await? else {
        return Ok(Json(Vec::new()));
    };
    let mut views = Vec::new();
    for source in app.store.sources_for_root(&root).await.map_err(internal)? {
        let latest = app
            .store
            .latest_plan_run_ids(&source.id)
            .await
            .map_err(internal)?;
        let mut latest_runs = Vec::with_capacity(latest.len());
        for (plan_id, job_id) in latest {
            if let Some(job) = app.public_job_snapshot(&job_id).await.map_err(internal)? {
                latest_runs.push(PlanResult {
                    plan_id,
                    job_id,
                    run_status: job.run_status,
                    stages: job.stages,
                });
            }
        }
        views.push(SourceView {
            source,
            latest_runs,
        });
    }
    Ok(Json(views))
}

#[utoipa::path(post, operation_id="preview_schedule", path="/api/sources/preview", request_body=Schedule, responses(
    (status=200, body=SchedulePreview), (status=400, body=ErrorBody)))]
pub(super) async fn preview(
    input: Result<Json<Schedule>, JsonRejection>,
) -> Result<Json<SchedulePreview>, ApiError> {
    let Json(schedule) = input.map_err(|_| invalid_schedule())?;
    let next_at = schedule
        .next_after(jiff::Timestamp::now().as_millisecond())
        .map_err(|_| invalid_schedule())?;
    Ok(Json(SchedulePreview { next_at }))
}

#[utoipa::path(post, path="/api/sources", request_body=SourceConfig, responses(
    (status=201, body=Source), (status=400, body=ErrorBody), (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn create(
    State(app): State<Application>,
    input: Result<Json<SourceConfig>, JsonRejection>,
) -> Result<(StatusCode, Json<Source>), ApiError> {
    let Json(mut config) = input.map_err(|_| invalid())?;
    let root_key = current_root(&app)
        .await?
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "directory_unavailable"))?;
    app.normalize_directory_paths([&mut config.directory])
        .await
        .map_err(internal)?;
    require_directory(&app, &config.directory).await?;
    validate(&app, &mut config, None).await?;
    let mut source = Source {
        id: Uuid::new_v4().to_string(),
        config,
        revision: 1,
        root_key,
    };
    if !app
        .create_source(&mut source)
        .await
        .map_err(rules::write_error)?
    {
        return Err(ApiError(StatusCode::CONFLICT, "source_directory_in_use"));
    }
    app.sources_changed().await;
    Ok((StatusCode::CREATED, Json(source)))
}

#[utoipa::path(put, path="/api/sources/{id}", params(("id"=String, Path)), request_body=UpdateSource, responses(
    (status=200, body=SavedSource), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn update(
    State(app): State<Application>,
    Path(id): Path<String>,
    input: Result<Json<UpdateSource>, JsonRejection>,
) -> Result<Json<SavedSource>, ApiError> {
    let Json(UpdateSource {
        revision,
        mut config,
    }) = input.map_err(|_| invalid())?;
    let mut source = lookup(&app, &id, revision).await?;
    if config.directory != source.config.directory {
        return Err(ApiError(StatusCode::CONFLICT, "source_directory_locked"));
    }
    validate(&app, &mut config, Some(&source.config)).await?;
    source.config = config;
    let affected_runs = app
        .store
        .update_source(&source)
        .await
        .map_err(rules::write_error)?
        .ok_or_else(conflict)?;
    source.revision += 1;
    app.sources_changed().await;
    Ok(Json(SavedSource {
        source,
        affected_runs,
    }))
}

#[utoipa::path(delete, path="/api/sources/{id}", params(("id"=String, Path), SourceRevision), responses(
    (status=200, body=RunImpact), (status=404, body=ErrorBody), (status=409, body=ErrorBody)))]
pub(super) async fn delete(
    State(app): State<Application>,
    Path(id): Path<String>,
    Query(query): Query<SourceRevision>,
) -> Result<Json<RunImpact>, ApiError> {
    let source = lookup(&app, &id, query.revision).await?;
    let affected_runs = app
        .store
        .delete_source(&source)
        .await
        .map_err(internal)?
        .ok_or_else(conflict)?;
    app.sources_changed().await;
    Ok(Json(RunImpact { affected_runs }))
}

#[utoipa::path(post, path="/api/sources/{id}/plans/{plan_id}/triggers/{trigger_id}/run",
    params(("id"=String, Path), ("plan_id"=String, Path), ("trigger_id"=String, Path), SourceRevision),
    responses((status=202, body=Job), (status=400, body=ErrorBody), (status=404, body=ErrorBody),
    (status=409, body=ErrorBody), (status=503, body=ErrorBody)))]
pub(super) async fn run(
    State(app): State<Application>,
    Path((id, plan_id, trigger_id)): Path<(String, String, String)>,
    Query(query): Query<SourceRevision>,
) -> Result<(StatusCode, Json<Job>), ApiError> {
    let source = lookup(&app, &id, query.revision).await?;
    let plan = source
        .config
        .plans
        .iter()
        .find(|plan| plan.id == plan_id)
        .ok_or_else(not_found)?;
    let trigger = plan
        .triggers
        .iter()
        .find(|timer| timer.id == trigger_id && timer.schedule.is_some())
        .ok_or_else(not_found)?;
    require_directory(&app, &source.config.directory).await?;
    let run = app
        .submit_plan(&source, plan, trigger, None)
        .await
        .map_err(|error| {
            if error.is::<SourceChanged>() {
                conflict()
            } else {
                rules::write_error(error)
            }
        })?;
    Ok((StatusCode::ACCEPTED, Json(run)))
}

fn conflict() -> ApiError {
    ApiError(StatusCode::CONFLICT, "source_conflict")
}

fn not_found() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "source_not_found")
}

fn invalid() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_source")
}

fn invalid_schedule() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_schedule")
}

async fn current_root(app: &Application) -> Result<Option<String>, ApiError> {
    let root = app.root.clone();
    spawn_blocking(move || root_key(&root).ok())
        .await
        .map_err(internal)
}

async fn lookup(app: &Application, id: &str, revision: i64) -> Result<Source, ApiError> {
    let source = app
        .store
        .source(id)
        .await
        .map_err(internal)?
        .ok_or_else(not_found)?;
    if current_root(app).await?.as_deref() != Some(source.root_key.as_str()) {
        return Err(ApiError(StatusCode::CONFLICT, "music_root_changed"));
    }
    if source.revision != revision {
        return Err(conflict());
    }
    Ok(source)
}

fn unique_id<'a>(ids: &mut HashSet<&'a str>, id: &'a str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && ids.insert(id)
}

async fn validate(
    app: &Application,
    config: &mut SourceConfig,
    previous: Option<&SourceConfig>,
) -> Result<(), ApiError> {
    validate_ignore(&config.ignore).map_err(|_| invalid())?;
    let mut plan_ids = HashSet::new();
    for plan in &mut config.plans {
        plan.name = plan.name.trim().to_owned();
        if !unique_id(&mut plan_ids, &plan.id)
            || plan.name.is_empty()
            || plan.name.chars().count() > 128
            || plan.name.contains(char::is_control)
            || plan.steps.is_empty()
        {
            return Err(invalid());
        }
        let saved = previous.and_then(|old| old.plans.iter().find(|entry| entry.id == plan.id));
        let mut step_ids = HashSet::new();
        for step in &mut plan.steps {
            let kind = step.task.kind();
            if !unique_id(&mut step_ids, &step.id)
                || !step.mode.applicable(kind)
                || (step.include_target_extras
                    && step.mode != StepMode::Scan
                    && !plan
                        .triggers
                        .iter()
                        .any(|trigger| trigger.mode(step) == StepMode::Scan))
            {
                return Err(invalid());
            }
            if let Some(old) =
                saved.and_then(|plan| plan.steps.iter().find(|old| old.id == step.id))
            {
                if old.task.kind() != kind {
                    return Err(invalid());
                }
                if old.task == step.task {
                    continue;
                }
            }
            match &mut step.task {
                StepTask::Scan {} => {}
                StepTask::Inline { config: options } => {
                    rules::validate_config(app, options, &config.directory).await?;
                }
                StepTask::Rule { rule_id, task_kind } => {
                    let mut rule = app
                        .store
                        .task_rule(rule_id)
                        .await
                        .map_err(internal)?
                        .ok_or_else(invalid)?;
                    if rule.config.kind() != *task_kind {
                        return Err(invalid());
                    }
                    rules::validate_config(app, &mut rule.config, &config.directory).await?;
                }
            }
        }
        let mut trigger_ids = HashSet::new();
        for trigger in &plan.triggers {
            if !unique_id(&mut trigger_ids, &trigger.id) {
                return Err(invalid());
            }
            match (&trigger.schedule, trigger.event, &trigger.files) {
                (Some(schedule), None, None) => {
                    schedule.validate().map_err(|_| invalid_schedule())?
                }
                (None, Some(_), None) if trigger.overrides.is_empty() => continue,
                (None, None, Some(files)) => files.validate().map_err(|_| invalid())?,
                _ => return Err(invalid()),
            }
            let mut overridden = HashSet::new();
            for entry in &trigger.overrides {
                let step = plan
                    .steps
                    .iter()
                    .find(|step| step.id == entry.step_id)
                    .ok_or_else(invalid)?;
                let kind = step.task.kind();
                if !overridden.insert(&entry.step_id)
                    || !matches!(kind, JobKind::Tag | JobKind::ArchiveMusic)
                    || !entry.mode.applicable(kind)
                {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(())
}
