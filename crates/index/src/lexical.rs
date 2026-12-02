use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use mk_ports::{CancelToken, DocId, DocSet, HitKind, IndexHit, PortError, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

use unicode_normalization::char::{
    canonical_combining_class, decompose_canonical, decompose_compatible, is_combining_mark,
};
use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};

use crate::storage::{check, chunk_by_rowid, sql, TopHits};

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Kind {
    Word,
    Cjk,
}

type Frequencies = HashMap<(Kind, String), usize>;

struct Token {
    kind: Kind,
    span: Range<usize>,
}

fn tokens(text: &[char]) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut current: Option<usize> = None;
    for (pos, &ch) in text.iter().enumerate() {
        if is_combining_mark(ch) {
            if let Some(i) = current {
                tokens[i].span.end = pos + 1;
            }
            continue;
        }
        if !ch.is_alphanumeric() {
            current = None;
            continue;
        }
        let cjk = ch.script_extension().iter().any(|script| {
            matches!(
                script,
                Script::Han | Script::Hiragana | Script::Katakana | Script::Hangul
            )
        });
        let kind = if cjk { Kind::Cjk } else { Kind::Word };
        if let Some(i) = current.filter(|&i| tokens[i].kind == kind) {
            tokens[i].span.end = pos + 1;
        } else {
            current = Some(tokens.len());
            tokens.push(Token {
                kind,
                span: pos..pos + 1,
            });
        }
    }
    tokens
}

fn lower(text: &str) -> Vec<char> {
    text.nfkc()
        .collect::<String>()
        .to_lowercase()
        .chars()
        .collect()
}

pub(crate) fn index_terms(text: &str) -> (String, Frequencies, usize, usize) {
    let normalized = lower(text);
    let mut cjk = String::new();
    let mut terms = Frequencies::new();
    let mut exact_len = 0;
    let mut cjk_chars = 0;
    for token in tokens(&normalized) {
        let text = &normalized[token.span];
        if token.kind == Kind::Cjk {
            cjk.extend(text);
            cjk.push(' ');
            cjk_chars += text.len() + 1;
            for width in 1..=3 {
                for term in text.windows(width) {
                    *terms.entry((Kind::Cjk, term.iter().collect())).or_default() += 1;
                    exact_len += usize::from(width < 3);
                }
            }
        } else {
            *terms
                .entry((Kind::Word, text.iter().collect()))
                .or_default() += 1;
            exact_len += 1;
        }
    }
    // FTS5 counts all windows, including the separators between CJK runs.
    (cjk, terms, exact_len, cjk_chars.saturating_sub(2))
}

pub(crate) type Terms = BTreeSet<(Kind, Vec<char>)>;

pub(crate) fn query_terms(query: &str) -> Terms {
    let normalized = lower(query);
    let mut terms = Terms::new();
    for token in tokens(&normalized) {
        let text = &normalized[token.span];
        if token.kind == Kind::Cjk && text.len() >= 3 {
            terms.extend(text.windows(3).map(|term| (Kind::Cjk, term.to_vec())));
        } else {
            terms.insert((token.kind, text.to_vec()));
        }
    }
    terms
}

fn decomposition_offsets(text: &str, compatibility: bool) -> impl Iterator<Item = usize> {
    let mut scalars = Vec::new();
    for (offset, ch) in text.chars().enumerate() {
        let add = |part| scalars.push((canonical_combining_class(part), offset));
        if compatibility {
            decompose_compatible(ch, add);
        } else {
            decompose_canonical(ch, add);
        }
    }
    // Canonical order reorders non-starters and preserves order at equal classes.
    for run in scalars.chunk_by_mut(|left, right| left.0 != 0 && right.0 != 0) {
        run.sort_by_key(|&(class, _)| class);
    }
    scalars.into_iter().map(|(_, offset)| offset)
}

fn normalize_with_sources(text: &str) -> (Vec<char>, Vec<Range<usize>>) {
    let normalized: String = text.nfkc().collect();
    let mut sources = vec![None; normalized.chars().count()];
    // NFKD(original) and NFD(normalized) align in canonical order.
    for (source, target) in
        decomposition_offsets(text, true).zip(decomposition_offsets(&normalized, false))
    {
        let range = sources[target].get_or_insert(source..source + 1);
        range.start = range.start.min(source);
        range.end = range.end.max(source + 1);
    }
    // Whole-string lowercase implements contextual sigma. Scalar lowercase gives
    // the same expansion width, so the values need not be computed twice.
    let offsets = normalized
        .chars()
        .zip(sources)
        .flat_map(|(ch, source)| {
            let source = source.expect("each normalized scalar has a source");
            ch.to_lowercase().map(move |_| source.clone())
        })
        .collect();
    (normalized.to_lowercase().chars().collect(), offsets)
}

