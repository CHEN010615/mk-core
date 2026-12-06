#[path = "support/adapters.rs"]
mod adapters;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adapters::{Sched, Secrets};
use mk_ports::status;
use mkcore::*;

struct Source {
    name: &'static str,
    token: &'static str,
    data: Mutex<Option<&'static [u8]>>,
    stop_file: Option<PathBuf>,
}

impl FileSource for Source {
    fn name(&self) -> String {
        self.name.into()
    }
    fn size(&self) -> Option<i64> {
        None
    }
    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        if self.token == "lazy-expired" {
            return Err(AdapterError::Failure {
                code: status::FILE_PERMISSION_DENIED,
            });
        }
        if let Some(path) = &self.stop_file {
            std::fs::write(path, b"copy in progress").unwrap();
            loop {
                std::thread::park();
            }
        }
        let bytes = self.data.lock().unwrap().take().unwrap_or_default();
        assert!(bytes.len() <= max_len as usize);
        Ok(bytes.to_vec())
    }
    fn persistent_token(&self) -> Option<String> {
        Some(self.token.into())
    }
    fn finish(&self) {}
}

fn source(
    name: &'static str,
    token: &'static str,
    stop_file: Option<PathBuf>,
) -> Arc<dyn FileSource> {
    let data: &'static [u8] = match token {
        "first" => b"%PDF-1.4 first",
        "second" => b"%PDF-1.4 second",
        "expired" | "lazy-expired" => b"%PDF-1.4 expired",
        _ => panic!("unexpected fixture token"),
    };
    Arc::new(Source {
        name,
        token,
        data: Mutex::new(Some(data)),
        stop_file,
    })
}

#[derive(Default)]
struct Resolver(Mutex<Vec<String>>);

impl SourceResolver for Resolver {
    fn resolve_file(&self, token: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        self.0.lock().unwrap().push(token.clone());
        match token.as_str() {
            "second" => Ok(source("second.pdf", "second", None)),
            "expired" => Err(AdapterError::Failure {
                code: status::FILE_PERMISSION_DENIED,
            }),
            "lazy-expired" => Ok(source("lazy-expired.pdf", "lazy-expired", None)),
            _ => panic!("already completed source must not be reopened"),
        }
    }
    fn resolve_folder(&self, _: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        unreachable!("not a folder import")
    }
    fn release(&self, _: String) {}
}

async fn open(dir: &Path, resolver: Arc<Resolver>) -> Arc<Core> {
    open_core(
        CoreConfig {
            data_dir: dir.join("data").to_str().unwrap().into(),
            cache_dir: dir.join("cache").to_str().unwrap().into(),
            device: DeviceProfile {
                max_threads: 2,
                memory_budget_mb: 256,
                embed_batch_size: 4,
            },
            fake: Some(FakeOptions {
                scenario: "empty".into(),
                speed: 50.0,
                persist: true,
            }),
        },
        Arc::new(Secrets(Mutex::new(vec![]))),
        Arc::new(Sched),
        resolver,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn import_child_process() {
    let Some(dir) = std::env::var_os("MK_A3_IMPORT_TEST_DIR").map(PathBuf::from) else {
        return;
    };
    let core = open(&dir, Arc::new(Resolver::default())).await;
    let job = core
        .documents()
        .import_files(
            vec![
                source("first.pdf", "first", None),
                source("second.pdf", "second", Some(dir.join("copy-started"))),
                source("expired.pdf", "expired", None),
                source("lazy-expired.pdf", "lazy-expired", None),
            ],
            "group-default".into(),
        )
        .await
        .unwrap();
    std::fs::write(dir.join("job-id"), &job).unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let stream = core.jobs().watch_job(job);
    while stream.next().await.is_some() {}
}

struct ImportProcess(Child);
impl Drop for ImportProcess {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            self.0.kill().unwrap();
            self.0.wait().unwrap();
        }
    }
}

