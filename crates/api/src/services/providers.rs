#[derive(uniffi::Object)]
pub struct ProviderService {
    sh: Arc<Shared>,
}

fn secret_key(id: &str) -> String {
    format!("mk.provider.{id}")
}

#[uniffi::export(async_runtime = "tokio")]
impl ProviderService {
    /// 总是列出全部内置厂商（含未设置 Key 的），自定义的按创建时间排在后面
    pub async fn list_providers(&self) -> CoreResult<Vec<Provider>> {
        let st = self.sh.lock();
        let mut v: Vec<&ProviderRec> = st.providers.iter().collect();
        v.sort_by_key(|p| (matches!(p.kind, ProviderKind::Custom), p.created_at));
        Ok(v.into_iter().map(|p| st.provider(p)).collect())
    }

    pub async fn create_custom_provider(&self, input: CustomProviderInput) -> CoreResult<Provider> {
        let BaseUrl(base_url) = BaseUrl::try_from(input.base_url)?;
        let Name(name) = Name::try_from(input.name)?;
        self.sh.with(|st| {
            let id = st.new_id("provider-custom");
            st.providers.push(ProviderRec {
                id,
                kind: ProviderKind::Custom,
                name,
                api_format: input.api_format,
                base_url,
                has_key: false,
                models: vec![],
                created_at: now_ms(),
            });
            st.dirty.insert(DataChange::Providers);
            Ok(st.provider(st.providers.last().expect("刚加入的厂商必然存在")))
        })
    }

