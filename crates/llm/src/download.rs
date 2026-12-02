use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};

use mk_ports::{CancelToken, Downloader, PortError, Result};
use reqwest::{header, redirect::Policy, Client, ClientBuilder, Response, StatusCode, Url};
use tokio::runtime::Runtime;

use crate::{check_cancel, client_builder, transfer, OutboundPolicy, Phase, TLS_READINESS};

/// Resumable HTTP downloads using the composition root's network runtime.
pub struct HttpDownloader {
    client: Client,
    runtime: Arc<Runtime>,
}

impl HttpDownloader {
    pub fn new(runtime: Arc<Runtime>, timeout: Duration) -> Result<Self> {
        let client = download_client_builder(timeout)
            .build()
            .map_err(|_| PortError::Internal)?;
        Ok(Self { runtime, client })
    }
}

fn download_client_builder(timeout: Duration) -> ClientBuilder {
    client_builder(timeout)
        .redirect(Policy::custom(|attempt| {
            let previous = attempt.previous();
            let origin = previous.last().expect("redirect has a source URL");
            if previous.len() <= 10
                && origin.scheme() == "https"
                && attempt.url().scheme() == "https"
                && OutboundPolicy::ModelDownload.decide(attempt.url())
            {
                attempt.follow()
            } else {
                attempt.error("model download redirect rejected")
            }
        }))
        .referer(false)
}

impl Downloader for HttpDownloader {
    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> Result<()> {
        check_cancel(cancel)?;
        let url = Url::parse(url).map_err(|_| PortError::InvalidArgument)?;
        if !OutboundPolicy::ModelDownload.decide(&url) {
            return Err(PortError::ModelDownloadFailed);
        }
        TLS_READINESS.check(&url)?;
        let offset = match fs::metadata(dest) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(file_error(error)),
        };
        let mut get = self.client.get(url);
        if offset > 0 {
            get = get.header(header::RANGE, format!("bytes={offset}-"));
        }
        let mut response = self
            .runtime
            .block_on(async { transfer(cancel, Phase::Request, get.send()).await })?;
        let (mut written, total, expected_end) = match response.status() {
            StatusCode::OK => (0, response.content_length(), response.content_length()),
            StatusCode::PARTIAL_CONTENT => {
                let (total, end) = content_range(&response, offset)?;
                (offset, total, Some(end))
            }
            _ => return Err(PortError::ModelDownloadFailed),
        };
        check_cancel(cancel)?;

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(written > 0)
            .truncate(written == 0)
            .open(dest)
            .map_err(file_error)?;
        let mut reported = written;
        const PROGRESS_BYTES: u64 = 1024 * 1024;
        loop {
            check_cancel(cancel)?;
            let chunk = self
                .runtime
                .block_on(transfer(cancel, Phase::Body, response.chunk()))?;
            let Some(chunk) = chunk else { break };
            check_cancel(cancel)?;
            let next = written + chunk.len() as u64;
            if expected_end.is_some_and(|end| next > end) {
                return Err(PortError::ModelDownloadFailed);
            }
            file.write_all(&chunk).map_err(file_error)?;
            written = next;
            if written - reported >= PROGRESS_BYTES {
                progress(written, total);
                reported = written;
            }
        }
        if expected_end.is_some_and(|end| written != end) {
            return Err(PortError::NetworkInterrupted);
        }
        file.flush().map_err(file_error)?;
        if written != reported {
            progress(written, total);
        }
        check_cancel(cancel)
    }
}

// Validate the range and declared length before modifying the partial file.
fn content_range(response: &Response, offset: u64) -> Result<(Option<u64>, u64)> {
    let invalid = PortError::ModelDownloadFailed;
    let range = response
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("bytes "))
        .ok_or_else(|| invalid.clone())?;
    let (span, total) = range.split_once('/').ok_or_else(|| invalid.clone())?;
    let (start, end) = span.split_once('-').ok_or_else(|| invalid.clone())?;
    let start: u64 = start.parse().map_err(|_| invalid.clone())?;
    let end = end
        .parse::<u64>()
        .ok()
        .and_then(|last| last.checked_add(1))
        .ok_or_else(|| invalid.clone())?;
    let total = match total {
        "*" => None,
        total => Some(total.parse().map_err(|_| invalid.clone())?),
    };
    if start != offset
        || end <= start
        || total.is_some_and(|total| total != end)
        || response
            .content_length()
            .is_some_and(|length| length != end - start)
    {
        return Err(invalid);
    }
    Ok((total, end))
}