#[tokio::test]
async fn resumes_import_after_process_stops_mid_copy() {
    let dir = std::env::temp_dir().join(format!("mk-a3-import-restart-{}", std::process::id()));
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("cannot prepare test dir: {error}"),
    }
    std::fs::create_dir(&dir).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "import_child_process"])
        .env("MK_A3_IMPORT_TEST_DIR", &dir)
        .spawn()
        .unwrap();
    let mut child = ImportProcess(child);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.join("copy-started").exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "child exited before copying second file"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child must start the second copy");
    drop(child);

    let job = std::fs::read_to_string(dir.join("job-id")).unwrap();
    let resolver = Arc::new(Resolver::default());
    let core = open(&dir, resolver.clone()).await;
    let jobs = core.jobs();
    let paused = jobs.get_job(job.clone()).await.unwrap();
    assert_eq!(paused.state.status.code, status::PAUSED_BACKGROUND);
    assert_eq!(paused.progress.done, 1);
    assert!(resolver.0.lock().unwrap().is_empty());
    core.jobs().enter_foreground().await.unwrap();
    let stream = jobs.watch_job(job.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.next().await.is_some() {}
    })
    .await
    .expect("resumed import must finish");
    assert_eq!(
        jobs.get_job(job.clone()).await.unwrap().state.status.code,
        status::OK
    );
    let JobResult::Import { items } = jobs.job_result(job).await.unwrap() else {
        panic!("expected import result");
    };
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].relative_path, "first.pdf");
    assert_eq!(items[0].outcome.status.code, status::OK);
    assert_eq!(items[1].relative_path, "second.pdf");
    assert_eq!(items[1].outcome.status.code, status::OK);
    assert_eq!(items[2].relative_path, "expired.pdf");
    assert_eq!(items[2].outcome.status.code, status::SOURCE_GONE);
    assert_eq!(items[3].relative_path, "lazy-expired.pdf");
    assert_eq!(items[3].outcome.status.code, status::SOURCE_GONE);
    assert_eq!(
        *resolver.0.lock().unwrap(),
        ["second", "expired", "lazy-expired"]
    );
    drop(jobs);
    drop(core);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn snapshot_write_failure_keeps_the_document_and_its_pdf() {
    let dir = std::env::temp_dir().join(format!("mk-a3-delete-rollback-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let core = open(&dir, Arc::new(Resolver::default())).await;
    core.jobs().enter_foreground().await.unwrap();
    let job = core
        .documents()
        .import_files(
            vec![source("first.pdf", "first", None)],
            "group-default".into(),
        )
        .await
        .unwrap();
    let jobs = core.jobs();
    let events = jobs.watch_job(job.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        while events.next().await.is_some() {}
    })
    .await
    .unwrap();
    let JobResult::Import { items } = jobs.job_result(job).await.unwrap() else {
        panic!("expected import result");
    };
    let outcome = &items[0].outcome;
    assert_eq!(outcome.status.code, status::OK);
    let doc_id = outcome.doc_id.as_ref().expect("imported document ID");
    let path = core
        .documents()
        .pdf_file_path(doc_id.clone())
        .await
        .unwrap();
    let temp = dir.join("data/fake-state.tmp");
    std::fs::create_dir(&temp).unwrap();
    let error = core
        .documents()
        .delete_documents(vec![doc_id.clone()])
        .await
        .unwrap_err();
    let CoreError::Failure { status: info } = error;
    assert_eq!(info.code, status::STORAGE_FULL);
    assert!(core.documents().get_document(doc_id.clone()).await.is_ok());
    assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-1.4 first");
    std::fs::remove_dir(temp).unwrap();
    core.documents()
        .delete_documents(vec![doc_id.clone()])
        .await
        .unwrap();
    assert!(!Path::new(&path).exists());
    drop(jobs);
    drop(core);
    std::fs::remove_dir_all(dir).unwrap();
}
