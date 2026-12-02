use std::collections::{BTreeSet, HashMap};
use std::ops::Range;

use mk_ports::{CancelToken, DocSet, HitKind, IndexHit, Result};
use rusqlite::{params, Connection};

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

pub(crate) fn index_terms(text: &str) -> (String, Frequencies, usize) {
    let normalized = lower(text);
    let mut cjk = String::new();
    let mut terms = Frequencies::new();
    let mut count = 0;
    for token in tokens(&normalized) {
        let text = &normalized[token.span];
        if token.kind == Kind::Cjk {
            cjk.extend(text);
            cjk.push(' ');
            for width in 1..=2 {
                for term in text.windows(width) {
                    *terms.entry((Kind::Cjk, term.iter().collect())).or_default() += 1;
                    count += 1;
                }
            }
        } else {
            *terms
                .entry((Kind::Word, text.iter().collect()))
                .or_default() += 1;
            count += 1;
        }
    }
    (cjk, terms, count)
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

fn scope(db: &Connection, docs: &DocSet, cancel: &CancelToken) -> Result<HashMap<i64, f64>> {
    let mut scope = HashMap::new();
    let mut stmt = sql(db.prepare_cached(
        "SELECT c.rowid, c.exact_len FROM documents d
         JOIN chunks c INDEXED BY chunks_rank_metadata USING(doc_key) WHERE d.doc_id=?1",
    ))?;
    for (i, doc) in docs.0.iter().enumerate() {
        if i % 512 == 0 {
            check(cancel)?;
        }
        let mut rows = sql(stmt.query([&doc.0]))?;
        while let Some(row) = sql(rows.next())? {
            scope.insert(sql(row.get(0))?, sql(row.get(1))?);
        }
    }
    Ok(scope)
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

fn search_exact(
    db: &Connection,
    kind: Kind,
    term: &str,
    k: usize,
    docs: &DocSet,
    cancel: &CancelToken,
) -> Result<TopHits> {
    let mut top = TopHits::new(k);
    let corpus = ExactCorpus::read(db)?;
    let Some(idf) = corpus.idf(db, kind, term)? else {
        return Ok(top);
    };
    let mut stmt = sql(db.prepare_cached(
        "SELECT p.chunk_rowid, p.frequency, c.exact_len
         FROM documents d CROSS JOIN exact_postings p
         CROSS JOIN chunks c INDEXED BY chunks_rank_metadata
             ON c.doc_key=d.doc_key AND c.rowid=p.chunk_rowid
         WHERE d.doc_id=?1 AND p.kind=?2 AND p.term=?3 AND p.chunk_rowid BETWEEN
             (SELECT min(rowid) FROM chunks WHERE doc_key=d.doc_key)
             AND (SELECT max(rowid) FROM chunks WHERE doc_key=d.doc_key)",
    ))?;
    for (i, doc) in docs.0.iter().enumerate() {
        if i % 512 == 0 {
            check(cancel)?;
        }
        let mut rows = sql(stmt.query(params![doc.0, kind as i64, term]))?;
        while let Some(row) = sql(rows.next())? {
            let bm25 = corpus.score(sql(row.get(1))?, sql(row.get(2))?, idf);
            top.push(sql(row.get(0))?, Rank { terms: 1, bm25 }.score());
        }
    }
    Ok(top)
}

struct ExactCorpus {
    chunks: f64,
    average: f64,
}

impl ExactCorpus {
    fn read(db: &Connection) -> Result<Self> {
        let (chunks, length): (f64, f64) = sql(db.query_row(
            "SELECT chunk_count, exact_len FROM lexical_stats",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))?;
        Ok(Self {
            chunks,
            average: length / chunks,
        })
    }

    fn idf(&self, db: &Connection, kind: Kind, term: &str) -> Result<Option<f64>> {
        let mut stmt = sql(
            db.prepare_cached("SELECT count(*) FROM exact_postings WHERE kind=?1 AND term=?2")
        )?;
        let df: f64 = sql(stmt.query_row(params![kind as i64, term], |r| r.get(0)))?;
        // Follow the FTS5 formula and IDF floor for the exact posting corpus.
        Ok((df > 0.0).then(|| ((self.chunks - df + 0.5) / (df + 0.5)).ln().max(1e-6)))
    }

    fn score(&self, tf: f64, len: f64, idf: f64) -> f64 {
        idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * len / self.average))
    }
}

