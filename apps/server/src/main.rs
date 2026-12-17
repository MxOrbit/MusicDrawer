use anyhow::{Context, Result};
use musicdrawer::{
    application::Application,
    http,
    infrastructure::{
        providers::{
            DEFAULT_ACOUSTID, DEFAULT_COVER_ART, DEFAULT_DISCOGS, DEFAULT_KUGOU, DEFAULT_KUWO,
            DEFAULT_LRCLIB, DEFAULT_MIGU, DEFAULT_MUSICBRAINZ, DEFAULT_QQMUSIC, NETEASE, Providers,
        },
        storage::Store,
    },
};
use std::{env, future::IntoFuture, path::PathBuf, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    time::timeout,
};
use tracing_subscriber::EnvFilter;

#[cfg(all(target_os = "linux", target_env = "gnu", target_has_atomic = "64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

// Leave time for process exit within Kubernetes' 30-second default grace period.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(25);

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    // The process deadline also covers blocking filesystem calls that have
    // not returned. Their saved publication intents are verified at startup.
    runtime.shutdown_background();
    result
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "musicdrawer=info".into()),
        )
        .init();
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let stop = async {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    tokio::pin!(stop);
    let (app, listener, assets) = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        initialized = initialize() => initialized?,
    };

    let stop_http = app.clone();
    let server = axum::serve(listener, http::router(app.clone(), assets))
        .with_graceful_shutdown(async move { stop_http.stopping().await })
        .into_future();
    tokio::pin!(server);
    let result = tokio::select! {
        biased;
        _ = &mut stop => None,
        result = &mut server => Some(result),
    };
    tracing::info!("stopping MusicDrawer");
    let finish_http = async {
        match result {
            Some(result) => result,
            None => server.await,
        }
    };
    match timeout(SHUTDOWN_GRACE, async {
        let ((), result) = tokio::join!(app.shutdown(), finish_http);
        result
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => tracing::warn!("shutdown deadline reached with work awaiting recovery"),
    }
    Ok(())
}

