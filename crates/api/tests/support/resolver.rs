use std::sync::Arc;

use mk_ports::status;
use mkcore::*;

pub struct Resolver;
impl SourceResolver for Resolver {
    fn resolve_file(&self, _: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        Err(AdapterError::Failure {
            code: status::NOT_FOUND,
        })
    }
    fn resolve_folder(&self, _: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        Err(AdapterError::Failure {
            code: status::NOT_FOUND,
        })
    }
    fn release(&self, _: String) {}
}
