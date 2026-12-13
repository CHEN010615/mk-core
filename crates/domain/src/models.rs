use crate::documents::remove_file;
use crate::jobs::{check_cancel, kick, Job, Payload};
use crate::{background, store, types::*, Shared};
use mk_ports::{
    status, CancelToken, Downloader, Embedder, EmbedderFactory, EmbeddingProfile, ModelDescriptor,
    Pooling, PortError,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct ModelCatalogEntry {
    pub descriptor: ModelDescriptor,
    pub download_size: u64,
    pub languages: Vec<String>,
    pub is_default: bool,
}

pub type AvailableSpace = dyn Fn(&Path) -> Result<u64> + Send + Sync;

pub struct EmbeddingConfig {
    pub batch_size: NonZeroUsize,
    pub catalog: Vec<ModelCatalogEntry>,
    pub factory: Arc<dyn EmbedderFactory>,
    pub downloader: Arc<dyn Downloader>,
    pub available_space: Arc<AvailableSpace>,
}

pub(crate) struct Models {
    config: EmbeddingConfig,
    keys: Vec<String>,
    loaded: Mutex<BTreeMap<usize, Arc<dyn Embedder>>>,
}

impl Models {
    pub fn open(config: EmbeddingConfig, db: &mut Connection, dir: &Path) -> Result<(Self, usize)> {
        let mut ids = BTreeSet::new();
        if config.catalog.iter().any(|entry| {
            let profile = &entry.descriptor.profile;
            !ids.insert(&profile.model_id)
                || profile.model_id.is_empty()
                || i32::try_from(profile.dimensions.get()).is_err()
                || entry.download_size == 0
                || i64::try_from(entry.download_size).is_err()
                || entry.descriptor.download_urls.is_empty()
                || entry
                    .descriptor
                    .download_urls
                    .iter()
                    .any(|url| !url.starts_with("https://"))
        }) {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        let defaults: Vec<_> = config
            .catalog
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.is_default)
            .collect();
        let [(default, entry)] = defaults.as_slice() else {
            return Err(Status::new(status::INVALID_ARGUMENT));
        };
        let profiles: Vec<_> = config
            .catalog
            .iter()
            .map(|entry| profile_key(&entry.descriptor.profile))
            .collect();
        let saved = db
            .query_row(
                "SELECT profile FROM current_model WHERE singleton = 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let current = match saved {
            Some(saved) => profiles
                .iter()
                .position(|profile| *profile == saved)
                .ok_or_else(|| Status::new(status::MODEL_NOT_CONFIGURED))?,
            None => {
                let profile = profile_key(&entry.descriptor.profile);
                db.execute("INSERT INTO current_model VALUES (1, ?1)", [&profile])?;
                *default
            }
        };
        let models = Self {
            config,
            keys: profiles,
            loaded: Mutex::default(),
        };
        fs::create_dir_all(dir.join("models")).map_err(disk_error)?;
        for entry in &models.config.catalog {
            let sha = &entry.descriptor.profile.model_sha256;
            let paths = Paths::new(dir, sha);
            match model_file(db, sha)? {
                Some(file) if file.pending => {
                    let checked = verify_install_intent(&paths, sha, &CancelToken::new())?;
                    reconcile_install(db, &paths, sha, checked)?;
                }
                Some(ModelFile {
                    installed: Some(size),
                    ..
                }) if partial_size(&paths.final_file)? != size as u64 => {
                    return Err(Status::new(status::STORAGE_CORRUPTED));
                }
                _ => {}
            }
        }
        Ok((models, current))
    }

    pub fn entry(&self, model: usize) -> &ModelCatalogEntry {
        &self.config.catalog[model]
    }

    pub fn find(&self, id: &str) -> Option<usize> {
        self.config
            .catalog
            .iter()
            .position(|entry| entry.descriptor.profile.model_id == id)
    }

    pub fn key(&self, model: usize) -> &str {
        &self.keys[model]
    }

    pub fn index(&self, key: &str) -> Option<usize> {
        self.keys.iter().position(|candidate| candidate == key)
    }

    pub fn sha(&self, model: usize) -> &[u8; 32] {
        &self.entry(model).descriptor.profile.model_sha256
    }

    pub fn check_space(&self, dir: &Path, required: u64) -> Result<()> {
        if (self.config.available_space)(dir)? < required {
            return Err(Status::new(status::STORAGE_FULL));
        }
        Ok(())
    }

    pub fn remaining_bytes(&self, db: &Connection, dir: &Path, model: usize) -> Result<u64> {
        let entry = self.entry(model);
        let sha = self.sha(model);
        let checkpoint = model_file(db, sha)?;
        if checkpoint
            .as_ref()
            .is_some_and(|file| file.installed.is_some() || file.pending)
        {
            return Ok(0);
        }
        let paths = Paths::new(dir, sha);
        let partial = resumable_bytes(entry, checkpoint.as_ref(), &paths)?;
        Ok(entry.download_size.saturating_sub(partial))
    }

    pub fn remove_file(&self, core: &Shared, model: usize) -> Result<()> {
        let sha = self.sha(model);
        // A restarted Core must not find an installation record for a missing file.
        core.lock()
            .db
            .execute("DELETE FROM model_files WHERE sha = ?1", [sha.as_slice()])?;
        let paths = Paths::new(&core.data_dir, sha);
        remove_file(&paths.final_file)?;
        remove_file(&paths.partial)?;
        sync_directory(&paths)
    }

    pub fn recover_progress(&self, db: &Connection, dir: &Path, job: &mut Job) -> Result<()> {
        let (Payload::Download(download), JobKind::DownloadModel { model_id }) =
            (&job.payload, &job.info.kind)
        else {
            unreachable!("download job payload");
        };
        let model = self
            .find(model_id)
            .ok_or_else(|| Status::new(status::STORAGE_CORRUPTED))?;
        let sha = self.sha(model);
        if &download.sha != sha {
            return Err(Status::new(status::STORAGE_CORRUPTED));
        }
        let paths = Paths::new(dir, sha);
        let checkpoint = model_file(db, sha)?;
        let size = match checkpoint.as_ref().and_then(|file| file.installed) {
            Some(size) => size,
            None => downloadable_progress(resumable_bytes(
                self.entry(model),
                checkpoint.as_ref(),
                &paths,
            )?)?,
        };
        job.info.progress.done = size;
        job.info.progress.total = job.info.progress.total.max(size);
        Ok(())
    }

    pub fn batch_size(&self) -> usize {
        self.config.batch_size.get()
    }

    pub fn installed(&self, db: &Connection, model: usize) -> Result<bool> {
        Ok(installed_size(db, self.sha(model))?.is_some())
    }

    pub fn load(&self, core: &Shared, model: usize) -> Result<Arc<dyn Embedder>> {
        let mut loaded = self.loaded.lock().expect("embedder cache mutex");
        if let Some(embedder) = loaded.get(&model) {
            return Ok(embedder.clone());
        }
        if !self.installed(&core.lock().db, model)? {
            return Err(Status::new(status::MODEL_NOT_DOWNLOADED));
        }
        let descriptor = &self.entry(model).descriptor;
        let path = Paths::new(&core.data_dir, self.sha(model));
        let embedder = self.config.factory.load(descriptor, &path.final_file)?;
        loaded.insert(model, embedder.clone());
        Ok(embedder)
    }

    pub fn unload(&self) {
        self.loaded.lock().expect("embedder cache mutex").clear();
    }

    pub fn evict(&self, model: usize) {
        self.loaded
            .lock()
            .expect("embedder cache mutex")
            .remove(&model);
    }
}

// Keep every profile field in the durable key. The schema version covers changes to this encoding.
fn profile_key(profile: &EmbeddingProfile) -> String {
    serde_json::json!({
        "model_id": profile.model_id,
        "sha": profile.model_sha256,
        "dimensions": profile.dimensions.get(),
        "max_tokens": profile.max_tokens,
        "document_prefix": profile.document_prefix,
        "query_prefix": profile.query_prefix,
        "pooling": match profile.pooling { Pooling::Mean => "mean", Pooling::LastToken => "last_token" },
        "quantization": profile.quantization,
        "preprocessing_version": profile.preprocessing_version,
    }).to_string()
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DownloadJob {
    pub sha: [u8; 32],
}

pub struct EmbeddingModelService(pub(crate) Arc<Shared>);

impl EmbeddingModelService {
    pub async fn list_models(&self) -> Result<Vec<EmbeddingModelInfo>> {
        self.0
            .with(|core, state| {
                core.models
                    .config
                    .catalog
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        model_info(&state.db, &state.jobs, entry, index == state.current_model)
                    })
                    .collect()
            })
            .await
    }

    pub async fn current_model(&self) -> Result<EmbeddingModelInfo> {
        self.0
            .with(|core, state| {
                model_info(
                    &state.db,
                    &state.jobs,
                    core.models.entry(state.current_model),
                    true,
                )
            })
            .await
    }

    pub async fn download_current(&self) -> Result<Option<String>> {
        self.0
            .with(|core, state| {
                let paused = state.paused(BackgroundWork::Embed);
                let tx = state.db.transaction()?;
                let (id, new) =
                    queue_download(&tx, core, &state.jobs, state.current_model, paused)?;
                tx.commit()?;
                if let Some(job) = new {
                    state.jobs.insert(job.info.id.clone(), job);
                    core.change([DataChange::EmbeddingModels, DataChange::Jobs]);
                    kick(core, state, BackgroundWork::Embed);
                }
                Ok(id)
            })
            .await
    }

    pub async fn estimate_switch(&self, id: &str) -> Result<SwitchEstimate> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                let target = core
                    .models
                    .find(&id)
                    .ok_or_else(|| Status::new(status::NOT_FOUND))?;
                crate::switching::estimate(core, state, target)
            })
            .await
    }

    pub async fn switch_model(&self, id: &str) -> Result<String> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                let target = core
                    .models
                    .find(&id)
                    .ok_or_else(|| Status::new(status::NOT_FOUND))?;
                crate::switching::enqueue(core, state, target)
            })
            .await
    }

    pub async fn preload(&self) -> Result<()> {
        let lease = self
            .0
            .with(|core, state| Ok(core.profile_lease(state)))
            .await?;
        let model = lease.model();
        if !self
            .0
            .with(move |core, state| core.models.installed(&state.db, model))
            .await?
        {
            return Ok(());
        }
        let operation = self
            .0
            .capacity
            .clone()
            .acquire_owned()
            .await
            .expect("domain capacity stays open");
        let _transition = self.0.lifecycle.lock().await;
        let core = self.0.clone();
        background(move || {
            let _operation = operation;
            core.models.load(&core, lease.model())?;
            Ok(())
        })
        .await
    }
}

