//! HTTP implementations of the synchronous network ports.
//!
//! Call these ports on blocking threads. The composition root owns a shared multi-thread
//! Tokio runtime with I/O and timers enabled and drops its final owner outside async code.
//! On Android, call `initialize_android_tls` from the App's JNI startup path
//! with its application context before sending HTTPS requests.

use std::{
    error::Error,
    future::Future,
    io,
    net::IpAddr,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use mk_ports::{CancelToken, PortError, Result};
use reqwest::{Client, ClientBuilder, Url};

mod chat;
mod download;

pub use chat::HttpChatClient;
pub use download::HttpDownloader;

static TLS_READINESS: TlsReadiness = TlsReadiness(AtomicBool::new(!cfg!(target_os = "android")));

/// Initialize the Android platform certificate verifier for this process.
/// Pass an Android `applicationContext` as the JNI object.
#[cfg(target_os = "android")] // Platform exception: B3-review-2026-12-03.md, B3d.
pub fn initialize_android_tls<'local>(
    env: &mut jni::Env<'local>,
    context: jni::objects::JObject<'local>,
) -> std::result::Result<(), jni::errors::Error> {
    rustls_platform_verifier::android::init_with_env(env, context)?;
    TLS_READINESS.0.store(true, Ordering::Release);
    Ok(())
}

struct TlsReadiness(AtomicBool);

impl TlsReadiness {
    fn check(&self, url: &Url) -> Result<()> {
        // Android's verifier panics if certificate validation starts before JNI initialization.
        if url.scheme() == "https" && !self.0.load(Ordering::Acquire) {
            return Err(PortError::TlsError);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum OutboundPolicy {
    Chat,
    ModelDownload,
}

impl OutboundPolicy {
    fn decide(self, url: &Url) -> bool {
        if !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        match (url.scheme(), url.host_str()) {
            ("https", Some(_)) | ("http", Some("localhost")) => true,
            ("http", Some(host)) => {
                host.trim_matches(['[', ']'])
                    .parse::<IpAddr>()
                    .is_ok_and(|address| {
                        address.is_loopback()
                            || matches!(self, Self::Chat)
                                && match address {
                                    IpAddr::V4(address) => address.is_private(),
                                    IpAddr::V6(address) => address.is_unique_local(),
                                }
                    })
            }
            _ => false,
        }
    }
}

fn client_builder(timeout: Duration) -> ClientBuilder {
    Client::builder()
        .http1_only()
        .tls_backend_rustls()
        .retry(reqwest::retry::never())
        // Keep process proxies from intercepting local or LAN debug requests.
        .no_proxy()
        .connect_timeout(timeout)
        .read_timeout(timeout)
}

fn check_cancel(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(PortError::Cancelled);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Phase {
    Request,
    Body,
}

async fn transfer<T>(
    cancel: &CancelToken,
    phase: Phase,
    operation: impl Future<Output = reqwest::Result<T>>,
) -> Result<T> {
    check_cancel(cancel)?;
    tokio::select! {
        biased;
        error = async {
            let mut checks = tokio::time::interval(Duration::from_millis(20));
            loop {
                checks.tick().await;
                if cancel.is_cancelled() {
                    break PortError::Cancelled;
                }
            }
        } => Err(error),
        result = operation => {
            check_cancel(cancel)?;
            result.map_err(|error| transport_error(error, phase))
        },
    }
}

// TLS certificate failures also count as connect failures in reqwest.
// Timeout → NetworkTimeout, certificate → TlsError, malformed request → InvalidArgument,
// rejected redirect → ModelDownloadFailed, other send/body failures → unavailable/interrupted.
fn transport_error(error: reqwest::Error, phase: Phase) -> PortError {
    if error.is_timeout() {
        PortError::NetworkTimeout
    } else if certificate_error(&error) {
        PortError::TlsError
    } else if error.is_builder() {
        PortError::InvalidArgument
    } else if error.is_redirect() {
        PortError::ModelDownloadFailed
    } else {
        match phase {
            Phase::Request => PortError::NetworkUnavailable,
            Phase::Body => PortError::NetworkInterrupted,
        }
    }
}

fn certificate_error(error: &(dyn Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if matches!(
            error.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented)
        ) {
            return true;
        }
        // io::Error::source can skip a custom payload that has no source of its own.
        cause = match error.downcast_ref::<io::Error>() {
            Some(error) => error.get_ref().map(|inner| inner as &(dyn Error + 'static)),
            None => error.source(),
        };
    }
    false
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reqwest::dns::{Name, Resolve, Resolving};

    use super::*;

    #[test]
    fn https_requires_tls_initialization_while_plain_http_can_connect() {
        let readiness = TlsReadiness(AtomicBool::new(false));
        let https = Url::parse("https://localhost").unwrap();
        let http = Url::parse("http://localhost").unwrap();

        assert_eq!(readiness.check(&https), Err(PortError::TlsError));
        assert_eq!(readiness.check(&http), Ok(()));
        readiness.0.store(true, Ordering::Release);
        assert_eq!(readiness.check(&https), Ok(()));
    }

    #[tokio::test]
    async fn dns_resolution_failure_is_network_unavailable() {
        struct FailingResolver;

        impl Resolve for FailingResolver {
            fn resolve(&self, _: Name) -> Resolving {
                Box::pin(async {
                    Err(io::Error::new(io::ErrorKind::NotFound, "fixture DNS failure").into())
                })
            }
        }

        let client = client_builder(Duration::from_secs(1))
            .dns_resolver(Arc::new(FailingResolver))
            .build()
            .unwrap();
        assert!(matches!(
            transfer(
                &CancelToken::new(),
                Phase::Request,
                client.get("https://fixture.invalid").send()
            )
            .await,
            Err(PortError::NetworkUnavailable)
        ));
    }
}