// ENOSPC is actionable independently of other filesystem failures.
fn file_error(error: io::Error) -> PortError {
    match error.kind() {
        io::ErrorKind::StorageFull => PortError::StorageFull,
        kind => PortError::Io(kind),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        thread,
        time::Instant,
    };

    use rustls::pki_types::PrivatePkcs8KeyDer;

    use super::*;

    #[test]
    fn https_download_follows_bounded_redirects_and_never_downgrades() {
        let peer = TcpListener::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        let address = peer.local_addr().unwrap();
        let url = format!("https://{address}");
        let artifact_url = format!("https://localhost:{}/artifact", address.port());
        let cleartext = TcpListener::bind("127.0.0.1:0").unwrap();
        cleartext.set_nonblocking(true).unwrap();
        let unsafe_url = format!("http://{}", cleartext.local_addr().unwrap());
        let timeout = Duration::from_secs(3);
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()])
                .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
        let server = thread::spawn(move || {
            let config = Arc::new(config);
            for sequence in 0..14 {
                let deadline = Instant::now() + timeout;
                let socket = loop {
                    match peer.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "expected request {sequence}");
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => panic!("could not accept TLS fixture connection: {error}"),
                    }
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(timeout)).unwrap();
                let mut connection = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(config.clone()).unwrap(),
                    socket,
                );
                let mut reader = BufReader::new(&mut connection);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                assert!(!headers.contains("authorization:"));
                assert!(!headers.contains("x-api-key:"));
                assert!(!headers.contains("referer:"));
                let (status, extra, body) = match sequence {
                    0 => {
                        assert!(headers.starts_with("GET /start "));
                        ("302 Found", format!("Location: {artifact_url}\r\n"), "")
                    }
                    1 => {
                        assert!(headers.starts_with("GET /artifact "));
                        assert!(headers.contains("\r\nhost: localhost:"));
                        assert!(headers.contains("\r\nrange: bytes=3-\r\n"));
                        (
                            "206 Partial Content",
                            "Content-Range: bytes 3-5/6\r\n".into(),
                            "fix",
                        )
                    }
                    2 => ("302 Found", format!("Location: {unsafe_url}\r\n"), ""),
                    _ => {
                        assert!(headers.starts_with("GET /loop "));
                        ("302 Found", "Location: /loop\r\n".into(), "")
                    }
                };
                write!(connection, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}", body.len()).unwrap();
                connection.conn.send_close_notify();
                connection.flush().unwrap();
            }
        });

        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap(),
        );
        let downloader = HttpDownloader {
            client: download_client_builder(timeout)
                .resolve("localhost", address)
                .tls_certs_only([reqwest::Certificate::from_der(cert.der()).unwrap()])
                .build()
                .unwrap(),
            runtime,
        };
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model");
        fs::write(&dest, b"pre").unwrap();
        let cancel = CancelToken::new();
        let mut progress = Vec::new();
        let mut download = |path| {
            downloader.download(
                &format!("{url}/{path}"),
                &dest,
                &mut |written, total| progress.push((written, total)),
                &cancel,
            )
        };
        assert_eq!(download("start"), Ok(()));
        assert_eq!(download("downgrade"), Err(PortError::ModelDownloadFailed));
        assert_eq!(download("loop"), Err(PortError::ModelDownloadFailed));
        assert_eq!(progress, vec![(6, Some(6))]);
        assert_eq!(fs::read(dest).unwrap(), b"prefix");
        assert_eq!(
            cleartext.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        server.join().unwrap();
    }
}
