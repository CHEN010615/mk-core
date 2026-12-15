//! Fake 状态快照。持久数据形状改变时提升 VERSION。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mk_ports::status;
use serde::{Deserialize, Serialize};

use crate::state::{State, CHUNKS_PER_DOC, DEFAULT_GROUP_ID};
use crate::{fail, CoreResult, ImportItem, JobKind, JobResult, Status};

const VERSION: u32 = 3;
const SNAPSHOT: &str = "fake-state.json";
const TEMPORARY: &str = "fake-state.tmp";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot<T> {
    version: u32,
    state: T,
}

pub(crate) fn load(data_dir: &Path) -> CoreResult<Option<State>> {
    let bytes = match fs::read(data_dir.join(SNAPSHOT)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(fail(status::STORAGE_CORRUPTED));
        }
    };
    let corrupt = || fail(status::STORAGE_CORRUPTED);
    let snapshot: Snapshot<&serde_json::value::RawValue> =
        serde_json::from_slice(&bytes).map_err(|_| corrupt())?;
    let (state, export) = match snapshot.version {
        VERSION => (
            serde_json::from_str(snapshot.state.get()).map_err(|_| corrupt())?,
            None,
        ),
        2 => {
            let mut previous: serde_json::Value =
                serde_json::from_str(snapshot.state.get()).map_err(|_| corrupt())?;
            let fields = previous.as_object_mut().ok_or_else(corrupt)?;
            let providers = fields.remove("providers").ok_or_else(corrupt)?;
            let default_model = fields.remove("default_model").ok_or_else(corrupt)?;
            let export = ProviderExport {
                version: 1,
                providers: serde_json::from_value(providers).map_err(|_| corrupt())?,
                default_model: serde_json::from_value(default_model).map_err(|_| corrupt())?,
            };
            (
                serde_json::from_value(previous).map_err(|_| corrupt())?,
                Some(export),
            )
        }
        _ => return Err(corrupt()),
    };
    if !valid(&state) || export.as_ref().is_some_and(|catalog| !catalog.valid()) {
        return Err(corrupt());
    }
    recover_deletions(data_dir, &state).map_err(|_| corrupt())?;
    // open_core commits v3 after this write. A crash before that point leaves v2 authoritative.
    if let Some(export) = export {
        write_json(
            data_dir,
            "provider-export-v1.json",
            "provider-export-v1.tmp",
            &export,
        )?;
    }
    Ok(Some(state))
}

// The v2 handoff is deliberately an allowlist. Never copy arbitrary snapshot fields to the App.
#[derive(Serialize)]
struct ProviderExport {
    version: u32,
    providers: Vec<LegacyProvider>,
    default_model: Option<crate::ModelRef>,
}

impl ProviderExport {
    fn valid(&self) -> bool {
        let mut providers = HashSet::new();
        let mut models = HashSet::new();
        self.providers.iter().all(|p| {
            !p.id.trim().is_empty()
                && providers.insert(&p.id)
                && !p.name.trim().is_empty()
                && p.models.iter().all(|m| {
                    !m.id.trim().is_empty()
                        && models.insert((&p.id, &m.id))
                        && !m.name.trim().is_empty()
                        && m.context_window > 0
                        && m.max_output > 0
                })
        }) && self
            .default_model
            .as_ref()
            .is_none_or(|m| models.contains(&(&m.provider_id, &m.model_id)))
    }
}

#[derive(Deserialize, Serialize)]
enum LegacyKind {
    Builtin { vendor: String },
    Custom,
}

#[derive(Deserialize, Serialize)]
struct LegacyProvider {
    id: String,
    name: String,
    kind: LegacyKind,
    api_format: crate::ApiFormat,
    #[serde(serialize_with = "export_address")]
    base_url: String,
    models: Vec<LegacyModel>,
}

fn export_address<S: serde::Serializer>(address: &str, serializer: S) -> Result<S::Ok, S::Error> {
    if crate::validation::valid_base_url(address) {
        serializer.serialize_str(address)
    } else {
        serializer.serialize_none()
    }
}

#[derive(Deserialize, Serialize)]
struct LegacyModel {
    id: String,
    name: String,
    context_window: i32,
    max_output: i32,
    is_builtin: bool,
}

