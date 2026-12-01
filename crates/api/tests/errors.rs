mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mkcore::*;
use support::open;

struct Pdf {
    name: &'static str,
    bytes: Mutex<Vec<u8>>,
}

impl FileSource for Pdf {
    fn name(&self) -> String {
        self.name.into()
    }

    fn size(&self) -> Option<i64> {
        None
    }

    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        let mut bytes = self.bytes.lock().unwrap();
        let end = bytes.len().min(max_len as usize);
        Ok(bytes.drain(..end).collect())
    }

    fn persistent_token(&self) -> Option<String> {
        None
    }

    fn close(&self) {}
}

async fn import_pdf(core: &Core, name: &'static str) -> ImportOutcome {
    let source = Arc::new(Pdf {
        name,
        bytes: Mutex::new(b"%PDF-1.4 fake input".to_vec()),
    });
    let jobs = core.jobs();
    let id = core
        .documents()
        .import_files(vec![source], "group-default".into())
        .await
        .unwrap();
    let events = jobs.watch_job(id.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        while events.next().await.is_some() {}
    })
    .await
    .expect("import job must finish");
    let JobResult::Import { mut items } = jobs.job_result(id).await.unwrap() else {
        panic!("expected import result");
    };
    assert_eq!(items.len(), 1);
    items.remove(0).outcome
}

#[tokio::test]
async fn errors_scenario_reports_pdf_failures_in_import_results() {
    let core = open("/tmp/mk-a3-errors-pdf", "errors").await;
    core.jobs().enter_foreground().await.unwrap();
    for (name, expected) in [
        ("fake-encrypted.pdf", ErrorCode::PdfEncrypted),
        ("fake-corrupted.pdf", ErrorCode::PdfCorrupted),
        ("fake-no-text.pdf", ErrorCode::PdfNoText),
    ] {
        let outcome = import_pdf(&core, name).await;
        let ImportOutcome::Failed { error } = outcome else {
            panic!("expected {expected:?}, got {outcome:?}");
        };
        assert_eq!(error.code, expected);
        assert!(!error.retryable);
    }

    let core = open("/tmp/mk-a3-empty-pdf", "empty").await;
    core.jobs().enter_foreground().await.unwrap();
    assert!(matches!(
        import_pdf(&core, "fake-encrypted.pdf").await,
        ImportOutcome::Imported { .. }
    ));
}

fn connection(model_name: &str) -> ConnectionTest {
    ConnectionTest {
        api_format: ApiFormat::OpenAi,
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("fake-key".into()),
        provider_id: None,
        model_name: model_name.into(),
    }
}

#[tokio::test]
async fn errors_scenario_reports_connection_failures_without_network() {
    let core = open("/tmp/mk-a3-errors-connection", "errors").await;
    let providers = core.providers();
    for (model, code) in [
        ("fake-api-key-invalid", ErrorCode::ApiKeyInvalid),
        ("fake-rate-limited", ErrorCode::RateLimited),
        ("fake-model-not-found", ErrorCode::ProviderModelNotFound),
        ("fake-content-rejected", ErrorCode::ContentRejected),
        ("fake-provider-unavailable", ErrorCode::ProviderUnavailable),
        ("fake-provider-error", ErrorCode::ProviderError),
        ("fake-network-unavailable", ErrorCode::NetworkUnavailable),
        ("fake-network-timeout", ErrorCode::NetworkTimeout),
        ("fake-network-interrupted", ErrorCode::NetworkInterrupted),
        ("fake-tls-error", ErrorCode::TlsError),
    ] {
        let result = providers.test_connection(connection(model)).await.unwrap();
        assert!(!result.ok, "{model} unexpectedly passed");
        assert!(result.latency_ms.is_none());
        let error = result.error.unwrap();
        assert_eq!(error.code, code);
        assert_eq!(error.retryable, code.retryable());
        assert!(!error.detail.contains("fake-key"));
    }
    assert!(
        providers
            .test_connection(connection("normal-model"))
            .await
            .unwrap()
            .ok
    );

    let core = open("/tmp/mk-a3-default-connection", "default").await;
    assert!(
        core.providers()
            .test_connection(connection("fake-rate-limited"))
            .await
            .unwrap()
            .ok
    );
}
