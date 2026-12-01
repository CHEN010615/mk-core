//! Fake 状态快照。持久数据形状改变时提升 VERSION。

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::state::{State, CHUNKS_PER_DOC, DEFAULT_GROUP_ID};
use crate::{fail, CoreResult, ErrorCode, JobKind, JobResult};

const VERSION: u32 = 1;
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
        Err(error) => {
            return Err(fail(
                ErrorCode::StorageCorrupted,
                format!("读取 Fake 快照失败：{:?}", error.kind()),
            ));
        }
    };
    let snapshot: Snapshot<State> = serde_json::from_slice(&bytes)
        .map_err(|_| fail(ErrorCode::StorageCorrupted, "Fake 快照格式无效"))?;
    if snapshot.version != VERSION {
        return Err(fail(ErrorCode::StorageCorrupted, "Fake 快照版本不匹配"));
    }
    if !valid(&snapshot.state) {
        return Err(fail(ErrorCode::StorageCorrupted, "Fake 快照状态不一致"));
    }
    recover_deletions(data_dir, &snapshot.state).map_err(|error| {
        fail(
            ErrorCode::StorageCorrupted,
            format!("恢复 PDF 副本失败：{:?}", error.kind()),
        )
    })?;
    Ok(Some(snapshot.state))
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
    let document_paths_valid = state.docs.iter().all(|doc| {
        numbered_id(&doc.id, "doc-")
            && (doc.path == "samples/sample.pdf" || doc.path == format!("files/{}.pdf", doc.id))
            && groups.contains(doc.group_id.as_str())
    });
    let library_members_valid = state
        .libs
        .iter()
        .all(|lib| lib.members.iter().all(|id| docs.contains(id.as_str())));
    let jobs_valid = state.jobs.iter().all(|job| {
        let pending_import = match (&job.info.kind, &job.result) {
            (JobKind::Import { .. }, None) => true,
            (JobKind::Import { .. }, Some(JobResult::Import { .. }))
            | (JobKind::Embed, Some(JobResult::Embed { .. }))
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
        numbered_id(&job.info.id, "job-")
            && model_valid
            && pending_import == job.import.is_some()
            && job.info.state.is_finished() == job.result.is_some()
            && job
                .import
                .as_ref()
                .is_none_or(|pending| pending.valid(progress))
            && (0..CHUNKS_PER_DOC).contains(&job.cur_chunk)
            && (0..=progress.total).contains(&progress.done)
            && job.embed_queue.iter().all(|id| docs.contains(id.as_str()))
    });
    document_paths_valid && library_members_valid && jobs_valid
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
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "PDF 暂存副本冲突",
                ));
            }
            fs::rename(entry.path(), destination)?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(crate) fn save(data_dir: &Path, state: &State) -> CoreResult<()> {
    let bytes = serde_json::to_vec(&Snapshot {
        version: VERSION,
        state,
    })
    .map_err(|_| fail(ErrorCode::Internal, "无法编码 Fake 快照"))?;

    let temporary = data_dir.join(TEMPORARY);
    let write = || -> io::Result<()> {
        let mut file = File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temporary, data_dir.join(SNAPSHOT))
    };
    write().map_err(|error| {
        fail(
            ErrorCode::StorageFull,
            format!("写入 Fake 快照失败：{:?}", error.kind()),
        )
    })
}

pub(crate) mod model_downloads {
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    use crate::state::{catalog, ModelRec};
    use crate::DownloadState;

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
            return Err(D::Error::custom("快照的模型目录长度不匹配"));
        }
        for (model, (id, download)) in models.iter_mut().zip(saved) {
            if model.id != id {
                return Err(D::Error::custom("快照的模型目录 ID 不匹配"));
            }
            model.download = download;
        }
        Ok(models)
    }
}