    pub async fn update_custom_provider(
        &self,
        id: String,
        input: CustomProviderInput,
    ) -> CoreResult<Provider> {
        let BaseUrl(base_url) = BaseUrl::try_from(input.base_url)?;
        let Name(name) = Name::try_from(input.name)?;
        self.sh.with(|st| {
            let i = st
                .providers
                .iter()
                .position(|p| p.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            if !matches!(st.providers[i].kind, ProviderKind::Custom) {
                return Err(fail(ErrorCode::NotAllowed, "内置厂商不能修改"));
            }
            let p = &mut st.providers[i];
            p.name = name;
            p.api_format = input.api_format;
            p.base_url = base_url;
            st.dirty.insert(DataChange::Providers);
            Ok(st.provider(&st.providers[i]))
        })
    }

    pub async fn delete_custom_provider(&self, id: String) -> CoreResult<()> {
        {
            let st = self.sh.lock();
            let provider = st
                .providers
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            if !matches!(provider.kind, ProviderKind::Custom) {
                return Err(fail(ErrorCode::NotAllowed, "内置厂商不能删除"));
            }
        }
        let secrets = self.sh.secrets.clone();
        let pid = id.clone();
        blocking(move || secrets.delete(secret_key(&pid)))
            .await
            .map_err(CoreError::from)?;
        self.sh.with(|st| {
            // 等待安全存储时，另一个调用可能已经删除了同一厂商。
            let i = st
                .providers
                .iter()
                .position(|p| p.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            st.providers.remove(i);
            if st
                .default_model
                .as_ref()
                .is_some_and(|m| m.provider_id == id)
            {
                st.default_model = None;
            }
            st.dirty.insert(DataChange::Providers);
            Ok(())
        })
    }

    pub async fn set_api_key(&self, id: String, key: String) -> CoreResult<()> {
        let key = key.trim().to_string();
        if key.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "Key 为空"));
        }
        if !self.sh.lock().providers.iter().any(|p| p.id == id) {
            return Err(fail(ErrorCode::NotFound, "provider"));
        }
        let secrets = self.sh.secrets.clone();
        let pid = id.clone();
        blocking(move || secrets.set(secret_key(&pid), key))
            .await
            .map_err(CoreError::from)?;
        self.sh.with(|st| {
            // 安全存储调用期间厂商可能已删除，成功的密钥操作无需再修改记录。
            if let Some(p) = st.providers.iter_mut().find(|p| p.id == id) {
                p.has_key = true;
            }
            st.dirty.insert(DataChange::Providers);
        });
        Ok(())
    }

    pub async fn clear_api_key(&self, id: String) -> CoreResult<()> {
        if !self.sh.lock().providers.iter().any(|p| p.id == id) {
            return Err(fail(ErrorCode::NotFound, "provider"));
        }
        let secrets = self.sh.secrets.clone();
        let pid = id.clone();
        blocking(move || secrets.delete(secret_key(&pid)))
            .await
            .map_err(CoreError::from)?;
        self.sh.with(|st| {
            // 安全存储调用期间厂商可能已删除，成功的密钥操作无需再修改记录。
            if let Some(p) = st.providers.iter_mut().find(|p| p.id == id) {
                p.has_key = false;
            }
            st.dirty.insert(DataChange::Providers);
        });
        Ok(())
    }

    pub async fn add_model(&self, id: String, input: ChatModelInput) -> CoreResult<ChatModel> {
        let input = ModelInput::try_from(input)?;
        self.sh.with(|st| {
            let mid = st.new_id("model");
            let p = st
                .providers
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            // §11.1 明确规定：新增模型未填写预算时用 8192 / 2048。
            let (ctx, out) = (
                input.context_window.unwrap_or(8192),
                input.max_output.unwrap_or(2048),
            );
            let m = ChatModel {
                id: mid,
                name: input.name.0,
                context_window: ctx,
                max_output: out,
                is_builtin: false,
                fits_rag: ctx - out >= 6000,
            };
            p.models.push(m.clone());
            st.dirty.insert(DataChange::Providers);
            Ok(m)
        })
    }

    pub async fn update_model(
        &self,
        id: String,
        model_id: String,
        input: ChatModelInput,
    ) -> CoreResult<ChatModel> {
        let input = ModelInput::try_from(input)?;
        self.sh.with(|st| {
            let p = st
                .providers
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            let m = p
                .models
                .iter_mut()
                .find(|m| m.id == model_id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "model"))?;
            if !m.is_builtin {
                m.name = input.name.0;
            }
            if let Some(c) = input.context_window {
                m.context_window = c;
            }
            if let Some(o) = input.max_output {
                m.max_output = o;
            }
            m.fits_rag = m.context_window - m.max_output >= 6000;
            let m = m.clone();
            st.dirty.insert(DataChange::Providers);
            Ok(m)
        })
    }

    pub async fn remove_model(&self, id: String, model_id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let p = st
                .providers
                .iter_mut()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            let i = p
                .models
                .iter()
                .position(|m| m.id == model_id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "model"))?;
            if p.models[i].is_builtin {
                return Err(fail(ErrorCode::NotAllowed, "内置厂商预置的模型不能删除"));
            }
            p.models.remove(i);
            if st
                .default_model
                .as_ref()
                .is_some_and(|m| m.provider_id == id && m.model_id == model_id)
            {
                st.default_model = None;
            }
            st.dirty.insert(DataChange::Providers);
            Ok(())
        })
    }

    /// 不需要先保存；连接本身的失败放在结果里，只有参数不合法时才抛出
    pub async fn test_connection(&self, test: ConnectionTest) -> CoreResult<ConnectionTestResult> {
        let _base_url = BaseUrl::try_from(test.base_url)?;
        let Name(model_name) = Name::try_from(test.model_name)?;
        let has_key = test.api_key.as_ref().is_some_and(|k| !k.trim().is_empty())
            || test.provider_id.as_ref().is_some_and(|id| {
                self.sh
                    .lock()
                    .providers
                    .iter()
                    .any(|p| &p.id == id && p.has_key)
            });
        tokio::time::sleep(Duration::from_millis(300).div_f32(self.sh.speed)).await;
        let error = if !has_key {
            Some(ErrorInfo::new(ErrorCode::ApiKeyMissing, "没有 API Key"))
        } else if self.sh.errors_scenario {
            crate::fake_errors::connection(&model_name)
        } else {
            None
        };
        if let Some(error) = error {
            return Ok(ConnectionTestResult {
                ok: false,
                error: Some(error),
                latency_ms: None,
            });
        }
        Ok(ConnectionTestResult {
            ok: true,
            error: None,
            latency_ms: Some(120),
        })
    }

    pub async fn default_model(&self) -> CoreResult<Option<ModelRef>> {
        Ok(self.sh.lock().default_model.clone())
    }

    pub async fn set_default_model(&self, model: ModelRef) -> CoreResult<()> {
        self.sh.with(|st| {
            if !st.providers.iter().any(|p| {
                p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)
            }) {
                return Err(fail(ErrorCode::ModelNotConfigured, "模型不存在"));
            }
            st.default_model = Some(model);
            st.dirty.insert(DataChange::Providers);
            Ok(())
        })
    }

    pub async fn privacy_notice_acknowledged(&self) -> CoreResult<bool> {
        Ok(self.sh.lock().privacy_ack)
    }

    pub async fn acknowledge_privacy_notice(&self) -> CoreResult<()> {
        self.sh.lock().privacy_ack = true;
        Ok(())
    }
}
