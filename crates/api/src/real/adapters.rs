use crate::{AdapterError, FileSource, FolderSource, SourceResolver};
use mk_domain as d;
use std::sync::Arc;

type Result<T> = std::result::Result<T, d::AdapterError>;

impl From<AdapterError> for d::AdapterError {
    fn from(AdapterError::Failure { code }: AdapterError) -> Self {
        Self { code }
    }
}

struct File(Arc<dyn FileSource>);
struct Folder(Arc<dyn FolderSource>);
pub(super) struct Resolver(pub Arc<dyn SourceResolver>);

pub(crate) fn file(source: Arc<dyn FileSource>) -> Box<dyn d::FileSource> {
    Box::new(File(source))
}

pub(crate) fn folder(source: Arc<dyn FolderSource>) -> Box<dyn d::FolderSource> {
    Box::new(Folder(source))
}

impl d::FileSource for File {
    fn name(&self) -> String {
        self.0.name()
    }
    fn size(&self) -> Option<i64> {
        self.0.size()
    }
    fn read(&mut self, max_len: i32) -> Result<Vec<u8>> {
        Ok(self.0.read(max_len)?)
    }
    fn persistent_token(&self) -> Option<String> {
        self.0.persistent_token()
    }
    fn finish(&mut self) {
        self.0.finish()
    }
}

impl d::FolderSource for Folder {
    fn name(&self) -> String {
        self.0.name()
    }
    fn list_entries(&mut self) -> Result<Vec<d::FolderEntry>> {
        Ok(self
            .0
            .list_entries()?
            .into_iter()
            .map(|e| d::FolderEntry {
                relative_path: e.relative_path,
                size: e.size,
            })
            .collect())
    }
    fn open_file(&mut self, relative_path: &str) -> Result<Box<dyn d::FileSource>> {
        Ok(file(self.0.open_file(relative_path.to_owned())?))
    }
    fn persistent_token(&self) -> Option<String> {
        self.0.persistent_token()
    }
    fn finish(&mut self) {
        self.0.finish()
    }
}

impl d::SourceResolver for Resolver {
    fn resolve_file(&self, token: &str) -> Result<Box<dyn d::FileSource>> {
        Ok(file(self.0.resolve_file(token.to_owned())?))
    }
    fn resolve_folder(&self, token: &str) -> Result<Box<dyn d::FolderSource>> {
        Ok(folder(self.0.resolve_folder(token.to_owned())?))
    }
    fn release(&self, token: &str) {
        self.0.release(token.to_owned());
    }
}
