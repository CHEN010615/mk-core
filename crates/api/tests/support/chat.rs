use mkcore::{ApiFormat, ChatConfig, ChatTarget, ModelRef};

pub fn chat_config() -> ChatConfig {
    ChatConfig {
        model_ref: ModelRef {
            provider_id: "app-provider".into(),
            model_id: "local-id".into(),
        },
        target: ChatTarget {
            api_format: ApiFormat::OpenAi,
            base_url: "https://example.invalid/v1".into(),
            model_name: "demo-chat".into(),
        },
        context_window: 8192,
        max_output: 2048,
    }
}
