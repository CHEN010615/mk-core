use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};

use mkcore::*;
use serde::Deserialize;
use tokio::sync::Notify;

use super::{HarnessResult, TIMEOUT};

#[derive(Clone, Copy, Deserialize)]
enum CallbackFailure {
    NotFound,
    PermissionDenied,
    NotDownloaded,
    Unavailable,
    Io,
    Unexpected,
}

impl CallbackFailure {
    fn error(self) -> AdapterError {
        match self {
            Self::NotFound => AdapterError::NotFound,
            Self::PermissionDenied => AdapterError::PermissionDenied,
            Self::NotDownloaded => AdapterError::NotDownloaded,
            Self::Unavailable => AdapterError::Unavailable,
            Self::Io => AdapterError::Io {
                detail: "contract-private-adapter-message".into(),
            },
            Self::Unexpected => AdapterError::Unexpected {
                detail: "contract-private-adapter-message".into(),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSpec {
    name: String,
    content: Option<String>,
    pdf: Option<String>,
    read_error: Option<CallbackFailure>,
    fail_after: Option<usize>,
    #[serde(default)]
    block_read: bool,
    token: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderSpec {
    name: String,
    entries: HashMap<String, String>,
    token: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AdapterSettings {
    #[serde(default)]
    files: HashMap<String, FileSpec>,
    #[serde(default)]
    folders: HashMap<String, FolderSpec>,
    secret_error: Option<CallbackFailure>,
    pub data_dir_name: Option<String>,
}

#[derive(Default)]
struct ReadGate {
    entered: Notify,
    released: Mutex<bool>,
    ready: Condvar,
}

impl ReadGate {
    fn block(&self) {
        self.entered.notify_one();
        let released = self.released.lock().unwrap();
        let (_released, result) = self
            .ready
            .wait_timeout_while(released, TIMEOUT, |released| !*released)
            .unwrap();
        assert!(
            !result.timed_out(),
            "test did not release the file callback"
        );
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.ready.notify_all();
    }
}

struct FileFixture {
    name: String,
    data: Vec<u8>,
    failure: Option<(usize, CallbackFailure)>,
    gate: Option<ReadGate>,
    token: Option<String>,
}

struct File {
    fixture: Arc<FileFixture>,
    offset: Mutex<usize>,
}

impl FileFixture {
    fn open(self: &Arc<Self>) -> Arc<dyn FileSource> {
        Arc::new(File {
            fixture: self.clone(),
            offset: Mutex::new(0),
        })
    }
}

impl FileSource for File {
    fn name(&self) -> String {
        self.fixture.name.clone()
    }

    fn size(&self) -> Option<i64> {
        Some(self.fixture.data.len().try_into().unwrap())
    }

    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        let mut offset = self.offset.lock().unwrap();
        if *offset == 0 {
            if let Some(gate) = &self.fixture.gate {
                gate.block();
            }
        }
        let end = if let Some((stop, failure)) = self.fixture.failure {
            if *offset == stop {
                return Err(failure.error());
            }
            stop
        } else {
            self.fixture.data.len()
        };
        let next = end.min(*offset + usize::try_from(max_len).expect("positive read size"));
        let data = self.fixture.data[*offset..next].to_vec();
        *offset = next;
        Ok(data)
    }

    fn persistent_token(&self) -> Option<String> {
        self.fixture.token.clone()
    }

    fn finish(&self) {}
}

struct Folder {
    name: String,
    entries: Vec<(String, Arc<FileFixture>)>,
    token: Option<String>,
}

impl FolderSource for Folder {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn list_entries(&self) -> Result<Vec<FolderEntry>, AdapterError> {
        Ok(self
            .entries
            .iter()
            .map(|(path, fixture)| FolderEntry {
                relative_path: path.clone(),
                size: Some(fixture.data.len().try_into().unwrap()),
            })
            .collect())
    }

    fn open_file(&self, relative_path: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        self.entries
            .iter()
            .find(|(path, _)| *path == relative_path)
            .map(|(_, fixture)| fixture.open())
            .ok_or(AdapterError::NotFound)
    }

    fn persistent_token(&self) -> Option<String> {
        self.token.clone()
    }

    fn finish(&self) {}
}

pub(super) struct Adapters {
    files: HashMap<String, Arc<FileFixture>>,
    folders: HashMap<String, Arc<Folder>>,
    pub secrets: Arc<Secrets>,
}

impl Adapters {
    pub fn new(settings: AdapterSettings, fixtures: &Path) -> HarnessResult<Self> {
        let mut files = HashMap::new();
        for (key, spec) in settings.files {
            let data = match (spec.content, spec.pdf) {
                (Some(text), None) => text.into_bytes(),
                (None, Some(path)) => {
                    let path = super::fixture_path(fixtures, &path)?;
                    fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?
                }
                _ => return Err(format!("file {key}: specify content or pdf")),
            };
            let offset = spec.fail_after.unwrap_or(0);
            if offset > data.len() || (spec.fail_after.is_some() && spec.read_error.is_none()) {
                return Err(format!("file {key}: invalid fail_after"));
            }
            files.insert(
                key,
                Arc::new(FileFixture {
                    name: spec.name,
                    data,
                    failure: spec.read_error.map(|error| (offset, error)),
                    gate: spec.block_read.then(ReadGate::default),
                    token: spec.token,
                }),
            );
        }

        let mut folders = HashMap::new();
        for (key, spec) in settings.folders {
            let mut entries = spec
                .entries
                .into_iter()
                .map(|(path, key)| {
                    files
                        .get(&key)
                        .cloned()
                        .map(|file| (path, file))
                        .ok_or_else(|| format!("unknown file fixture {key}"))
                })
                .collect::<HarnessResult<Vec<_>>>()?;
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            folders.insert(
                key,
                Arc::new(Folder {
                    name: spec.name,
                    entries,
                    token: spec.token,
                }),
            );
        }
        Ok(Self {
            files,
            folders,
            secrets: Arc::new(Secrets {
                failure: settings.secret_error,
                entries: Mutex::default(),
            }),
        })
    }

    pub fn file(&self, key: &str) -> HarnessResult<Arc<dyn FileSource>> {
        self.files
            .get(key)
            .map(FileFixture::open)
            .ok_or_else(|| format!("unknown file fixture {key}"))
    }

    pub fn folder(&self, key: &str) -> HarnessResult<Arc<dyn FolderSource>> {
        self.folders
            .get(key)
            .map(|folder| Arc::clone(folder) as Arc<dyn FolderSource>)
            .ok_or_else(|| format!("unknown folder fixture {key}"))
    }

    fn gate(&self, key: &str) -> HarnessResult<&ReadGate> {
        self.files
            .get(key)
            .and_then(|file| file.gate.as_ref())
            .ok_or_else(|| format!("file fixture {key} requires block_read"))
    }

    pub async fn await_read(&self, key: &str) -> HarnessResult<()> {
        tokio::time::timeout(TIMEOUT, self.gate(key)?.entered.notified())
            .await
            .map_err(|_| format!("timed out waiting for {key} file callback"))
    }

    pub fn release_read(&self, key: &str) -> HarnessResult<()> {
        self.gate(key)?.release();
        Ok(())
    }

    pub fn release_reads(&self) {
        for gate in self.files.values().filter_map(|file| file.gate.as_ref()) {
            gate.release();
        }
    }
}

impl SourceResolver for Adapters {
    fn resolve_file(&self, token: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        self.files
            .values()
            .find(|file| file.token.as_ref() == Some(&token))
            .map(FileFixture::open)
            .ok_or(AdapterError::NotFound)
    }

    fn resolve_folder(&self, token: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        self.folders
            .values()
            .find(|folder| folder.token.as_ref() == Some(&token))
            .map(|folder| Arc::clone(folder) as Arc<dyn FolderSource>)
            .ok_or(AdapterError::NotFound)
    }

    fn release(&self, _token: String) {}
}

pub(super) struct Secrets {
    failure: Option<CallbackFailure>,
    entries: Mutex<HashMap<String, String>>,
}

impl SecretStore for Secrets {
    fn get(&self, key: String) -> Result<Option<String>, AdapterError> {
        Ok(self.entries.lock().unwrap().get(&key).cloned())
    }

    fn set(&self, key: String, value: String) -> Result<(), AdapterError> {
        self.entries.lock().unwrap().insert(key, value);
        Ok(())
    }

    fn delete(&self, key: String) -> Result<(), AdapterError> {
        self.entries.lock().unwrap().remove(&key);
        Ok(())
    }

    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        if let Some(error) = self.failure {
            return Err(error.error());
        }
        Ok(self.entries.lock().unwrap().keys().cloned().collect())
    }
}

pub(super) struct Scheduler;

impl BackgroundScheduler for Scheduler {
    fn request_run(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }

    fn cancel(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
}
