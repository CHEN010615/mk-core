use std::future::{poll_fn, Future};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use mkcore::{JobEvent, JobState, PauseReason};

mod support;

#[tokio::test]
async fn cancelling_job_observation_drains_the_queue_and_leaves_the_job_running() {
    let dir = std::env::temp_dir().join(format!("mk-job-stream-cancel-{}", std::process::id()));
    let core = support::open(dir.to_str().expect("UTF-8 temp directory"), "default").await;
    let jobs = core.jobs();
    let id = jobs.list_jobs().await.expect("list jobs")[0].id.clone();

    let cancelled = jobs.watch_job(id.clone());
    let live = jobs.watch_job(id.clone());
    cancelled.cancel();

    let waiting = jobs.watch_job(id.clone());
    assert!(waiting.next().await.is_some());
    assert!(waiting.next().await.is_some());
    let mut pending = pin!(waiting.next());
    poll_fn(|context| {
        assert!(pending.as_mut().poll(context).is_pending());
        Poll::Ready(())
    })
    .await;
    waiting.cancel();
    assert!(tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .expect("cancel wakes an observer waiting for events")
        .is_none());

    // Let the job send its later events before reading the cancelled stream.
    jobs.enter_foreground().await.expect("resume jobs");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = live.next().await {
            if matches!(
                event,
                JobEvent::StateChanged {
                    state: JobState::Completed
                }
            ) {
                return;
            }
        }
        panic!("job stream ended before completion");
    })
    .await
    .expect("job completes independently of the cancelled observer");
    assert_eq!(
        jobs.get_job(id).await.expect("read completed job").state,
        JobState::Completed
    );

    assert!(matches!(
        cancelled.next().await,
        Some(JobEvent::StateChanged {
            state: JobState::Paused {
                reason: PauseReason::Background
            }
        })
    ));
    assert!(matches!(
        cancelled.next().await,
        Some(JobEvent::ProgressChanged { progress }) if progress.done == 0
    ));
    assert!(cancelled.next().await.is_none());
    assert!(cancelled.next().await.is_none());
}