fn matches(text: &str, terms: &Terms) -> Vec<Range<usize>> {
    let (normalized, sources) = normalize_with_sources(text);
    let mut hits = Vec::new();
    for token in tokens(&normalized) {
        let text = &normalized[token.span.clone()];
        for (kind, term) in terms {
            if *kind != token.kind || (*kind == Kind::Word && text.len() != term.len()) {
                continue;
            }
            for (offset, window) in text.windows(term.len()).enumerate() {
                if window == term {
                    let start = token.span.start + offset;
                    let ranges = &sources[start..start + term.len()];
                    hits.push(ranges.iter().fold(ranges[0].clone(), |range, next| {
                        range.start.min(next.start)..range.end.max(next.end)
                    }));
                }
            }
        }
    }
    hits.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in hits {
        match merged.last_mut() {
            Some(previous) if range.start <= previous.end => {
                previous.end = previous.end.max(range.end);
            }
            _ => merged.push(range),
        }
    }
    merged
}

struct Candidate {
    rowid: i64,
    exact_norm: f64,
    trigram_norm: f64,
    rank: Rank,
}

fn posting_blob<'row>(row: &'row Row<'_>) -> Result<&'row [u8]> {
    sql(row.get_ref(1))?
        .as_blob()
        .map_err(|_| PortError::StorageCorrupted)
}

fn scope(
    db: &Connection,
    docs: &DocSet,
    corpus: &Corpus,
    cancel: &CancelToken,
) -> Result<HashMap<i64, Vec<Candidate>>> {
    let mut scope = HashMap::new();
    let mut stmt =
        sql(db.prepare_cached("SELECT doc_key, lexical_metadata FROM documents WHERE doc_id=?1"))?;
    for (i, doc) in docs.0.iter().enumerate() {
        if i % 512 == 0 {
            check(cancel)?;
        }
        let mut rows = sql(stmt.query([&doc.0]))?;
        if let Some(row) = sql(rows.next())? {
            let bytes = posting_blob(row)?;
            let (records, extra) = bytes.as_chunks::<16>();
            if !extra.is_empty() {
                return Err(PortError::StorageCorrupted);
            }
            let mut candidates = Vec::with_capacity(records.len());
            for batch in records.chunks(4096) {
                check(cancel)?;
                candidates.extend(batch.iter().map(|record| Candidate {
                    rowid: i64::from_le_bytes(record[..8].try_into().expect("rowid width")),
                    exact_norm: bm25_norm(&record[8..12], corpus.exact_average),
                    trigram_norm: bm25_norm(&record[12..], corpus.trigram_average),
                    rank: Rank::default(),
                }));
            }
            scope.insert(sql(row.get(0))?, candidates);
        }
    }
    Ok(scope)
}

fn bm25_norm(length: &[u8], average: f64) -> f64 {
    let length = f64::from(u32::from_le_bytes(length.try_into().expect("length width")));
    1.2 * (0.25 + 0.75 * length / average)
}

#[derive(Default)]
struct Rank {
    terms: usize,
    bm25: f64,
}

impl Rank {
    fn add(&mut self, bm25: f64) {
        self.terms += 1;
        self.bm25 += bm25;
    }

    fn score(&self) -> f64 {
        // Bound the secondary score so a one-term lead always wins.
        self.terms as f64 + 0.5 * self.bm25 / (1.0 + self.bm25)
    }
}

struct Corpus {
    chunks: f64,
    exact_average: f64,
    trigram_average: f64,
}

impl Corpus {
    fn read(db: &Connection) -> Result<Self> {
        let (chunks, exact_length, trigram_length): (f64, f64, f64) = sql(db.query_row(
            "SELECT chunk_count, exact_len, trigram_len FROM lexical_stats",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ))?;
        Ok(Self {
            chunks,
            exact_average: exact_length / chunks,
            trigram_average: trigram_length / chunks,
        })
    }

    fn idf(&self, df: u64, trigram: bool) -> f64 {
        let df = df as f64;
        // Preserve the exact index and FTS5 IDF floors.
        let idf = ((self.chunks - df + 0.5) / (df + 0.5)).ln();
        if !trigram {
            idf.max(1e-6)
        } else if idf <= 0.0 {
            1e-6
        } else {
            idf
        }
    }
}

fn search_sparse_trigram(
    db: &Connection,
    term: &str,
    k: usize,
    docs: &DocSet,
    cancel: &CancelToken,
) -> Result<TopHits> {
    let literal = format!("\"{}\"", term.replace('"', "\"\""));
    let mut stmt = sql(db.prepare_cached(
        "SELECT f.rowid, d.doc_id, -bm25(cjk_fts)
         FROM cjk_fts f JOIN chunks c ON c.rowid=f.rowid JOIN documents d USING(doc_key)
         WHERE cjk_fts MATCH ?1",
    ))?;
    let mut rows = sql(stmt.query([literal]))?;
    let mut top = TopHits::new(k);
    while let Some(row) = sql(rows.next())? {
        check(cancel)?;
        if docs.0.contains(&DocId(sql(row.get(1))?)) {
            let bm25 = sql(row.get(2))?;
            top.push(sql(row.get(0))?, Rank { terms: 1, bm25 }.score());
        }
    }
    Ok(top)
}

