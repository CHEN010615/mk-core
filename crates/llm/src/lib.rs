//! HTTP implementations of the synchronous network ports.
//!
//! Call these ports on blocking threads. The composition root owns a shared multi-thread
//! Tokio runtime with I/O and timers enabled and drops its final owner outside async code.
//! On Android, initialize rustls-platform-verifier in the App's JNI startup path
//! before the first request. The verifier uses process-wide state in the core library.

use std::{error::Error, future::Future, io, net::IpAddr, time::Duration};

use mk_ports::{CancelToken, PortError, Result};
use reqwest::{Client, ClientBuilder, Url};

mod chat;
mod download;

pub use chat::HttpChatClient;
pub use download::HttpDownloader;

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
