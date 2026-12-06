#[path = "support/adapters.rs"]
mod adapters;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use adapters::{Sched, Secrets};
use mk_ports::status;
use mkcore::*;

const PATHS: [&str; 3] = ["first.pdf", "nested/second.pdf", "third.pdf"];
const FOLDER_TOKEN: &str = "saved-folder";
const TEST_DIR: &str = "MK_A3_FOLDER_TEST_DIR";

struct File {
    name: String,
    bytes: Mutex<Option<Vec<u8>>>,
    stop_file: Option<PathBuf>,
}

impl FileSource for File {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn size(&self) -> Option<i64> {
        None
    }

    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        if let Some(path) = &self.stop_file {
            std::fs::write(path, b"copy in progress").unwrap();
            loop {
                std::thread::park();
            }
        }
        let bytes = self.bytes.lock().unwrap().take().unwrap_or_default();
        assert!(bytes.len() <= max_len as usize);
        Ok(bytes)
    }

    fn persistent_token(&self) -> Option<String> {
        None
    }

    fn finish(&self) {}
}

struct Folder {
    stop_file: Option<PathBuf>,
    opened: Arc<Mutex<Vec<String>>>,
}

impl FolderSource for Folder {
    fn name(&self) -> String {
        "PDF folder".into()
    }

    fn list_entries(&self) -> Result<Vec<FolderEntry>, AdapterError> {
        assert!(
            self.stop_file.is_some(),
            "resume must use the original path list"
        );
        Ok(PATHS
            .iter()
            .map(|path| FolderEntry {
                relative_path: (*path).into(),
                size: None,
            })
            .collect())
    }

    fn open_file(&self, relative_path: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        self.opened.lock().unwrap().push(relative_path.clone());
        assert!(PATHS.contains(&relative_path.as_str()));
        let stop_file = if relative_path == PATHS[1] {
            self.stop_file.clone()
        } else {
            None
        };
        let bytes = format!("%PDF-1.4 {relative_path}").into_bytes();
        Ok(Arc::new(File {
            name: relative_path,
            bytes: Mutex::new(Some(bytes)),
            stop_file,
        }))
    }

    fn persistent_token(&self) -> Option<String> {
        Some(FOLDER_TOKEN.into())
    }

    fn finish(&self) {}
}

struct Resolver {
    available: bool,
    resolved: Mutex<Vec<String>>,
    opened: Arc<Mutex<Vec<String>>>,
}

impl Resolver {
    fn new(available: bool) -> Arc<Self> {
        Arc::new(Self {
            available,
            resolved: Mutex::new(vec![]),
            opened: Arc::new(Mutex::new(vec![])),
        })
    }
}

impl SourceResolver for Resolver {
    fn resolve_file(&self, _: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        unreachable!("folder import uses the folder token")
    }

    fn resolve_folder(&self, token: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        assert_eq!(token, FOLDER_TOKEN);
        self.resolved.lock().unwrap().push(token);
        if self.available {
            Ok(Arc::new(Folder {
                stop_file: None,
                opened: self.opened.clone(),
            }))
        } else {
            Err(AdapterError::Failure {
                code: status::FILE_PERMISSION_DENIED,
            })
        }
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
async fn folder_import_child() {
    let Some(dir) = std::env::var_os(TEST_DIR).map(PathBuf::from) else {
        return;
    };
    let core = open(&dir, Resolver::new(true)).await;
    let folder = Arc::new(Folder {
        stop_file: Some(dir.join("copy-started")),
        opened: Arc::new(Mutex::new(vec![])),
    });
    let job = core
        .documents()
        .import_folder(folder, "group-default".into())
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
async fn resumes_folder_with_original_paths_and_marks_expired_entries_interrupted() {
    for available in [true, false] {
        let dir = std::env::temp_dir().join(format!(
            "mk-a3-folder-restart-{}-{available}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "folder_import_child"])
            .env(TEST_DIR, &dir)
            .spawn()
            .unwrap();
        let mut child = ImportProcess(child);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !dir.join("copy-started").exists() {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "child exited before copying the second folder entry"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child must start the second copy");
        drop(child);

        let job = std::fs::read_to_string(dir.join("job-id")).unwrap();
        let resolver = Resolver::new(available);
        let core = open(&dir, resolver.clone()).await;
        let jobs = core.jobs();
        let paused = jobs.get_job(job.clone()).await.unwrap();
        assert_eq!(paused.state.status.code, status::PAUSED_BACKGROUND);
        assert_eq!((paused.progress.done, paused.progress.total), (1, 3));
        assert!(resolver.resolved.lock().unwrap().is_empty());
        jobs.enter_foreground().await.unwrap();
        let stream = jobs.watch_job(job.clone());
        tokio::time::timeout(Duration::from_secs(5), async {
            while stream.next().await.is_some() {}
        })
        .await
        .expect("resumed folder import must finish");

        let completed = jobs.get_job(job.clone()).await.unwrap();
        assert_eq!(completed.state.status.code, status::OK);
        assert_eq!((completed.progress.done, completed.progress.total), (3, 3));
        let JobResult::Import { items } = jobs.job_result(job).await.unwrap() else {
            panic!("expected import result");
        };
        assert_eq!(
            items
                .iter()
                .map(|item| item.relative_path.as_str())
                .collect::<Vec<_>>(),
            PATHS
        );
        let imported_count = if available { 3 } else { 1 };
        for item in &items[..imported_count] {
            assert_eq!(item.outcome.status.code, status::OK);
            let doc_id = item
                .outcome
                .doc_id
                .as_ref()
                .expect("imported folder entry ID");
            let path = core
                .documents()
                .pdf_file_path(doc_id.clone())
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(path).unwrap(),
                format!("%PDF-1.4 {}", item.relative_path)
            );
        }
        for item in &items[imported_count..] {
            assert_eq!(item.outcome.status.code, status::SOURCE_GONE);
        }
        assert_eq!(*resolver.resolved.lock().unwrap(), [FOLDER_TOKEN]);
        if available {
            assert_eq!(*resolver.opened.lock().unwrap(), &PATHS[1..]);
        } else {
            assert!(resolver.opened.lock().unwrap().is_empty());
        }
        drop(jobs);
        drop(core);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
