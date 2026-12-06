//! Compare SQLite int8 search to exact f32 inner products on the same input vectors.
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Instant;

use mk_index::{IndexOptions, SqliteIndexStore};
use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, IndexStore, Pooling, Vector,
};

const TOP: usize = 10;

fn tsv<const N: usize>(text: &str) -> impl Iterator<Item = [&str; N]> {
    text.lines().map(|line| {
        line.split('\t')
            .collect::<Vec<_>>()
            .try_into()
            .unwrap_or_else(|_| panic!("expected {N} columns in TSV"))
    })
}

fn profile(text: &str) -> (EmbeddingProfile, usize, usize) {
    let [version, model_id, hash, dim, max_tokens, pooling, weight_format, docs, queries, doc_prefix, query_prefix] =
        tsv::<11>(text).next().expect("manifest row");
    assert_eq!(text.lines().count(), 1, "expected one manifest row");
    assert_eq!(version, "v1", "unsupported manifest version");
    assert!(
        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "expected a SHA-256 in the manifest"
    );
    let mut model_sha256 = [0; 32];
    for (i, byte) in model_sha256.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).unwrap();
    }
    let profile = EmbeddingProfile {
        model_id: model_id.into(),
        model_sha256,
        dimensions: dim.parse().expect("nonzero dimensions"),
        max_tokens: max_tokens.parse().expect("maximum body token count"),
        document_prefix: doc_prefix.into(),
        query_prefix: query_prefix.replace("\\n", "\n"),
        pooling: match pooling {
            "last" => Pooling::LastToken,
            "mean" => Pooling::Mean,
            _ => panic!("unknown pooling in manifest: {pooling}"),
        },
        quantization: weight_format.into(),
        preprocessing_version: 1,
    };
    (
        profile,
        docs.parse().expect("manifest corpus count"),
        queries.parse().expect("manifest query count"),
    )
}

fn read_matrix(path: &Path, rows: usize, dimensions: usize) -> Vec<Vector> {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let stride = dimensions
        .checked_mul(size_of::<f32>())
        .expect("matrix stride");
    assert_eq!(
        bytes.len(),
        rows.checked_mul(stride).expect("matrix size"),
        "{} does not match the matrix shape in the manifest",
        path.display()
    );
    bytes
        .chunks_exact(stride)
        .enumerate()
        .map(|(row, data)| {
            let values: Vec<_> = data
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_le_bytes)
                .collect();
            let norm2: f32 = values.iter().map(|value| value * value).sum();
            assert!(
                (norm2 - 1.0).abs() <= 1e-4,
                "{} row {} must be finite and L2-normalized",
                path.display(),
                row + 1
            );
            Vector(values)
        })
        .collect()
}

fn exact_ranking(query: &Vector, corpus: &[Vector]) -> Vec<(usize, f32)> {
    let mut scored: Vec<_> = corpus
        .iter()
        .enumerate()
        .map(|(row, vector)| {
            let score: f32 = query.0.iter().zip(&vector.0).map(|(q, v)| q * v).sum();
            (row, score)
        })
        .collect();
    // The index gives identical scores to the earlier SQLite rowid first.
    scored.sort_unstable_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
    scored
}

fn summarize(label: &str, overlaps: impl Iterator<Item = usize>) {
    let mut counts: Vec<_> = overlaps.collect();
    counts.sort_unstable();
    let n = counts.len();
    assert!(n > 0, "empty query group: {label}");
    let percent = |hits: f64| hits * 100.0 / TOP as f64;
    let mean = percent(counts.iter().sum::<usize>() as f64 / n as f64);
    let min = percent(counts[0] as f64);
    let p5 = percent(counts[(n * 5).div_ceil(100) - 1] as f64);
    println!("{label}: queries={n} mean={mean:.2}% min={min:.2}% p5={p5:.2}%");
}