fn model_info(
    db: &Connection,
    jobs: &BTreeMap<String, Job>,
    entry: &ModelCatalogEntry,
    is_current: bool,
) -> Result<EmbeddingModelInfo> {
    let profile = &entry.descriptor.profile;
    let sha = &profile.model_sha256;
    let download = if installed_size(db, sha)?.is_some() {
        DownloadState {
            status: Status::new(status::OK),
            done_bytes: None,
            total_bytes: None,
        }
    } else if let Some(job) = active_download(jobs, sha) {
        DownloadState {
            status: Status::new(status::RUNNING),
            done_bytes: Some(job.info.progress.done),
            total_bytes: Some(job.info.progress.total),
        }
    } else {
        DownloadState {
            status: Status::new(status::NOT_STARTED),
            done_bytes: None,
            total_bytes: None,
        }
    };
    Ok(EmbeddingModelInfo {
        id: profile.model_id.clone(),
        name: entry.descriptor.name.clone(),
        dimensions: profile.dimensions.get() as i32,
        download_size: entry.download_size as i64,
        languages: entry.languages.clone(),
        is_default: entry.is_default,
        is_current,
        download,
    })
}

struct ModelFile {
    source_url: String,
    pending: bool,
    installed: Option<i64>,
}

impl ModelFile {
    fn mirror_index(&self, entry: &ModelCatalogEntry) -> Option<usize> {
        entry
            .descriptor
            .download_urls
            .iter()
            .position(|url| *url == self.source_url)
    }
}