// A snapshot can contain only statuses produced by the Fake service that saved it.
const CHECKPOINT_FAILURES: &[u32] = &[status::INTERNAL, status::STORAGE_FULL];
const CALLBACK_FAILURES: &[u32] = &[
    status::FILE_UNREADABLE,
    status::FILE_PERMISSION_DENIED,
    status::FILE_NOT_DOWNLOADED,
    status::SECRET_UNAVAILABLE,
];
const EMBEDDING_FAILURES: &[u32] = &[
    status::MODEL_NOT_DOWNLOADED,
    status::MODEL_DOWNLOAD_FAILED,
    status::EMBEDDING_FAILED,
    status::OUT_OF_MEMORY,
];

fn valid_status(value: Status, allowed: bool) -> bool {
    allowed && value.retryable == status::retryable(value.code)
}

fn valid_progress<T>(code: u32, done: Option<T>, total: Option<T>) -> bool {
    let running = code == status::RUNNING;
    (done.is_some(), total.is_some()) == (running, running)
}

pub(crate) fn valid_import_item(item: &ImportItem) -> bool {
    let outcome = &item.outcome;
    let code = outcome.status.code;
    let allowed = matches!(
        code,
        status::OK
            | status::ALREADY_EXISTS
            | status::SOURCE_GONE
            | status::NOT_PROCESSED
            | status::CANCELLED
            | status::NOT_PDF
            | status::PDF_CORRUPTED
            | status::PDF_ENCRYPTED
            | status::PDF_NO_TEXT
    ) || CALLBACK_FAILURES.contains(&code)
        || CHECKPOINT_FAILURES.contains(&code);
    let imported = code == status::OK;
    let skipped = code == status::ALREADY_EXISTS;
    valid_status(outcome.status, allowed)
        && (
            outcome.doc_id.is_some(),
            outcome.existing_doc_id.is_some(),
            outcome.existing_name.is_some(),
        ) == (imported, skipped, skipped)
}

fn numbered_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn valid(state: &State) -> bool {
    let model_exists = |id: &str| state.models.iter().any(|model| model.id == id);
    let groups: HashSet<&str> = state.groups.iter().map(|group| group.id.as_str()).collect();
    let docs: HashSet<&str> = state.docs.iter().map(|doc| doc.id.as_str()).collect();
    let jobs: HashSet<&str> = state.jobs.iter().map(|job| job.info.id.as_str()).collect();
    if !model_exists(&state.current_model)
        || !state
            .groups
            .iter()
            .any(|group| group.id == DEFAULT_GROUP_ID && group.is_default)
        || groups.len() != state.groups.len()
        || docs.len() != state.docs.len()
        || jobs.len() != state.jobs.len()
        || state.counter == u64::MAX
    {
        return false;
    }
    let documents_valid = state.docs.iter().all(|doc| {
        let embedding = &doc.emb;
        let code = embedding.status.code;
        let allowed = matches!(
            code,
            status::NOT_STARTED | status::QUEUED | status::RUNNING | status::OK | status::CANCELLED
        ) || EMBEDDING_FAILURES.contains(&code)
            || CHECKPOINT_FAILURES.contains(&code);
        numbered_id(&doc.id, "doc-")
            && (doc.path == "samples/sample.pdf" || doc.path == format!("files/{}.pdf", doc.id))
            && groups.contains(doc.group_id.as_str())
            && valid_status(embedding.status, allowed)
            && valid_progress(code, embedding.done_chunks, embedding.total_chunks)
    });
    let model_statuses_valid = state.models.iter().all(|model| {
        let download = &model.download;
        let code = download.status.code;
        valid_status(
            download.status,
            matches!(code, status::NOT_STARTED | status::RUNNING | status::OK),
        ) && valid_progress(code, download.done_bytes, download.total_bytes)
    });
    let turn_statuses_valid = state.chats.iter().flat_map(|chat| &chat.turns).all(|turn| {
        let value = turn.status.status;
        let code = value.code;
        let allowed = matches!(
            code,
            status::RUNNING
                | status::OK
                | status::CANCELLED
                | status::CONTEXT_TOO_SMALL
                | status::API_KEY_INVALID
                | status::RATE_LIMITED
                | status::PROVIDER_MODEL_NOT_FOUND
                | status::CONTENT_REJECTED
                | status::PROVIDER_UNAVAILABLE
                | status::PROVIDER_ERROR
                | status::NETWORK_UNAVAILABLE
                | status::NETWORK_TIMEOUT
                | status::NETWORK_INTERRUPTED
                | status::TLS_ERROR
        ) || CHECKPOINT_FAILURES.contains(&code);
        valid_status(value, allowed)
    });
    let library_members_valid = state
        .libs
        .iter()
        .all(|lib| lib.members.iter().all(|id| docs.contains(id.as_str())));
    let jobs_valid = state.jobs.iter().all(|job| {
        let pending_import = match (&job.info.kind, &job.result) {
            (JobKind::Import { .. }, None) => true,
            (JobKind::Import { .. }, Some(JobResult::Import { items })) => {
                if !items.iter().all(valid_import_item) {
                    return false;
                }
                false
            }
            (JobKind::Embed, Some(JobResult::Embed { .. }))
            | (JobKind::DownloadModel { .. }, Some(JobResult::DownloadModel))
            | (JobKind::SwitchModel { .. }, Some(JobResult::SwitchModel))
            | (_, None) => false,
            _ => return false,
        };
        let model_valid = match &job.info.kind {
            JobKind::DownloadModel { model_id } | JobKind::SwitchModel { to: model_id } => {
                model_exists(model_id)
            }
            _ => true,
        };
        let progress = &job.info.progress;
        let value = job.info.state.status;
        let code = value.code;
        let allowed = matches!(
            code,
            status::QUEUED
                | status::RUNNING
                | status::PAUSED_BACKGROUND
                | status::PAUSED_PREEMPTED
                | status::OK
                | status::CANCELLED
                | status::MODEL_CHECKSUM_MISMATCH
        ) || EMBEDDING_FAILURES.contains(&code)
            || CHECKPOINT_FAILURES.contains(&code)
            || CALLBACK_FAILURES.contains(&code);
        numbered_id(&job.info.id, "job-")
            && model_valid
            && pending_import == job.import.is_some()
            && valid_status(value, allowed)
            && job.info.state.is_finished() == job.result.is_some()
            && job
                .import
                .as_ref()
                .is_none_or(|pending| pending.valid(progress))
            && (0..CHUNKS_PER_DOC).contains(&job.cur_chunk)
            && (0..=progress.total).contains(&progress.done)
            && job.embed_queue.iter().all(|id| docs.contains(id.as_str()))
    });
    documents_valid
        && model_statuses_valid
        && turn_statuses_valid
        && library_members_valid
        && jobs_valid
}

