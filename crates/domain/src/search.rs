use crate::{background, jobs::check_cancel, switching::ProfileLease, types::*, Shared};
use mk_ports::{status, CancelToken, DocId, DocSet, HitKind, IndexHit};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub struct SearchService(pub(crate) Arc<Shared>);

struct Request {
    core: Arc<Shared>,
    query: String,
    k: usize,
    all: DocSet,
    ready: DocSet,
    cancel: CancelToken,
}

struct CancelOnDrop(CancelToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl SearchService {
    pub async fn search(&self, library_id: &str, query: &str, limit: i32) -> Result<SearchResult> {
        if !(1..=100).contains(&limit) || query.trim().is_empty() {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        let cancel = CancelOnDrop(CancelToken::new());
        let results = self
            .retrieve(
                library_id.to_owned(),
                query.to_owned(),
                limit,
                cancel.0.clone(),
            )
            .await?;
        self.0
            .with(move |core, state| {
                let request = results.request.clone();
                let library_name = results.library_name.clone();
                let (hits, coverage) = results.resolve(&state.db)?;
                let search_id = crate::history::save(
                    &mut state.db,
                    &library_name,
                    &request.query,
                    &hits,
                    &request.cancel,
                )?;
                core.change([DataChange::History]);
                Ok(SearchResult {
                    search_id,
                    query: request.query.clone(),
                    hits,
                    coverage,
                })
            })
            .await
    }

    pub(crate) async fn retrieve(
        &self,
        id: String,
        query: String,
        limit: i32,
        token: CancelToken,
    ) -> Result<Retrieval> {
        let (request, lease, library_name) = self.0
            .with(move |core, state| {
                let library_name: String = state.db.query_row(
                    "SELECT name FROM libraries WHERE id = ?1", [&id], |row| row.get(0),
                )?;
                let mut all = DocSet::default();
                let mut ready = DocSet::default();
                {
                    let mut stmt = state.db.prepare(
                        "SELECT m.doc, d.code FROM library_members m JOIN document_info d ON d.id = m.doc
                         WHERE m.library_id = ?1",
                    )?;
                    let mut rows = stmt.query([id])?;
                    while let Some(row) = rows.next()? {
                        let doc = DocId(row.get(0)?);
                        if row.get::<_, Option<u32>>(1)? == Some(status::OK) {
                            ready.0.insert(doc.clone());
                        }
                        all.0.insert(doc);
                    }
                }
                if all.0.is_empty() {
                    return Err(Status::new(status::LIBRARY_EMPTY));
                }
                let request = Arc::new(Request {
                    core: core.clone(),
                    query,
                    k: (limit as usize).max(50),
                    all,
                    ready,
                    cancel: token,
                });
                Ok((request, core.profile_lease(state), library_name))
            })
            .await?;
        let (lexical, semantic) =
            tokio::try_join!(request.clone().lexical(), request.clone().semantic(lease))?;
        let used_semantic = semantic.is_some();
        let ranked = fuse(&request.query, lexical, semantic);
        Ok(Retrieval {
            request,
            library_name,
            used_semantic,
            ranked,
            limit,
        })
    }
}

pub(crate) struct Retrieval {
    request: Arc<Request>,
    library_name: String,
    used_semantic: bool,
    ranked: Vec<Candidate>,
    limit: i32,
}

impl Retrieval {
    pub(crate) fn resolve(self, db: &rusqlite::Connection) -> Result<(Vec<Hit>, SearchCoverage)> {
        let Self {
            request,
            used_semantic,
            ranked,
            limit,
            ..
        } = self;
        check_cancel(&request.cancel)?;
        // Membership is frozen at submission, but deletion must win even for non-hits.
        let mut deleted = BTreeSet::new();
        {
            let mut live = db.prepare("SELECT EXISTS(SELECT 1 FROM live_documents WHERE id=?1)")?;
            for doc in &request.all.0 {
                check_cancel(&request.cancel)?;
                if !live.query_row([&doc.0], |row| row.get::<_, bool>(0))? {
                    deleted.insert(doc.clone());
                }
            }
        }
        let coverage = SearchCoverage {
            total_docs: (request.all.0.len() - deleted.len()) as i32,
            semantic_docs: if used_semantic {
                request.ready.0.difference(&deleted).count() as i32
            } else {
                0
            },
        };
        let hits = ranked
            .into_iter()
            .filter(|candidate| !deleted.contains(&candidate.hit.chunk.doc_id))
            .take(limit as usize)
            .map(|candidate| candidate.into_hit(db))
            .collect::<Result<Vec<_>>>()?;
        Ok((hits, coverage))
    }
}

impl Request {
    async fn worker(&self) -> tokio::sync::OwnedSemaphorePermit {
        self.core
            .capacity
            .clone()
            .acquire_owned()
            .await
            .expect("domain capacity stays open")
    }

    async fn lexical(self: Arc<Self>) -> Result<Vec<IndexHit>> {
        let waiting = self.core.waiting_searches.subscribe();
        let operation = self.worker().await;
        drop(waiting);
        background(move || {
            let _operation = operation;
            check_cancel(&self.cancel)?;
            Ok(self
                .core
                .index
                .search_lexical(&self.query, self.k, &self.all, &self.cancel)?)
        })
        .await
    }

    async fn semantic(self: Arc<Self>, lease: ProfileLease) -> Result<Option<Vec<IndexHit>>> {
        if self.ready.0.is_empty() {
            return Ok(None);
        }
        // A queued batch must still yield while this query is waiting for inference.
        let waiting = self.core.waiting_searches.subscribe();
        let operation = self.worker().await;
        let inference = self.core.inference.clone().lock_owned().await;
        drop(waiting);
        background(move || {
            let _operation = operation;
            check_cancel(&self.cancel)?;
            if self.core.lock().background {
                return Err(Status::new(status::CANCELLED));
            }
            let embedder = match self.core.models.load(&self.core, lease.model()) {
                Ok(embedder) => embedder,
                Err(e)
                    if matches!(
                        e.code,
                        status::MODEL_NOT_DOWNLOADED
                            | status::EMBEDDING_FAILED
                            | status::OUT_OF_MEMORY
                            | status::MODEL_CHECKSUM_MISMATCH
                            | status::FILE_UNREADABLE
                    ) =>
                {
                    return Ok(None)
                }
                Err(e) => return Err(e),
            };
            let profile = &self.core.models.entry(lease.model()).descriptor.profile;
            check_cancel(&self.cancel)?;
            if embedder.count_tokens(&self.query) > profile.max_tokens as usize {
                return Ok(None);
            }
            check_cancel(&self.cancel)?;
            if self.core.lock().background {
                return Err(Status::new(status::CANCELLED));
            }
            let vector = embedder.embed_query(&self.query, &self.cancel)?;
            drop(embedder);
            drop(inference);
            Ok(Some(self.core.index.search_vector(
                profile,
                &vector,
                self.k,
                &self.ready,
                &self.cancel,
            )?))
        })
        .await
    }
}

struct Candidate {
    hit: IndexHit,
    kind: MatchKind,
    score: f64,
}

fn weak_english_match(query: &str, lexical: &[IndexHit]) -> bool {
    if !query.is_ascii() || query.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let words = query
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|word| !word.is_empty())
        .count();
    words >= 4 && lexical.iter().all(|hit| hit.matches.len() * 2 < words)
}

fn fuse(query: &str, lexical: Vec<IndexHit>, semantic: Option<Vec<IndexHit>>) -> Vec<Candidate> {
    const K: usize = 60;
    let query = query.trim();
    let identifier = lexical.len() == 1
        && query.bytes().all(|b| b.is_ascii_alphanumeric())
        && query.bytes().any(|b| b.is_ascii_digit())
        && query.bytes().any(|b| b.is_ascii_alphabetic());
    let semantic_first = semantic
        .as_ref()
        .and_then(|hits| hits.first())
        .filter(|_| !lexical.is_empty() && weak_english_match(query, &lexical))
        .map(|hit| hit.chunk.id.clone());
    let mut by_chunk = BTreeMap::new();
    // Lexical hits enter first so a duplicate keeps the original highlight ranges.
    for route in std::iter::once(lexical).chain(semantic) {
        for (i, hit) in route.into_iter().enumerate() {
            let score = 1.0 / (K + i + 1) as f64;
            let kind = match hit.kind {
                HitKind::Lexical => MatchKind::Lexical,
                HitKind::Vector => MatchKind::Semantic,
            };
            by_chunk
                .entry(hit.chunk.id.clone())
                .and_modify(|entry: &mut Candidate| {
                    entry.score += score;
                    entry.kind = MatchKind::Both;
                })
                .or_insert(Candidate { hit, kind, score });
        }
    }
    let mut ranked: Vec<_> = by_chunk.into_values().collect();
    // A single whole-word code wins a tie. Otherwise keep the stable ChunkId order.
    let exact = |c: &Candidate| identifier && c.kind == MatchKind::Lexical;
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| exact(b).cmp(&exact(a)))
    });
    // A Both hit already received two votes. Rescue only semantic-only winners
    // within the original top ten, before applying the caller's limit.
    if let Some(id) = semantic_first {
        if let Some(i @ 1..) = ranked
            .iter()
            .take(10)
            .position(|c| c.kind == MatchKind::Semantic && c.hit.chunk.id == id)
        {
            ranked[i].score += 1.0 / (K + 1) as f64;
            ranked[..=i].rotate_right(1);
        }
    }
    ranked
}

