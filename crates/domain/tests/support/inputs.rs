use mk_domain::{
    AdapterError, Core, FileSource, FolderSource, JobResult, MemberSelection, SourceResolver,
};
use mk_ports::{fake::FakePage, CharBox, DocId, PageGeometry, PageText, Rect};
use std::time::Duration;

pub struct Resolver;

impl SourceResolver for Resolver {
    fn resolve_file(&self, _: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        unreachable!("fixture inputs have no persistent token")
    }
    fn resolve_folder(&self, _: &str) -> Result<Box<dyn FolderSource>, AdapterError> {
        unreachable!("fixture uses individual files")
    }
    fn release(&self, _: &str) {
        unreachable!("fixture inputs have no persistent token")
    }
}

struct Input(&'static str, Option<&'static [u8]>);

impl FileSource for Input {
    fn name(&self) -> String {
        self.0.into()
    }
    fn size(&self) -> Option<i64> {
        None
    }
    fn persistent_token(&self) -> Option<String> {
        None
    }
    fn read(&mut self, _: i32) -> Result<Vec<u8>, AdapterError> {
        Ok(self.1.take().map_or_else(Vec::new, <[u8]>::to_vec))
    }
    fn finish(&mut self) {}
}

pub fn page(text: &str) -> FakePage {
    let rect = Rect {
        x: 0.,
        y: 0.,
        width: 10.,
        height: 20.,
    };
    FakePage {
        geometry: PageGeometry {
            media_box: rect,
            crop_box: rect,
            rotation: 0,
        },
        text: PageText {
            text: text.into(),
            chars: text
                .chars()
                .enumerate()
                .map(|(offset, _)| CharBox {
                    offset,
                    loose_box: rect,
                })
                .collect(),
        },
    }
}

pub async fn result(core: &Core, id: &str) -> JobResult {
    let stream = core.jobs().watch_job(id);
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.next().await.is_some() {}
    })
    .await
    .expect("job did not finish");
    core.jobs().job_result(id).await.unwrap()
}

pub async fn import(
    core: &Core,
    files: &[(&'static str, &'static [u8])],
    group: &str,
) -> Vec<DocId> {
    let job = core
        .documents()
        .import_files(
            files
                .iter()
                .map(|(name, bytes)| Box::new(Input(name, Some(bytes))) as Box<dyn FileSource>)
                .collect(),
            group,
        )
        .await
        .unwrap();
    let JobResult::Import { items } = result(core, &job).await else {
        panic!("expected import result")
    };
    items
        .into_iter()
        .map(|item| item.outcome.doc_id.unwrap())
        .collect()
}

pub fn select(id: &DocId) -> MemberSelection {
    MemberSelection::Document { id: id.clone() }
}
