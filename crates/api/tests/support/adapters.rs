use mkcore::*;

pub struct Sched;
impl BackgroundScheduler for Sched {
    fn request_run(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
    fn cancel(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
}