pub(crate) fn search(
    db: &Connection,
    terms: &Terms,
    k: usize,
    docs: &DocSet,
    cancel: &CancelToken,
) -> Result<Vec<IndexHit>> {
    // With one exact term, visit only the scoped postings and keep a bounded heap.
    if terms.len() == 1 {
        let (kind, scalars) = terms.first().expect("nonempty query terms");
        if *kind == Kind::Word || scalars.len() < 3 {
            let term: String = scalars.iter().collect();
            let top = search_exact(db, *kind, &term, k, docs, cancel)?;
            return finish(db, terms, top, cancel);
        }
    }
    let scope = scope(db, docs, cancel)?;
    if scope.is_empty() {
        check(cancel)?;
        return Ok(Vec::new());
    }
    let mut ranked: HashMap<i64, Rank> = HashMap::new();
    let mut trigram = sql(db.prepare_cached("SELECT rowid FROM cjk_fts WHERE cjk_fts MATCH ?1"))?;
    let mut postings = sql(db.prepare_cached(
        "SELECT chunk_rowid, frequency FROM exact_postings WHERE kind=?1 AND term=?2",
    ))?;
    let corpus = ExactCorpus::read(db)?;
    let mut trigram_terms = Vec::new();
    for (kind, scalars) in terms {
        check(cancel)?;
        let term: String = scalars.iter().collect();
        if *kind == Kind::Cjk && scalars.len() == 3 {
            let literal = format!("\"{}\"", term.replace('"', "\"\""));
            let mut rows = sql(trigram.query([&literal]))?;
            trigram_terms.push(literal);
            while let Some(row) = sql(rows.next())? {
                let id = sql(row.get(0))?;
                if scope.contains_key(&id) {
                    ranked.entry(id).or_default().add(0.0);
                }
            }
        } else {
            let key = params![*kind as i64, term];
            let Some(idf) = corpus.idf(db, *kind, &term)? else {
                continue;
            };
            let mut rows = sql(postings.query(key))?;
            while let Some(row) = sql(rows.next())? {
                let id = sql(row.get(0))?;
                if let Some(len) = scope.get(&id) {
                    let tf: f64 = sql(row.get(1))?;
                    let bm25 = corpus.score(tf, *len, idf);
                    ranked.entry(id).or_default().add(bm25);
                }
            }
        }
    }

    if !trigram_terms.is_empty() {
        // BM25 sums contributions per term. Grouping avoids re-reading the FTS
        // document length per term and bounds the MATCH expression size.
        let mut bm25 = sql(
            db.prepare_cached("SELECT rowid, -bm25(cjk_fts) FROM cjk_fts WHERE cjk_fts MATCH ?1")
        )?;
        for group in trigram_terms.chunks(32) {
            check(cancel)?;
            let mut rows = sql(bm25.query([group.join(" OR ")]))?;
            while let Some(row) = sql(rows.next())? {
                if let Some(rank) = ranked.get_mut(&sql(row.get::<_, i64>(0))?) {
                    rank.bm25 += sql(row.get::<_, f64>(1))?;
                }
            }
        }
    }

    let mut top = TopHits::new(k);
    for (i, (id, rank)) in ranked.into_iter().enumerate() {
        if i % 512 == 0 {
            check(cancel)?;
        }
        top.push(id, rank.score());
    }

    finish(db, terms, top, cancel)
}

fn finish(
    db: &Connection,
    terms: &Terms,
    top: TopHits,
    cancel: &CancelToken,
) -> Result<Vec<IndexHit>> {
    check(cancel)?;
    top.finish()
        .into_iter()
        .map(|(id, score)| {
            check(cancel)?;
            let chunk = chunk_by_rowid(db, id)?;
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
