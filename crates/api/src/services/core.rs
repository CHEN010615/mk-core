#[derive(uniffi::Object)]
pub struct Core {
    sh: Arc<Shared>,
    documents: Arc<DocumentService>,
    groups: Arc<GroupService>,
    libraries: Arc<VectorLibraryService>,
    search: Arc<SearchService>,
    chats: Arc<ChatService>,
    history: Arc<HistoryService>,
    providers: Arc<ProviderService>,
    embedding_models: Arc<EmbeddingModelService>,
    jobs: Arc<JobService>,
}

impl Core {
    pub fn new(sh: Arc<Shared>) -> Core {
        Core {
            documents: Arc::new(DocumentService { sh: sh.clone() }),
            groups: Arc::new(GroupService { sh: sh.clone() }),
            libraries: Arc::new(VectorLibraryService { sh: sh.clone() }),
            search: Arc::new(SearchService { sh: sh.clone() }),
            chats: Arc::new(ChatService { sh: sh.clone() }),
            history: Arc::new(HistoryService { sh: sh.clone() }),
            providers: Arc::new(ProviderService { sh: sh.clone() }),
            embedding_models: Arc::new(EmbeddingModelService { sh: sh.clone() }),
            jobs: Arc::new(JobService { sh: sh.clone() }),
            sh,
        }
    }
}

#[uniffi::export]
impl Core {
    pub fn documents(&self) -> Arc<DocumentService> {
        self.documents.clone()
    }
    pub fn groups(&self) -> Arc<GroupService> {
        self.groups.clone()
    }
    pub fn libraries(&self) -> Arc<VectorLibraryService> {
        self.libraries.clone()
    }
    pub fn search(&self) -> Arc<SearchService> {
        self.search.clone()
    }
    pub fn chats(&self) -> Arc<ChatService> {
        self.chats.clone()
    }
    pub fn history(&self) -> Arc<HistoryService> {
        self.history.clone()
    }
    pub fn providers(&self) -> Arc<ProviderService> {
        self.providers.clone()
    }
    pub fn embedding_models(&self) -> Arc<EmbeddingModelService> {
        self.embedding_models.clone()
    }
    pub fn jobs(&self) -> Arc<JobService> {
        self.jobs.clone()
    }

    /// 可以多处订阅，每次调用返回一个新的流
    pub fn watch_changes(&self) -> Arc<ChangeStream> {
        Arc::new(ChangeStream {
            rx: AsyncMutex::new(self.sh.subscribe_changes()),
            cancelled: AtomicBool::new(false),
        })
    }
}
