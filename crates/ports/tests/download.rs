#![cfg(feature = "testing")]

use std::{fs, path::Path};

use mk_ports::{
    conformance::{downloader_suite, SuiteError},
    fake::{FakeDownload, FakeDownloader},
    CancelToken, Downloader, PortError, Result,
};

fn scripts(base: &str) -> FakeDownloader {
    const BLOCK_LEN: usize = 2 * 1024 * 1024;
    let response = |supports_range, total| FakeDownload::Response {
        chunks: (*b"abc").map(|byte| Ok(vec![byte; BLOCK_LEN])).into(),
        supports_range,
        total,
    };
    let total = Some((3 * BLOCK_LEN) as u64);

    FakeDownloader::new(
        [
            ("complete", response(true, total)),
            ("unknown", response(true, None)),
            ("resume", response(true, total)),
            ("restart", response(false, total)),
            (
                "missing",
                FakeDownload::Error(PortError::ModelDownloadFailed),
            ),
            ("cancel", response(true, total)),
        ]
        .map(|(path, script)| (format!("{base}/{path}"), script)),
    )
}

#[test]
fn scripted_downloader_follows_the_contract() {
    downloader_suite(|url| Box::new(scripts(url))).unwrap();
}

struct AlwaysRestarts(FakeDownloader);

impl Downloader for AlwaysRestarts {
    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> Result<()> {
        match fs::remove_file(dest) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(PortError::Io(error.kind())),
        }
        self.0.download(url, dest, progress, cancel)
    }
}

#[test]
fn suite_rejects_restarting_when_the_server_supports_resume() {
    let result = downloader_suite(|url| Box::new(AlwaysRestarts(scripts(url))));

    assert_eq!(
        result,
        Err(SuiteError::Violation(
            "206 preserves the existing file prefix and appends the suffix",
        )),
    );
}

#[test]
fn scripted_transfer_failure_keeps_the_bytes_already_written() {
    let url = "https://models.invalid/model";
    let downloader = FakeDownloader::new([(
        url.to_owned(),
        FakeDownload::Response {
            chunks: vec![Ok(b"partial".to_vec()), Err(PortError::NetworkInterrupted)],
            supports_range: true,
            total: None,
        },
    )]);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("model");
    let mut progress = Vec::new();

    let result = downloader.download(
        url,
        &dest,
        &mut |written, total| progress.push((written, total)),
        &CancelToken::new(),
    );

    assert_eq!(result, Err(PortError::NetworkInterrupted));
    assert_eq!(fs::read(dest).unwrap(), b"partial");
    assert_eq!(progress, [(7, None)]);
}

#[test]
fn cancellation_from_the_last_progress_callback_preserves_the_file() {
    let url = "https://models.invalid/model";
    let downloader = FakeDownloader::new([(
        url.to_owned(),
        FakeDownload::Response {
            chunks: vec![Ok(b"model".to_vec())],
            supports_range: true,
            total: Some(5),
        },
    )]);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("model");
    let cancel = CancelToken::new();

    let result = downloader.download(url, &dest, &mut |_, _| cancel.cancel(), &cancel);

    assert_eq!(result, Err(PortError::Cancelled));
    assert_eq!(fs::read(dest).unwrap(), b"model");
}