pub(crate) fn search(
    db: &Connection,
    terms: &Terms,
    k: usize,
    docs: &DocSet,
    cancel: &CancelToken,
) -> Result<Vec<IndexHit>> {
    let corpus = Corpus::read(db)?;
    // Per-term corpus counts avoid reading posting pages to compute IDF.
    let mut df = sql(
        db.prepare_cached("SELECT chunk_count FROM lexical_term_stats WHERE kind=?1 AND term=?2")
    )?;
    let mut postings = sql(db.prepare_cached(
        "SELECT doc_key, postings, posting_count FROM lexical_postings WHERE kind=?1 AND term=?2",
    ))?;
    let mut candidates = None;
    for (kind, scalars) in terms {
        check(cancel)?;
        let term: String = scalars.iter().collect();
        let key = params![*kind as i64, term];
        let Some(frequency): Option<u64> = sql(df.query_row(key, |r| r.get(0)).optional())? else {
            continue;
        };
        let trigram = *kind == Kind::Cjk && scalars.len() == 3;
        if trigram && terms.len() == 1 && frequency <= k as u64 {
            // A sparse FTS5 lookup can return all hits without loading scope metadata.
            let top = search_sparse_trigram(db, &term, k, docs, cancel)?;
            return finish(db, terms, docs, top, cancel);
        }
        let candidates = match &mut candidates {
            Some(candidates) => candidates,
            slot => slot.insert(scope(db, docs, &corpus, cancel)?),
        };
        let idf = corpus.idf(frequency, trigram);
        if candidates.is_empty() {
            break;
        }
        let mut rows = sql(postings.query(key))?;
        while let Some(row) = sql(rows.next())? {
            if let Some(chunks) = candidates.get_mut(&sql(row.get::<_, i64>(0))?) {
                check(cancel)?;
                let bytes = posting_blob(row)?;
                let count: usize = sql(row.get(2))?;
                let mut score = |ordinal: u32, frequency: u32| -> Result<()> {
                    let tf = f64::from(frequency);
                    let chunk = chunks
                        .get_mut(ordinal as usize)
                        .ok_or(PortError::StorageCorrupted)?;
                    let bm25 = if trigram {
                        idf * (tf * 2.2 / (tf + chunk.trigram_norm))
                    } else {
                        idf * tf * 2.2 / (tf + chunk.exact_norm)
                    };
                    chunk.rank.add(bm25);
                    Ok(())
                };
                let (small, extra) = bytes.as_chunks::<2>();
                if small.len() == count && extra.is_empty() {
                    let mut ordinal = 0u32;
                    for batch in small.chunks(4096) {
                        check(cancel)?;
                        for &[delta, tf] in batch {
                            ordinal = ordinal
                                .checked_add(u32::from(delta))
                                .ok_or(PortError::StorageCorrupted)?;
                            score(ordinal, u32::from(tf))?;
                        }
                    }
                } else {
                    let (wide, extra) = bytes.as_chunks::<8>();
                    if wide.len() != count || !extra.is_empty() {
                        return Err(PortError::StorageCorrupted);
                    }
                    for batch in wide.chunks(4096) {
                        check(cancel)?;
                        for record in batch {
                            let [ordinal, frequency] = record.as_chunks::<4>().0 else {
                                unreachable!()
                            };
                            score(u32::from_le_bytes(*ordinal), u32::from_le_bytes(*frequency))?;
                        }
                    }
                }
            }
        }
    }
    let mut top = TopHits::new(k);
    if let Some(candidates) = candidates {
        for chunks in candidates.into_values() {
            for batch in chunks.chunks(4096) {
                check(cancel)?;
                for chunk in batch {
                    if chunk.rank.terms != 0 {
                        top.push(chunk.rowid, chunk.rank.score());
                    }
                }
            }
        }
    }
    finish(db, terms, docs, top, cancel)
}

fn finish(
    db: &Connection,
    terms: &Terms,
    docs: &DocSet,
    top: TopHits,
    cancel: &CancelToken,
) -> Result<Vec<IndexHit>> {
    check(cancel)?;
    top.finish()
        .into_iter()
        .map(|(id, score)| {
            check(cancel)?;
            let chunk = chunk_by_rowid(db, id)?;
            if !docs.0.contains(&chunk.doc_id) {
                return Err(PortError::StorageCorrupted);
            }
            let matches = matches(&chunk.text, terms);
            Ok(IndexHit {
                chunk,
                score,
                kind: HitKind::Lexical,
                matches,
            })
        })
        .collect()
}
