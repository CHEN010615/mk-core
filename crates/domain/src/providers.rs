use crate::{
    background, documents::valid_name, rag::fits_rag, store, AdapterError, DataChange, Result,
    SecretStore, Shared, Status,
};
use mk_ports::{
    status, CancelToken, ChatApiFormat, ChatEvent, ChatMessage, ChatRequest, ChatRole, Endpoint,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::{
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};
use url::{Host, Url};

pub struct ProviderService(pub(crate) Arc<Shared>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatModel {
    pub id: String,
    pub name: String,
    pub context_window: i32,
    pub max_output: i32,
    pub is_builtin: bool,
    pub fits_rag: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderKind {
    Builtin { vendor: String },
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    pub kind: ProviderKind,
    pub name: String,
    pub api_format: ChatApiFormat,
    pub base_url: String,
    pub has_api_key: bool,
    pub models: Vec<ChatModel>,
}

#[derive(Debug, Clone)]
pub struct CustomProviderInput {
    pub name: String,
    pub api_format: ChatApiFormat,
    pub base_url: String,
}

#[derive(Debug, Clone)]
pub struct ChatModelInput {
    pub name: String,
    pub context_window: Option<i32>,
    pub max_output: Option<i32>,
}

pub struct ConnectionTest {
    pub api_format: ChatApiFormat,
    pub base_url: String,
    pub api_key: Option<String>,
    pub provider_id: Option<String>,
    pub model_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionTestResult {
    pub status: Status,
    pub latency_ms: Option<i32>,
}

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch("
        CREATE TABLE providers (
            id TEXT PRIMARY KEY, vendor TEXT, name TEXT NOT NULL,
            anthropic INTEGER NOT NULL CHECK(anthropic IN (0,1)), base_url TEXT NOT NULL,
            key_linked INTEGER NOT NULL DEFAULT 0 CHECK(key_linked IN (0,1))
        );
        INSERT INTO providers(id, vendor, name, anthropic, base_url) VALUES
            ('provider-openai', 'openai', 'OpenAI', 0, 'https://api.openai.com/v1'),
            ('provider-anthropic', 'anthropic', 'Anthropic', 1, 'https://api.anthropic.com'),
            ('provider-deepseek', 'deepseek', 'DeepSeek', 0, 'https://api.deepseek.com');
        CREATE TABLE chat_models (
            id TEXT PRIMARY KEY, provider TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
            name TEXT NOT NULL, context_window INTEGER NOT NULL CHECK(context_window > 0),
            max_output INTEGER NOT NULL CHECK(max_output > 0), builtin INTEGER NOT NULL CHECK(builtin IN (0,1))
        );
        INSERT INTO chat_models VALUES
            ('gpt-6-luna', 'provider-openai', 'gpt-6-luna', 1050000, 128000, 1),
            ('claude-haiku-5-5', 'provider-anthropic', 'claude-haiku-5-5', 1000000, 128000, 1),
            ('deepseek-flash', 'provider-deepseek', 'deepseek-flash', 1000000, 384000, 1);
        CREATE TABLE provider_settings (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            default_model TEXT REFERENCES chat_models(id) ON DELETE SET NULL,
            acknowledged INTEGER NOT NULL CHECK(acknowledged IN (0,1))
        );
        INSERT INTO provider_settings VALUES (1, NULL, 0);
    ")?;
    Ok(())
}

const PREFIX: &str = "mk.provider.";

fn secret_error(error: AdapterError) -> Status {
    Status::new(match error.code {
        status::SECRET_UNAVAILABLE
        | status::NOT_FOUND
        | status::FILE_UNREADABLE
        | status::FILE_PERMISSION_DENIED
        | status::FILE_NOT_DOWNLOADED => error.code,
        _ => status::INTERNAL,
    })
}

pub(crate) fn cleanup(db: &Connection, secrets: &dyn SecretStore) -> Result<()> {
    let mut linked = db.prepare("SELECT 1 FROM providers WHERE id = ?1 AND key_linked")?;
    for key in secrets.list_keys().map_err(secret_error)? {
        if let Some(id) = key.strip_prefix(PREFIX) {
            if !linked.exists([id])? {
                secrets.delete(&key).map_err(secret_error)?;
            }
        }
    }
    Ok(())
}

fn validate_url(value: &str) -> Result<()> {
    let invalid = || Status::new(status::INVALID_ARGUMENT);
    let url = Url::parse(value).map_err(|_| invalid())?;
    let (scheme, rest) = value.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split_once('/').map_or(rest, |(host, _)| host);
    if !scheme.eq_ignore_ascii_case(url.scheme())
        || authority.is_empty()
        || authority.contains('@')
        || value.contains('\\')
        || value.contains(char::is_whitespace)
        || value.contains(char::is_control)
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    match (url.scheme(), url.host()) {
        ("https", Some(_)) | ("http", Some(Host::Domain("localhost"))) => Ok(()),
        ("http", Some(Host::Ipv4(ip))) if ip == Ipv4Addr::LOCALHOST || ip.is_private() => Ok(()),
        ("http", Some(Host::Ipv6(ip))) if ip.is_unique_local() => Ok(()),
        _ => Err(invalid()),
    }
}

fn validate_key(key: &str) -> Result<()> {
    if key.trim().is_empty() || key.contains(char::is_control) {
        return Err(Status::new(status::INVALID_ARGUMENT));
    }
    Ok(())
}

fn read_model(row: &Row<'_>) -> rusqlite::Result<ChatModel> {
    let context_window = row.get(2)?;
    let max_output = row.get(3)?;
    Ok(ChatModel {
        id: row.get(0)?,
        name: row.get(1)?,
        context_window,
        max_output,
        is_builtin: row.get(4)?,
        fits_rag: fits_rag(context_window, max_output),
    })
}

fn find_model(db: &Connection, provider: &str, id: &str) -> rusqlite::Result<ChatModel> {
    db.query_row(
        "SELECT id, name, context_window, max_output, builtin FROM chat_models
         WHERE provider = ?1 AND id = ?2",
        [provider, id],
        read_model,
    )
}

pub(crate) fn model(db: &Connection, selected: &ModelRef) -> Result<ChatModel> {
    find_model(db, &selected.provider_id, &selected.model_id)
        .optional()?
        .ok_or_else(|| Status::new(status::MODEL_NOT_CONFIGURED))
}

impl ChatModelInput {
    fn values(self, previous: Option<&ChatModel>) -> Result<(String, i32, i32)> {
        let name = valid_name(&self.name)?;
        let (default_window, default_max) = match previous.filter(|m| m.is_builtin) {
            Some(model) => {
                if name != model.name || self.max_output.is_some_and(|max| max != model.max_output)
                {
                    return Err(Status::new(status::NOT_ALLOWED));
                }
                (model.context_window, model.max_output)
            }
            None => (8192, 2048),
        };
        let window = self.context_window.unwrap_or(default_window);
        let max = self.max_output.unwrap_or(default_max);
        if window <= 0 || max <= 0 {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        Ok((name, window, max))
    }
}

pub(crate) fn default_model(db: &Connection) -> Result<Option<ModelRef>> {
    Ok(db.query_row(
        "SELECT m.provider, m.id FROM provider_settings s JOIN chat_models m ON s.default_model = m.id",
        [], |row| Ok(ModelRef { provider_id: row.get(0)?, model_id: row.get(1)? }),
    ).optional()?)
}

pub(crate) fn acknowledged(db: &Connection) -> Result<bool> {
    Ok(
        db.query_row("SELECT acknowledged FROM provider_settings", [], |row| {
            row.get(0)
        })?,
    )
}

fn read_provider(row: &Row<'_>) -> rusqlite::Result<Provider> {
    let kind = match row.get(1)? {
        Some(vendor) => ProviderKind::Builtin { vendor },
        None => ProviderKind::Custom,
    };
    Ok(Provider {
        id: row.get(0)?,
        kind,
        name: row.get(2)?,
        api_format: if row.get(3)? {
            ChatApiFormat::Anthropic
        } else {
            ChatApiFormat::OpenAi
        },
        base_url: row.get(4)?,
        has_api_key: row.get(5)?,
        models: Vec::new(),
    })
}

fn provider(db: &Connection, id: &str) -> Result<Provider> {
    Ok(db.query_row(
        "SELECT id, vendor, name, anthropic, base_url, key_linked FROM providers WHERE id = ?1",
        [id],
        read_provider,
    )?)
}

fn models(db: &Connection, id: &str) -> Result<Vec<ChatModel>> {
    Ok(db
        .prepare(
            "SELECT id, name, context_window, max_output, builtin FROM chat_models
         WHERE provider = ?1 ORDER BY rowid",
        )?
        .query_map([id], read_model)?
        .collect::<rusqlite::Result<_>>()?)
}

// The platform can lose a linked secret independently of the metadata database.
fn refresh_keys(core: &Shared, providers: &mut [Provider]) -> Result<()> {
    if providers.iter().any(|p| p.has_api_key) {
        let keys = core.chat.secrets.list_keys().map_err(secret_error)?;
        for p in providers.iter_mut().filter(|p| p.has_api_key) {
            p.has_api_key = keys.contains(&format!("{PREFIX}{}", p.id));
        }
    }
    Ok(())
}

fn delete_key(core: &Shared, id: &str) -> Result<()> {
    core.chat
        .secrets
        .delete(&format!("{PREFIX}{id}"))
        .map_err(secret_error)
}

fn saved_key(core: &Shared, provider: &Provider) -> Result<String> {
    let missing = || Status::new(status::API_KEY_MISSING);
    if !provider.has_api_key {
        return Err(missing());
    }
    core.chat
        .secrets
        .get(&format!("{PREFIX}{}", provider.id))
        .map_err(secret_error)?
        .ok_or_else(missing)
}

pub(crate) fn endpoint(core: &Shared, selected: &ModelRef) -> Result<Endpoint> {
    let _writes = core.provider_writes.lock().expect("provider mutex");
    let p = {
        let state = core.lock();
        model(&state.db, selected)?;
        provider(&state.db, &selected.provider_id)?
    };
    Ok(Endpoint {
        api_key: saved_key(core, &p)?,
        format: p.api_format,
        base_url: p.base_url,
        timeout: Duration::from_secs(60),
    })
}

impl ProviderService {
    // Keep the destination and its secret paired without holding State across adapter calls.
    async fn serialized<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Arc<Shared>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let core = self.0.clone();
        background(move || {
            let _writes = core.provider_writes.lock().expect("provider mutex");
            work(&core)
        })
        .await
    }

    pub async fn list_providers(&self) -> Result<Vec<Provider>> {
        self.serialized(|core| {
            let mut providers = {
                let state = core.lock();
                let mut providers = state.db.prepare(
                    "SELECT id, vendor, name, anthropic, base_url, key_linked FROM providers ORDER BY rowid",
                )?.query_map([], read_provider)?.collect::<rusqlite::Result<Vec<_>>>()?;
                for p in &mut providers {
                    p.models = models(&state.db, &p.id)?;
                }
                providers
            };
            refresh_keys(core, &mut providers)?;
            Ok(providers)
        })
        .await
    }

    pub async fn create_custom_provider(&self, input: CustomProviderInput) -> Result<Provider> {
        let name = valid_name(&input.name)?;
        validate_url(&input.base_url)?;
        self.0
            .with(move |core, state| {
                let id = store::next_id(&state.db, "provider")?;
                state.db.execute(
                    "INSERT INTO providers(id, name, anthropic, base_url) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        id,
                        name,
                        input.api_format == ChatApiFormat::Anthropic,
                        input.base_url
                    ],
                )?;
                core.change([DataChange::Providers]);
                provider(&state.db, &id)
            })
            .await
    }

    pub async fn update_custom_provider(
        &self,
        id: &str,
        input: CustomProviderInput,
    ) -> Result<Provider> {
        let id = id.to_owned();
        let name = valid_name(&input.name)?;
        validate_url(&input.base_url)?;
        self.serialized(move |core| {
            let mut current = provider(&core.lock().db, &id)?;
            if current.kind != ProviderKind::Custom {
                return Err(Status::new(status::NOT_ALLOWED));
            }
            let unlink = current.has_api_key && current.base_url != input.base_url;
            current.name = name;
            current.api_format = input.api_format;
            current.base_url = input.base_url;
            current.has_api_key &= !unlink;
            refresh_keys(core, std::slice::from_mut(&mut current))?;
            current.models = models(&core.lock().db, &id)?;
            core.lock().db.execute(
                "UPDATE providers SET name = ?1, anthropic = ?2, base_url = ?3, key_linked = ?4 WHERE id = ?5",
                params![current.name, current.api_format == ChatApiFormat::Anthropic, current.base_url, current.has_api_key, id],
            )?;
            core.change([DataChange::Providers]);
            if unlink {
                delete_key(core, &id)?;
            }
            Ok(current)
        }).await
    }

    pub async fn delete_custom_provider(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.serialized(move |core| {
            let current = provider(&core.lock().db, &id)?;
            if current.kind != ProviderKind::Custom {
                return Err(Status::new(status::NOT_ALLOWED));
            }
            core.lock()
                .db
                .execute("DELETE FROM providers WHERE id = ?1", [&id])?;
            core.change([DataChange::Providers]);
            if current.has_api_key {
                delete_key(core, &id)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn set_api_key(&self, id: &str, key: &str) -> Result<()> {
        validate_key(key)?;
        let (id, key) = (id.to_owned(), key.to_owned());
        self.serialized(move |core| {
            let linked = provider(&core.lock().db, &id)?.has_api_key;
            core.chat
                .secrets
                .set(&format!("{PREFIX}{id}"), &key)
                .map_err(secret_error)?;
            if !linked {
                core.lock()
                    .db
                    .execute("UPDATE providers SET key_linked = 1 WHERE id = ?1", [&id])?;
            }
            core.change([DataChange::Providers]);
            Ok(())
        })
        .await
    }

    pub async fn clear_api_key(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.serialized(move |core| {
            let linked = provider(&core.lock().db, &id)?.has_api_key;
            if linked {
                core.lock()
                    .db
                    .execute("UPDATE providers SET key_linked = 0 WHERE id = ?1", [&id])?;
                core.change([DataChange::Providers]);
                delete_key(core, &id)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn add_model(&self, id: &str, input: ChatModelInput) -> Result<ChatModel> {
        let id = id.to_owned();
        let (name, window, max) = input.values(None)?;
        self.serialized(move |core| {
            let state = core.lock();
            let model_id = store::next_id(&state.db, "chat-model")?;
            let model = state.db.query_row(
                "INSERT INTO chat_models(id, provider, name, context_window, max_output, builtin)
                 SELECT ?1, id, ?3, ?4, ?5, 0 FROM providers WHERE id = ?2
                 RETURNING id, name, context_window, max_output, builtin",
                params![model_id, id, name, window, max],
                read_model,
            )?;
            core.change([DataChange::Providers]);
            Ok(model)
        })
        .await
    }

    pub async fn update_model(
        &self,
        id: &str,
        model_id: &str,
        input: ChatModelInput,
    ) -> Result<ChatModel> {
        let (id, model_id) = (id.to_owned(), model_id.to_owned());
        self.serialized(move |core| {
            let state = core.lock();
            let current = find_model(&state.db, &id, &model_id)?;
            let (name, window, max) = input.values(Some(&current))?;
            let model = state.db.query_row(
                "UPDATE chat_models SET name = ?1, context_window = ?2, max_output = ?3 WHERE id = ?4
                 RETURNING id, name, context_window, max_output, builtin",
                params![name, window, max, model_id],
                read_model,
            )?;
            core.change([DataChange::Providers]);
            Ok(model)
        }).await
    }

    pub async fn remove_model(&self, id: &str, model_id: &str) -> Result<()> {
        let (id, model_id) = (id.to_owned(), model_id.to_owned());
        self.serialized(move |core| {
            let state = core.lock();
            let current = find_model(&state.db, &id, &model_id)?;
            if current.is_builtin {
                return Err(Status::new(status::NOT_ALLOWED));
            }
            state
                .db
                .execute("DELETE FROM chat_models WHERE id = ?1", [model_id])?;
            core.change([DataChange::Providers]);
            Ok(())
        })
        .await
    }

    pub async fn default_model(&self) -> Result<Option<ModelRef>> {
        self.0.with(|_, state| default_model(&state.db)).await
    }

    pub async fn set_default_model(&self, selected: ModelRef) -> Result<()> {
        self.0
            .with(move |core, state| {
                model(&state.db, &selected)?;
                state.db.execute(
                    "UPDATE provider_settings SET default_model = ?1",
                    [selected.model_id],
                )?;
                core.change([DataChange::Providers]);
                Ok(())
            })
            .await
    }

    pub async fn privacy_notice_acknowledged(&self) -> Result<bool> {
        self.0.with(|_, state| acknowledged(&state.db)).await
    }

    pub async fn acknowledge_privacy_notice(&self) -> Result<()> {
        self.0
            .with(|core, state| {
                if state.db.execute(
                    "UPDATE provider_settings SET acknowledged = 1 WHERE NOT acknowledged",
                    [],
                )? != 0
                {
                    core.change([DataChange::Providers]);
                }
                Ok(())
            })
            .await
    }

    pub async fn test_connection(&self, mut test: ConnectionTest) -> Result<ConnectionTestResult> {
        validate_url(&test.base_url)?;
        test.model_name = valid_name(&test.model_name)?;
        if let Some(key) = &test.api_key {
            validate_key(key)?;
        }
        let core = self.0.clone();
        background(move || {
            Ok(match probe(&core, test) {
                Ok(ms) => ConnectionTestResult {
                    status: Status::new(status::OK),
                    latency_ms: Some(ms),
                },
                Err(status) => ConnectionTestResult {
                    status,
                    latency_ms: None,
                },
            })
        })
        .await
    }
}

fn probe(core: &Shared, test: ConnectionTest) -> Result<i32> {
    let api_key = match test.api_key {
        Some(key) => key,
        None => {
            let id = test
                .provider_id
                .ok_or_else(|| Status::new(status::API_KEY_MISSING))?;
            let _writes = core.provider_writes.lock().expect("provider mutex");
            let p = provider(&core.lock().db, &id)?;
            if p.base_url != test.base_url {
                return Err(Status::new(status::API_KEY_MISSING));
            }
            saved_key(core, &p)?
        }
    };
    let endpoint = Endpoint {
        format: test.api_format,
        base_url: test.base_url,
        api_key,
        timeout: Duration::from_secs(15),
    };
    let request = ChatRequest {
        model: test.model_name,
        messages: vec![ChatMessage {
            role: ChatRole::User,
            text: "Reply OK.".into(),
        }],
        max_output_tokens: 8,
    };
    let start = Instant::now();
    let mut stream = core
        .chat
        .client
        .stream(&endpoint, request, &CancelToken::new())?;
    loop {
        if let ChatEvent::Finished = stream.next().expect("chat streams have a terminal event")? {
            return i32::try_from(start.elapsed().as_millis())
                .map_err(|_| Status::new(status::INTERNAL));
        }
    }
}