fn resumable_bytes(
    entry: &ModelCatalogEntry,
    checkpoint: Option<&ModelFile>,
    paths: &Paths,
) -> Result<u64> {
    if checkpoint
        .and_then(|file| file.mirror_index(entry))
        .is_some()
    {
        partial_size(&paths.partial)
    } else {
        Ok(0)
    }
}

fn model_file(db: &Connection, sha: &[u8; 32]) -> Result<Option<ModelFile>> {
    Ok(db
        .query_row(
            "SELECT source_url, pending, installed_bytes FROM model_files WHERE sha = ?1",
            [sha.as_slice()],
            |row| {
                Ok(ModelFile {
                    source_url: row.get(0)?,
                    pending: row.get(1)?,
                    installed: row.get(2)?,
                })
            },
        )
        .optional()?)
}

fn installed_size(db: &Connection, sha: &[u8; 32]) -> Result<Option<i64>> {
    Ok(model_file(db, sha)?.and_then(|file| file.installed))
}

fn active_download<'a>(jobs: &'a BTreeMap<String, Job>, sha: &[u8; 32]) -> Option<&'a Job> {
    jobs.values().find(|job| {
        !job.info.state.terminal()
            && matches!(&job.payload, Payload::Download(download) if download.sha == *sha)
    })
}

