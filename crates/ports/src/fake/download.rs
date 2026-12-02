use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use crate::{CancelToken, Downloader, PortError, Result};

use super::check;

/// The scripted response for one model URL.
pub enum FakeDownload {
    /// Fail before opening the destination.
    Error(PortError),
    Response {
        /// Pieces of the response body in order, including an optional transfer error.
        chunks: Vec<Result<Vec<u8>>>,
        /// Serve only the remaining bytes when a partial destination already exists.
        supports_range: bool,
        /// Full model length, including any bytes present before the request.
        total: Option<u64>,
    },
}

/// Replays responses by URL and writes real destination files without opening sockets.
pub struct FakeDownloader {
    scripts: HashMap<String, FakeDownload>,
}

impl FakeDownloader {
    pub fn new(scripts: impl IntoIterator<Item = (String, FakeDownload)>) -> Self {
        Self {
            scripts: scripts.into_iter().collect(),
        }
    }
}

impl Downloader for FakeDownloader {
    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> Result<()> {
        check(cancel)?;
        let script = self
            .scripts
            .get(url)
            .ok_or(PortError::ModelDownloadFailed)?;
        let (chunks, supports_range, total) = match script {
            FakeDownload::Error(error) => return Err(error.clone()),
            FakeDownload::Response {
                chunks,
                supports_range,
                total,
            } => (chunks, *supports_range, *total),
        };

        let offset = if supports_range {
            match fs::metadata(dest) {
                Ok(metadata) => metadata.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => return Err(file_error(error)),
            }
        } else {
            0
        };
        if total.is_some_and(|len| offset > len) {
            return Err(PortError::ModelDownloadFailed);
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(offset > 0)
            .write(true)
            .truncate(offset == 0)
            .open(dest)
            .map_err(file_error)?;
        let mut written = offset;
        let mut skip = offset;
        for chunk in chunks {
            check(cancel)?;
            let chunk = chunk.as_ref().map_err(Clone::clone)?;
            if skip >= chunk.len() as u64 {
                skip -= chunk.len() as u64;
                continue;
            }
            let remaining = &chunk[skip as usize..];
            skip = 0;
            file.write_all(remaining).map_err(file_error)?;
            written += remaining.len() as u64;
            progress(written, total);
        }
        if skip != 0 {
            return Err(PortError::ModelDownloadFailed);
        }
        file.flush().map_err(file_error)?;
        check(cancel)
    }
}

fn file_error(error: io::Error) -> PortError {
    match error.kind() {
        io::ErrorKind::StorageFull => PortError::StorageFull,
        kind => PortError::Io(kind),
    }
}