impl Candidate {
    fn into_hit(self, db: &rusqlite::Connection) -> Result<Hit> {
        let chunk = self.hit.chunk;
        let mut page = db.prepare_cached(
            "SELECT d.name, p.crop, p.rotation FROM pages p JOIN live_documents d ON d.id = p.doc
             WHERE p.doc = ?1 AND p.page = ?2",
        )?;
        let (doc_name, crop, rotation): (String, String, u16) = page
            .query_row(rusqlite::params![chunk.doc_id.0, chunk.page], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        let [x, y, width, height] = serde_json::from_str::<[f32; 4]>(&crop)
            .map_err(|_| Status::new(status::STORAGE_CORRUPTED))?;
        let crop_box = PdfRect {
            x,
            y,
            width,
            height,
        };
        let rects: Vec<_> = chunk.line_rects.into_iter().map(PdfRect::from).collect();
        let display_rects = rects
            .iter()
            .filter_map(|rect| display_rect(*rect, crop_box, rotation).transpose())
            .collect::<Result<_>>()?;
        Ok(Hit {
            doc_id: chunk.doc_id,
            doc_name,
            snippet: chunk.text,
            highlights: self.hit.matches,
            location: Location {
                page: chunk.page,
                rects,
                crop_box,
                rotation,
                display_rects,
            },
            score: self.score as f32,
            matched_by: self.kind,
        })
    }
}

fn display_rect(rect: PdfRect, crop: PdfRect, rotation: u16) -> Result<Option<PdfRect>> {
    let left = rect.x.max(crop.x);
    let bottom = rect.y.max(crop.y);
    let right = (rect.x + rect.width).min(crop.x + crop.width);
    let top = (rect.y + rect.height).min(crop.y + crop.height);
    let (w, h) = (right - left, top - bottom);
    if w <= 0. || h <= 0. {
        return Ok(None);
    }
    let (x, y) = (left - crop.x, bottom - crop.y);
    let (cw, ch) = (crop.width, crop.height);
    // Subtract the clipped edges directly so a shared fractional edge maps to zero.
    let (from_right, from_top) = (crop.x + cw - right, crop.y + ch - top);
    let (x, y, w, h, width, height) = match rotation {
        0 => (x, from_top, w, h, cw, ch),
        90 => (y, x, h, w, ch, cw),
        180 => (from_right, y, w, h, cw, ch),
        270 => (from_top, from_right, h, w, ch, cw),
        _ => return Err(Status::new(status::STORAGE_CORRUPTED)),
    };
    Ok(Some(PdfRect {
        x: x / width,
        y: y / height,
        width: w / width,
        height: h / height,
    }))
}
