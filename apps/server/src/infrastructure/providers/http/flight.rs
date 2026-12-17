use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use reqwest::{StatusCode, Url};
use tokio::sync::{MutexGuard, watch};

use super::{
    CatalogAccessError, HttpAdmission, MAX_SHORT_RETRY, ProviderRequestError, Service, cache,
};

#[derive(Default)]
pub(super) struct Flights(Mutex<HashMap<blake3::Hash, Weak<Flight>>>);

impl Flights {
    pub(super) fn join(
        self: &Arc<Self>,
        url: &Url,
        limit: usize,
        service: Service<'_>,
        form: Option<&str>,
    ) -> (Arc<Flight>, bool) {
        let provider = service.provider();
        let mut digest = blake3::Hasher::new();
        digest.update(&[provider as u8, u8::from(form.is_some())]);
        digest.update(&limit.to_le_bytes());
        let auth = match service {
            Service::Discogs(header) => header.as_bytes(),
            _ => &[],
        };
        for field in [
            url.as_str().as_bytes(),
            auth,
            form.unwrap_or_default().as_bytes(),
        ] {
            digest.update(&field.len().to_le_bytes());
            digest.update(field);
        }
        let key = digest.finalize();
        let mut flights = self.0.lock().unwrap();
        if let Some(flight) = flights.get(&key).and_then(Weak::upgrade) {
            let joined_503_retry = *flight.legacy_503.borrow();
            drop(flights);
            cache::shared_request(provider);
            return (flight, joined_503_retry);
        }
        let flight = Arc::new(Flight {
            key,
            registry: self.clone(),
            retries: AtomicUsize::new(0),
            legacy_503: watch::Sender::new(false),
            driver: tokio::sync::Mutex::new(Driver {
                url: url.clone(),
                origin: url.origin(),
                public_cover_art: service == Service::CoverArt
                    && url.as_str().starts_with("https://coverartarchive.org/"),
                hops: 0,
                retry_available: service == Service::MusicBrainz,
                last_retry: None,
                pending: None,
                result: None,
            }),
        });
        flights.insert(key, Arc::downgrade(&flight));
        (flight, false)
    }
}

pub(super) struct Flight {
    key: blake3::Hash,
    registry: Arc<Flights>,
    retries: AtomicUsize,
    legacy_503: watch::Sender<bool>,
    driver: tokio::sync::Mutex<Driver>,
}

pub(super) struct Driver {
    pub url: Url,
    pub origin: url::Origin,
    pub public_cover_art: bool,
    pub hops: usize,
    pub retry_available: bool,
    last_retry: Option<Retry>,
    pub pending: Option<BoxFuture<'static, Result<Exchange>>>,
    pub result: Option<Completion>,
}

pub(super) enum Exchange {
    Done(Option<Vec<u8>>),
    Redirect(Url),
    Retry(Retry),
}

#[derive(Clone, Copy)]
pub(super) enum Retry {
    Temporary(StatusCode),
    Cooldown(Duration),
}

pub(super) enum Completion {
    Done(Option<Vec<u8>>),
    Limited,
    Failed {
        error: Arc<dyn std::error::Error + Send + Sync>,
        request_error: Option<ProviderRequestError>,
    },
}

impl Completion {
    pub(super) fn read(&self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Done(body) => Ok(body.clone()),
            Self::Limited => Err(CatalogAccessError::RateLimited)
                .context("provider returned HTTP 429 Too Many Requests"),
            Self::Failed {
                error,
                request_error,
            } => {
                let error = anyhow::Error::new(error.clone());
                // The shared error's trait object hides the original anyhow downcasts.
                Err(match request_error {
                    Some(kind) => error.context(*kind),
                    None => error,
                })
            }
        }
    }
}

impl Flight {
    pub(super) async fn lock(
        &self,
        admission: &mut HttpAdmission,
        file_retries: bool,
    ) -> Result<MutexGuard<'_, Driver>> {
        let driver = match self.driver.try_lock() {
            Ok(driver) => Some(driver),
            Err(_) if file_retries => {
                // A Tag caller can share the first wire attempt and receive its
                // 503 while a different caller drives the legacy short retry.
                let mut retry = self.legacy_503.subscribe();
                admission
                    .wait(async {
                        tokio::select! {
                            _ = retry.wait_for(|failed| *failed) => None,
                            driver = self.driver.lock() => Some(driver),
                        }
                    })
                    .await
            }
            Err(_) => Some(admission.wait(self.driver.lock()).await),
        };
        driver
            .filter(|_| !file_retries || !*self.legacy_503.borrow())
            .ok_or_else(|| ProviderRequestError::Upstream(StatusCode::SERVICE_UNAVAILABLE).into())
    }

    pub(super) fn retries(&self) -> usize {
        self.retries.load(Ordering::Relaxed)
    }

    pub(super) fn retry(&self, driver: &mut Driver, retry: Retry) {
        if let Retry::Temporary(status) = retry {
            driver.retry_available = false;
            if status == StatusCode::SERVICE_UNAVAILABLE {
                self.legacy_503.send_replace(true);
            }
        }
        driver.last_retry = Some(retry);
        self.retries.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn manual_retry(
        &self,
        driver: &Driver,
        joined: usize,
        service: Service<'_>,
    ) -> Result<bool> {
        let attempts = self.retries() - joined;
        if attempts == 0 {
            return Ok(false);
        }
        let available = service == Service::MusicBrainz && attempts == 1;
        match driver.last_retry.unwrap() {
            Retry::Cooldown(delay) if available && delay <= MAX_SHORT_RETRY => Ok(true),
            Retry::Temporary(_) if available => Ok(true),
            Retry::Temporary(StatusCode::SERVICE_UNAVAILABLE) => {
                Err(ProviderRequestError::Upstream(StatusCode::SERVICE_UNAVAILABLE).into())
            }
            _ => Err(CatalogAccessError::RateLimited)
                .context("provider returned HTTP 429 Too Many Requests"),
        }
    }

    fn unregister(&self) {
        let mut flights = self.registry.0.lock().unwrap();
        if flights
            .get(&self.key)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
        {
            flights.remove(&self.key);
        }
    }

    pub(super) fn finish(
        self: &Arc<Self>,
        driver: &mut Driver,
        result: Result<Option<Vec<u8>>>,
    ) -> Result<Option<Vec<u8>>> {
        self.unregister();
        if Arc::strong_count(self) == 1 {
            return result;
        }
        let completion = match result {
            Ok(body) => Completion::Done(body),
            Err(error) if error.is::<CatalogAccessError>() => Completion::Limited,
            Err(error) => Completion::Failed {
                request_error: error.downcast_ref::<ProviderRequestError>().copied(),
                error: Arc::from(error.into_boxed_dyn_error()),
            },
        };
        driver.result.insert(completion).read()
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.unregister();
    }
}