pub(crate) fn queue_download(
    db: &Connection,
    core: &Shared,
    jobs: &BTreeMap<String, Job>,
    model: usize,
    paused: bool,
) -> Result<(Option<String>, Option<Job>)> {
    let entry = core.models.entry(model);
    let profile = &entry.descriptor.profile;
    let sha = profile.model_sha256;
    let checkpoint = model_file(db, &sha)?;
    if checkpoint
        .as_ref()
        .is_some_and(|file| file.installed.is_some())
    {
        return Ok((None, None));
    }
    if let Some(job) = active_download(jobs, &sha) {
        return Ok((Some(job.info.id.clone()), None));
    }
    let path = Paths::new(&core.data_dir, &sha);
    let partial = resumable_bytes(entry, checkpoint.as_ref(), &path)?;
    if !checkpoint.is_some_and(|file| file.pending) {
        check_space(core, entry, partial)?;
    }
    let id = store::next_id(db, "download")?;
    let job = Job::new(
        id.clone(),
        JobKind::DownloadModel {
            model_id: profile.model_id.clone(),
        },
        Payload::Download(DownloadJob { sha }),
        JobProgress {
            done: downloadable_progress(partial)?,
            total: downloadable_progress(entry.download_size.max(partial))?,
            unit: ProgressUnit::Bytes,
            eta_seconds: None,
        },
        paused,
    );
    store::save_job(db, &job)?;
    Ok((Some(id), Some(job)))
}

