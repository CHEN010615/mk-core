use super::*;
use mk_ports::status;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

fn open_dirs() -> &'static Mutex<HashSet<String>> {
    static D: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn release_data_dir(dir: &str) {
    open_dirs()
        .lock()
        .expect("data_dir 锁中毒，不能继续访问打开目录集合")
        .remove(dir);
}

pub(super) fn open(
    config: CoreConfig,
    background_scheduler: Arc<dyn BackgroundScheduler>,
    source_resolver: Arc<dyn SourceResolver>,
) -> CoreResult<Arc<Core>> {
    let mut fake = match config.fake {
        Some(fake) => fake,
        None => FakeOptions {
            scenario: "default".into(),
            speed: 1.0,
            persist: false,
        },
    };
    let validation::Speed(speed) = validation::Speed::try_from(fake.speed)?;
    fake.speed = speed;
    let dir = config.data_dir.clone();
    if dir.is_empty() {
        return Err(fail(status::INVALID_ARGUMENT));
    }
    let data_dir = PathBuf::from(&dir);
    if fake.scenario == "errors"
        && data_dir
            .file_name()
            .is_some_and(|name| name == "fake-storage-corrupted")
    {
        return Err(fail(status::STORAGE_CORRUPTED));
    }
    if !open_dirs()
        .lock()
        .expect("data_dir 锁中毒，不能继续访问打开目录集合")
        .insert(dir.clone())
    {
        return Err(fail(status::STORAGE_LOCKED));
    }
    let prepared = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir.join("files"))?;
        std::fs::create_dir_all(data_dir.join("samples"))?;
        std::fs::create_dir_all(&config.cache_dir)
    })();
    if prepared.is_err() {
        release_data_dir(&dir);
        return Err(fail(status::STORAGE_FULL));
    }
    let sh = match state::Shared::new(
        data_dir,
        &fake,
        background_scheduler,
        source_resolver,
        dir.clone(),
    ) {
        Ok(sh) => sh,
        Err(error) => {
            release_data_dir(&dir);
            return Err(error);
        }
    };
    // 快照通过版本和完整性检查后才更新示例，避免打开旧快照时改写数据。
    std::fs::write(sh.data_dir.join("samples/sample.pdf"), fixtures::SAMPLE_PDF)
        .map_err(|_| fail(status::STORAGE_FULL))?;

    sh.checkpoint(&sh.lock())?;
    Ok(Arc::new(Core::new(sh)))
}