pub(crate) fn staged_deletion(path: &Path) -> PathBuf {
    path.with_extension("pdf.deleting")
}

fn recover_deletions(data_dir: &Path, state: &State) -> io::Result<()> {
    let files = data_dir.join("files");
    let copied: HashSet<&str> = state.docs.iter().map(|doc| doc.path.as_str()).collect();
    for entry in fs::read_dir(&files)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename
            .to_str()
            .and_then(|name| name.strip_suffix(".pdf.deleting"))
            .filter(|id| numbered_id(id, "doc-"))
        else {
            continue;
        };
        let pdf = format!("{id}.pdf");
        if copied.contains(format!("files/{pdf}").as_str()) {
            let destination = files.join(pdf);
            if !entry.file_type()?.is_file() || destination.try_exists()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            fs::rename(entry.path(), destination)?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(crate) fn save(data_dir: &Path, state: &State) -> CoreResult<()> {
    write_json(
        data_dir,
        SNAPSHOT,
        TEMPORARY,
        &Snapshot {
            version: VERSION,
            state,
        },
    )
}

fn write_json(
    data_dir: &Path,
    destination: &str,
    temporary: &str,
    value: &impl Serialize,
) -> CoreResult<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| fail(status::INTERNAL))?;
    let temporary = data_dir.join(temporary);
    let write = || -> io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, data_dir.join(destination))
    };
    write().map_err(|_| fail(status::STORAGE_FULL))
}

pub(crate) mod model_downloads {
    use mk_ports::status;
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    use crate::state::{catalog, ModelRec};
    use crate::{fail, DownloadState};

    pub fn serialize<S: Serializer>(models: &[ModelRec], serializer: S) -> Result<S::Ok, S::Error> {
        models
            .iter()
            .map(|model| (model.id, &model.download))
            .collect::<Vec<_>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<ModelRec>, D::Error> {
        let saved = Vec::<(String, DownloadState)>::deserialize(deserializer)?;
        let mut models = catalog();
        if saved.len() != models.len() {
            return Err(D::Error::custom(fail(status::STORAGE_CORRUPTED)));
        }
        for (model, (id, download)) in models.iter_mut().zip(saved) {
            if model.id != id {
                return Err(D::Error::custom(fail(status::STORAGE_CORRUPTED)));
            }
            model.download = download;
        }
        Ok(models)
    }
}