pub(crate) fn download_step(core: &Arc<Shared>, job: &mut Job, cancel: &CancelToken) -> Result<()> {
    let (Payload::Download(download), JobKind::DownloadModel { model_id }) =
        (&job.payload, &job.info.kind)
    else {
        unreachable!("download job payload")
    };
    let sha = download.sha;
    let entry = core.models.entry(
        core.models
            .find(model_id)
            .expect("job model is in the catalog"),
    );
    let path = Paths::new(&core.data_dir, &sha);

    check_cancel(cancel)?;
    let mut done = partial_size(&path.partial)?;
    let checkpoint = model_file(&core.lock().db, &sha)?;
    if let Some(file) = &checkpoint {
        let installed = if file.pending {
            let checked = verify_install_intent(&path, &sha, cancel)?;
            let state = core.lock();
            check_cancel(cancel)?;
            reconcile_install(&state.db, &path, &sha, checked)?
        } else {
            file.installed
        };
        if let Some(size) = installed {
            finish_download(job, size);
            return Ok(());
        }
        if file.pending {
            done = partial_size(&path.partial)?;
        }
    }
    let mirror = checkpoint
        .as_ref()
        .and_then(|file| file.mirror_index(entry));
    let start = if done == 0 {
        0
    } else if let Some(index) = mirror {
        index
    } else {
        // Clear the old bytes before a different URL can be checkpointed.
        remove_file(&path.partial)?;
        sync_directory(&path)?;
        done = 0;
        0
    };
    let full_part =
        done != 0 && (done == entry.download_size || done == job.info.progress.total as u64);
    if !full_part {
        transfer(core, job, entry, &path, start, done, cancel)?;
    }
    check_cancel(cancel)?;
    let size = match checked_file(&path.partial, &sha, cancel) {
        Ok(checked) => checked,
        Err(error) if error.code == status::MODEL_CHECKSUM_MISMATCH => {
            remove_file(&path.partial)?;
            sync_directory(&path)?;
            job.info.progress.done = 0;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    sync_directory(&path)?;
    let state = core.lock();
    check_cancel(cancel)?;
    state.db.execute(
        "UPDATE model_files SET pending = 1 WHERE sha = ?1",
        [sha.as_slice()],
    )?;
    install(&state.db, &path, &sha, &path.partial, size)?;
    finish_download(job, size);
    Ok(())
}

fn transfer(
    core: &Arc<Shared>,
    job: &mut Job,
    entry: &ModelCatalogEntry,
    path: &Paths,
    start: usize,
    mut done: u64,
    cancel: &CancelToken,
) -> Result<()> {
    let urls = &entry.descriptor.download_urls;
    for (source, url) in urls.iter().enumerate().skip(start) {
        check_cancel(cancel)?;
        // Once the source checkpoint changes, no bytes from the former mirror may survive.
        if source != start {
            remove_file(&path.partial)?;
            sync_directory(path)?;
            done = 0;
        }
        check_space(core, entry, done)?;
        core.lock().db.execute(
            "INSERT INTO model_files VALUES (?1, ?2, 0, NULL)
            ON CONFLICT(sha) DO UPDATE SET source_url = excluded.source_url",
            params![entry.descriptor.profile.model_sha256.as_slice(), url],
        )?;
        let mut invalid_progress = false;
        let mut progress = |done: u64, total: Option<u64>| {
            let (Ok(done), Ok(total)) = (
                downloadable_progress(done),
                downloadable_progress(total.unwrap_or(entry.download_size).max(done)),
            ) else {
                invalid_progress = true;
                cancel.cancel();
                return;
            };
            job.info.progress.done = done;
            job.info.progress.total = total;
            crate::jobs::transfer_progress(core, &job.info);
        };
        progress(done, None);
        let transfer =
            core.models
                .config
                .downloader
                .download(url, &path.partial, &mut progress, cancel);
        if invalid_progress {
            return Err(Status::new(status::MODEL_DOWNLOAD_FAILED));
        }
        check_cancel(cancel)?;
        match transfer {
            Ok(()) => break,
            Err(error) if source + 1 < urls.len() && mirror_failure(&error) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn finish_download(job: &mut Job, size: i64) {
    job.info.progress.done = size;
    job.info.progress.total = size;
    job.finish(status::OK);
}

fn mirror_failure(error: &PortError) -> bool {
    matches!(
        error,
        PortError::ModelDownloadFailed
            | PortError::NetworkUnavailable
            | PortError::NetworkTimeout
            | PortError::NetworkInterrupted
            | PortError::TlsError
    )
}

fn check_space(core: &Shared, entry: &ModelCatalogEntry, partial: u64) -> Result<()> {
    core.models
        .check_space(&core.data_dir, entry.download_size.saturating_sub(partial))
}

fn downloadable_progress(bytes: u64) -> Result<i64> {
    i64::try_from(bytes).map_err(|_| Status::new(status::MODEL_DOWNLOAD_FAILED))
}

fn partial_size(path: &Path) -> Result<u64> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        Err(error) => Err(disk_error(error)),
    }
}

struct Paths {
    partial: PathBuf,
    final_file: PathBuf,
}

impl Paths {
    fn new(dir: &Path, sha: &[u8; 32]) -> Self {
        let name = sha
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let dir = dir.join("models");
        Self {
            partial: dir.join(format!("{name}.part")),
            final_file: dir.join(format!("{name}.gguf")),
        }
    }
}

fn checked_file(path: &Path, sha: &[u8; 32], cancel: &CancelToken) -> Result<i64> {
    let mut file = File::open(path).map_err(disk_error)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let count = file.read(&mut buffer).map_err(disk_error)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    if *sha != <[u8; 32]>::from(digest.finalize()) {
        return Err(Status::new(status::MODEL_CHECKSUM_MISMATCH));
    }
    file.sync_all().map_err(disk_error)?;
    downloadable_progress(file.metadata().map_err(disk_error)?.len())
}

fn verify_install_intent<'a>(
    paths: &'a Paths,
    sha: &[u8; 32],
    cancel: &CancelToken,
) -> Result<Option<(&'a Path, i64)>> {
    let path = if paths.final_file.try_exists().map_err(disk_error)? {
        &paths.final_file
    } else {
        &paths.partial
    };
    match checked_file(path, sha, cancel) {
        Ok(size) => Ok(Some((path, size))),
        Err(error) if error.code == status::MODEL_CHECKSUM_MISMATCH => Ok(None),
        Err(error) => Err(error),
    }
}

fn reconcile_install(
    db: &Connection,
    paths: &Paths,
    sha: &[u8; 32],
    checked: Option<(&Path, i64)>,
) -> Result<Option<i64>> {
    if let Some((path, size)) = checked {
        install(db, paths, sha, path, size)?;
        Ok(Some(size))
    } else {
        remove_file(&paths.partial)?;
        remove_file(&paths.final_file)?;
        sync_directory(paths)?;
        db.execute("DELETE FROM model_files WHERE sha = ?1", [sha.as_slice()])?;
        Ok(None)
    }
}

fn install(
    db: &Connection,
    paths: &Paths,
    sha: &[u8; 32],
    verified: &Path,
    size: i64,
) -> Result<()> {
    if verified == paths.partial {
        fs::rename(verified, &paths.final_file).map_err(disk_error)?;
    }
    sync_directory(paths)?;
    db.execute(
        "UPDATE model_files SET installed_bytes = ?1, pending = 0 WHERE sha = ?2",
        params![size, sha.as_slice()],
    )?;
    Ok(())
}

fn sync_directory(paths: &Paths) -> Result<()> {
    File::open(paths.partial.parent().expect("model directory"))
        .and_then(|directory| directory.sync_all())
        .map_err(disk_error)
}
