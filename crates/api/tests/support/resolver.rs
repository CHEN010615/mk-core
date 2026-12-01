use std::sync::Arc;

use mkcore::*;

pub struct Resolver;
impl SourceResolver for Resolver {
    fn resolve_file(&self, _: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        Err(AdapterError::NotFound)
    }
    fn resolve_folder(&self, _: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        Err(AdapterError::NotFound)
    }
    fn release(&self, _: String) {}
}