async fn initialize() -> Result<(Application, TcpListener, PathBuf)> {
    let root = PathBuf::from(
        env::var_os("MUSIC_ROOT").context("Set MUSIC_ROOT to the mounted music directory")?,
    )
    .canonicalize()
    .context("opening MUSIC_ROOT")?;
    anyhow::ensure!(root.is_dir(), "MUSIC_ROOT must be a directory");
    let retention_days =
        history_retention_days(&service_origin("JOB_HISTORY_RETENTION_DAYS", "30")?)?;
    let cache_ttl_days = source_cache_ttl_days(
        &service_origin("SOURCE_CACHE_TTL_DAYS", "30")?,
        jiff::Timestamp::now().as_second(),
    )?;
    let busy_minutes = service_origin("FILE_BUSY_TIMEOUT_MINUTES", "30")?
        .parse::<u64>()
        .context("FILE_BUSY_TIMEOUT_MINUTES must be a non-negative integer")?;
    let busy_timeout = Duration::from_secs(
        busy_minutes
            .checked_mul(60)
            .context("FILE_BUSY_TIMEOUT_MINUTES is too large")?,
    );
    let cleanup_grace_ms = service_origin("CLEANUP_GRACE_HOURS", "24")?
        .parse::<i64>()
        .ok()
        .filter(|hours| *hours >= 0)
        .and_then(|hours| hours.checked_mul(3_600_000))
        .context("CLEANUP_GRACE_HOURS must be a supported non-negative integer")?;
    let address = env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".into());
    let listener = TcpListener::bind(&address).await?;
    let url = env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://musicdrawer.db".into());
    let store = Store::connect(&url).await?;
    let mut providers = Providers::with_endpoints(
        &env::var("MUSICBRAINZ_BASE_URL").unwrap_or_else(|_| DEFAULT_MUSICBRAINZ.into()),
        &env::var("COVER_ART_BASE_URL").unwrap_or_else(|_| DEFAULT_COVER_ART.into()),
        &env::var("LRCLIB_BASE_URL").unwrap_or_else(|_| DEFAULT_LRCLIB.into()),
    )?
    .with_cache_ttl_days(cache_ttl_days)
    .with_qqmusic(&service_origin("QQMUSIC_BASE_URL", DEFAULT_QQMUSIC)?)?
    .with_netease(&service_origin("NETEASE_BASE_URL", NETEASE)?)?
    .with_kugou(&service_origin("KUGOU_BASE_URL", DEFAULT_KUGOU)?)?
    .with_migu(&service_origin("MIGU_BASE_URL", DEFAULT_MIGU)?)?
    .with_kuwo(&service_origin("KUWO_BASE_URL", DEFAULT_KUWO)?)?;
    if let Some(token) = optional_credential("DISCOGS_TOKEN")? {
        providers =
            providers.with_discogs(&service_origin("DISCOGS_BASE_URL", DEFAULT_DISCOGS)?, token)?;
    }
    match (
        optional_credential("ACOUSTID_API_KEY")?,
        optional_credential("ACOUSTID_USER_KEY")?,
    ) {
        (Some(client_key), Some(user_key)) => {
            providers = providers.with_acoustid(
                &service_origin("ACOUSTID_BASE_URL", DEFAULT_ACOUSTID)?,
                client_key,
                user_key,
            )?;
        }
        (None, None) => {}
        _ => tracing::warn!(
            "AcoustID disabled because both ACOUSTID_API_KEY and ACOUSTID_USER_KEY are required"
        ),
    }
    let app =
        Application::start_with_timeouts(root, store, providers, busy_timeout, cleanup_grace_ms);
    app.spawn_history_cleanup(retention_days);
    let assets = env::var_os("STATIC_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "apps/web/dist".into());
    let allocator = if cfg!(all(
        target_os = "linux",
        target_env = "gnu",
        target_has_atomic = "64"
    )) {
        "jemalloc"
    } else {
        "system"
    };
    tracing::info!(address = %listener.local_addr()?, allocator, "serving MusicDrawer");
    Ok((app, listener, assets))
}

fn history_retention_days(value: &str) -> Result<u64> {
    let days = value
        .parse::<u64>()
        .context("JOB_HISTORY_RETENTION_DAYS must be a positive integer")?;
    anyhow::ensure!(
        days > 0,
        "JOB_HISTORY_RETENTION_DAYS must be a positive integer"
    );
    Ok(days)
}

fn source_cache_ttl_days(value: &str, now: i64) -> Result<u64> {
    let days = value
        .parse::<u64>()
        .context("SOURCE_CACHE_TTL_DAYS must be a non-negative integer")?;
    i64::try_from(days)
        .ok()
        .and_then(|days| days.checked_mul(86_400))
        .and_then(|seconds| now.checked_add(seconds))
        .context("SOURCE_CACHE_TTL_DAYS exceeds the supported timestamp range")?;
    Ok(days)
}

fn optional_credential(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => anyhow::bail!("{name} must be valid UTF-8"),
    }
}

fn service_origin(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(default.into()),
        Err(env::VarError::NotUnicode(_)) => anyhow::bail!("{name} must be valid UTF-8"),
    }
}

#[cfg(test)]
mod tests {
    use super::source_cache_ttl_days;

    #[test]
    fn source_cache_ttl_accepts_zero_and_positive_days() {
        let now = 1_800_000_000;
        assert_eq!(source_cache_ttl_days("0", now).unwrap(), 0);
        assert_eq!(source_cache_ttl_days("30", now).unwrap(), 30);
        for value in ["", "-1", "1.5", "invalid", "18446744073709551616"] {
            let error = source_cache_ttl_days(value, now).unwrap_err();
            assert_eq!(
                error.to_string(),
                "SOURCE_CACHE_TTL_DAYS must be a non-negative integer"
            );
        }
        let max_days = ((i64::MAX - now) / 86_400) as u64;
        assert_eq!(
            source_cache_ttl_days(&max_days.to_string(), now).unwrap(),
            max_days
        );
        for days in [max_days + 1, i64::MAX as u64, u64::MAX] {
            let error = source_cache_ttl_days(&days.to_string(), now).unwrap_err();
            assert_eq!(
                error.to_string(),
                "SOURCE_CACHE_TTL_DAYS exceeds the supported timestamp range"
            );
        }
    }
}