fn main() {
    let started = Instant::now();
    let path = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("usage: quant_overlap <vector-dir>"),
    );
    let read = |file| {
        let file = path.join(file);
        fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
    };
    let (profile, doc_rows, query_rows) = profile(&read("manifest.tsv"));
    let corpus = read_matrix(
        &path.join("corpus.f32le"),
        doc_rows,
        profile.dimensions.get(),
    );
    let queries = read_matrix(
        &path.join("queries.f32le"),
        query_rows,
        profile.dimensions.get(),
    );
    let corpus_table = read("corpus.tsv");
    let query_table = read("queries.tsv");
    let zh = DocId("zh".into());
    let en = DocId("en".into());
    let chunks: Vec<_> = tsv::<2>(&corpus_table)
        .enumerate()
        .map(|(row, [lang, text])| {
            let scalars = text.chars().count();
            assert!(
                (300..=500).contains(&scalars),
                "invalid length for corpus row {}",
                row + 1
            );
            Chunk {
                id: ChunkId(row.to_string()),
                doc_id: DocId(lang.into()),
                page: u32::try_from(row).unwrap(),
                char_range: 0..scalars,
                text: text.into(),
                line_rects: Vec::new(),
            }
        })
        .collect();
    assert_eq!(chunks.len(), doc_rows, "corpus TSV row count");
    assert!(doc_rows > TOP, "need more than {TOP} corpus rows");
    let split = chunks.iter().take_while(|chunk| chunk.doc_id == zh).count();
    assert!(
        split > 0 && split < doc_rows && chunks[split..].iter().all(|chunk| chunk.doc_id == en),
        "corpus TSV must list Chinese rows followed by English rows"
    );
    let query_metadata: Vec<_> = tsv::<3>(&query_table).collect();
    assert_eq!(query_metadata.len(), query_rows, "query TSV row count");
    assert!(
        query_metadata.iter().all(|[lang, kind, text]| {
            matches!(*lang, "zh" | "en")
                && matches!(*kind, "sentence" | "short")
                && !text.is_empty()
        }),
        "invalid query metadata"
    );

    let temp = tempfile::tempdir().unwrap();
    let index = SqliteIndexStore::open(
        temp.path().join("index.sqlite"),
        IndexOptions {
            read_connections: NonZeroUsize::MIN,
            vector_cache_bytes: 64 * 1024 * 1024,
        },
    )
    .expect("open evaluation index");
    for (doc, range) in [(&zh, 0..split), (&en, split..doc_rows)] {
        index
            .put_chunks(doc, &chunks[range.clone()])
            .expect("put chunks");
        index
            .put_vectors(doc, &profile, &corpus[range])
            .expect("put vectors");
    }
    println!(
        "model={} weights={} dimensions={} chunks={doc_rows} zh={} en={} queries={query_rows}",
        profile.model_id,
        profile.quantization,
        profile.dimensions,
        split,
        doc_rows - split,
    );

    let docs: DocSet = [zh, en].into_iter().collect();
    let cancel = CancelToken::new();
    let mut results = Vec::new();
    let mut exact_boundary_ties = 0;
    let mut index_top_10_ties = 0;
    for (query, [lang, kind, _]) in queries.iter().zip(query_metadata) {
        let hits = index
            .search_vector(&profile, query, TOP, &docs, &cancel)
            .expect("search int8");
        assert_eq!(hits.len(), TOP, "expected top-{TOP} from SQLite");
        let exact = exact_ranking(query, &corpus);
        exact_boundary_ties += usize::from(exact[TOP - 1].1.total_cmp(&exact[TOP].1).is_eq());
        index_top_10_ties +=
            usize::from(hits.windows(2).any(|pair| pair[0].score == pair[1].score));
        let count = exact[..TOP]
            .iter()
            .filter(|(row, _)| hits.iter().any(|hit| hit.chunk.id == chunks[*row].id))
            .count();
        results.push((lang, kind, count));
    }
    for (label, language, kind) in [
        ("all", None, None),
        ("zh", Some("zh"), None),
        ("en", Some("en"), None),
        ("sentence", None, Some("sentence")),
        ("short", None, Some("short")),
        ("zh-sentence", Some("zh"), Some("sentence")),
        ("en-sentence", Some("en"), Some("sentence")),
        ("zh-short", Some("zh"), Some("short")),
        ("en-short", Some("en"), Some("short")),
    ] {
        summarize(
            label,
            results.iter().filter_map(|&(lang, group, count)| {
                (language.is_none_or(|wanted| wanted == lang)
                    && kind.is_none_or(|wanted| wanted == group))
                .then_some(count)
            }),
        );
    }
    println!(
        "f32_queries_tied_at_10_11={exact_boundary_ties} int8_queries_with_ties_in_top_10={index_top_10_ties} elapsed_s={:.2}",
        started.elapsed().as_secs_f64()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_scores_keep_insertion_order_at_the_top_10_boundary() {
        let query = Vector(vec![1.0, 0.0]);
        let mut corpus = vec![Vector(vec![0.0, 1.0]); 12];
        corpus[11] = Vector(vec![1.0, 0.0]);
        let ranked = exact_ranking(&query, &corpus);
        assert_eq!(
            ranked[..TOP]
                .iter()
                .map(|&(row, _)| row)
                .collect::<Vec<_>>(),
            [11, 0, 1, 2, 3, 4, 5, 6, 7, 8],
        );
        assert_eq!(ranked[TOP - 1].1, ranked[TOP].1);
    }
}
