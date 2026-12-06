//! Run with `cargo run --release -p mk-index --example scale`.
//! An existing, completed fixture path as an argument reruns just the search measurements.
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use mk_index::{IndexOptions, SqliteIndexStore};
use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, IndexStore, Pooling, Vector,
};

const DOCUMENTS: usize = 1_000;
const CHUNKS_PER_DOCUMENT: usize = 200;
const DIMENSIONS: usize = 1_024;
const SCALARS: usize = 500;
const RUNS: usize = 25;

const PHRASES: &[&str] = &[
    "跨语言文档语义检索与原文标量高亮 AI normalization source ranges.",
    "数据库事务与并发访问设计 go covered atomic replacement.",
    "数据治理知识发现文档理解 machine learning retrieval evaluation.",
    "文献整理分类索引与证据追踪 query journal token sequence.",
    "中英搜索相关性评估与测试 benchmark precision reproducibility.",
    "版本管理模型切换语料备份 persistent storage and schema.",
    "字形坐标和阅读标注 language interoperability matching.",
    "分块顺序与页面偏移内存预算 ranking memory cache allocation.",
    "实验协议向量范数与余弦相似度 cosine distance numeric analysis.",
    "词法搜索倒排结构排序质量 information retrieval consistency.",
    "长文本内容摘要与语义表达 extension scripts performance measure.",
    "句子边界和身份标识语义 alignment references contextual embeddings.",
];

fn random(state: &mut u64) -> u32 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
    (*state >> 32) as u32
}

fn text(state: &mut u64) -> String {
    let corpus: String = (0..12)
        .map(|_| PHRASES[(random(state) as usize) % PHRASES.len()])
        .collect();
    corpus.chars().take(SCALARS).collect()
}

fn embedding(state: &mut u64) -> Vector {
    let mut values: Vec<_> = (0..DIMENSIONS)
        .map(|_| (random(state) >> 24) as f32 - 127.5)
        .collect();
    let norm = values.iter().map(|x| x * x).sum::<f32>().sqrt();
    for value in &mut values {
        *value /= norm;
    }
    Vector(values)
}

fn resident_bytes() -> usize {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .expect("read RSS via ps");
    assert!(
        output.status.success(),
        "ps must report benchmark process RSS"
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse::<usize>()
        .unwrap()
        * 1024
}

fn latency(label: &str, mut search: impl FnMut() -> usize) {
    let mut ms = Vec::new();
    let mut hits = 0;
    for _ in 0..RUNS {
        let start = Instant::now();
        hits = search();
        ms.push(start.elapsed().as_secs_f64() * 1_000.0);
        assert!(hits > 0, "fixture must match {label}");
    }
    ms.sort_by(f64::total_cmp);
    println!(
        "{label}: runs={RUNS} hits_last={hits} p50_ms={:.2} p95_ms={:.2} max_ms={:.2}",
        ms[RUNS.div_ceil(2) - 1],
        ms[(RUNS * 95).div_ceil(100) - 1],
        ms[RUNS - 1]
    );
}

fn main() {
    let fixture = std::env::args_os().nth(1).map(PathBuf::from);
    let dir = tempfile::tempdir().unwrap();
    let path = fixture
        .as_ref()
        .cloned()
        .unwrap_or_else(|| dir.path().join("index.sqlite"));
    let options = || IndexOptions {
        read_connections: NonZeroUsize::new(2).unwrap(),
        vector_cache_bytes: 256_000_000,
    };
    let profile = EmbeddingProfile {
        model_id: "synthetic".into(),
        model_sha256: [0; 32],
        dimensions: NonZeroUsize::new(DIMENSIONS).unwrap(),
        max_tokens: 1_024,
        document_prefix: String::new(),
        query_prefix: String::new(),
        pooling: Pooling::Mean,
        quantization: "synthetic-f32".into(),
        preprocessing_version: 1,
    };
    let mut text_seed = 0xb3c5_2026_1202;
    let mut vector_seed = 0xb3c5_2026_1203;
    let docs: DocSet = (0..DOCUMENTS).map(|doc| DocId(doc.to_string())).collect();
    println!(
        "fixture: {} chunks, {DOCUMENTS} documents, {SCALARS} scalars/chunk, {DIMENSIONS} dimensions",
        DOCUMENTS * CHUNKS_PER_DOCUMENT
    );
    if fixture.is_some() {
        let db = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let (chunks, vectors): (usize, usize) = db.query_row(
            "SELECT (SELECT count(*) FROM chunks), (SELECT count(*) FROM vectors WHERE length(data)=?1)",
            [DIMENSIONS + 4], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(
            (chunks, vectors),
            (
                DOCUMENTS * CHUNKS_PER_DOCUMENT,
                DOCUMENTS * CHUNKS_PER_DOCUMENT
            )
        );
        // Match the query seed of a complete build without regenerating the vectors.
        for _ in 0..DOCUMENTS * CHUNKS_PER_DOCUMENT * DIMENSIONS {
            random(&mut vector_seed);
        }
        println!("fixture_mode=existing");
    } else {
        let started = Instant::now();
        let index = SqliteIndexStore::open(&path, options()).unwrap();
        for doc in 0..DOCUMENTS {
            let doc_id = DocId(doc.to_string());
            let chunks: Vec<_> = (0..CHUNKS_PER_DOCUMENT)
                .map(|i| {
                    let text = text(&mut text_seed);
                    assert_eq!(text.chars().count(), SCALARS);
                    Chunk {
                        id: ChunkId(format!("{doc}:{i}")),
                        doc_id: doc_id.clone(),
                        page: i as u32,
                        char_range: 0..SCALARS,
                        text,
                        line_rects: Vec::new(),
                    }
                })
                .collect();
            index.put_chunks(&doc_id, &chunks).unwrap();
            let vectors: Vec<_> = (0..CHUNKS_PER_DOCUMENT)
                .map(|_| embedding(&mut vector_seed))
                .collect();
            index.put_vectors(&doc_id, &profile, &vectors).unwrap();
        }
        println!("ingest_seconds={:.2}", started.elapsed().as_secs_f64());
        drop(index);
    }
    println!("database_bytes={}", std::fs::metadata(&path).unwrap().len());

    let index = SqliteIndexStore::open(&path, options()).unwrap();
    let baseline = resident_bytes();
    let max_rss = thread::scope(|scope| {
        let (stop, stopped) = mpsc::channel::<()>();
        let sampler = scope.spawn(move || {
            let mut max_rss = baseline;
            while stopped.recv_timeout(Duration::from_millis(50)) == Err(RecvTimeoutError::Timeout)
            {
                max_rss = max_rss.max(resident_bytes());
            }
            max_rss.max(resident_bytes())
        });
        let cancel = CancelToken::new();
        let query = embedding(&mut vector_seed);
        let start = Instant::now();
        let hits = index
            .search_vector(&profile, &query, 50, &docs, &cancel)
            .unwrap();
        println!(
            "vector_cold_ms={:.2}",
            start.elapsed().as_secs_f64() * 1_000.0
        );
        assert_eq!(hits.len(), 50);
        latency("vector_top50", || {
            let results = index
                .search_vector(&profile, &query, 50, &docs, &cancel)
                .unwrap();
            assert_eq!(results.len(), 50);
            results.len()
        });
        for (label, query) in [
            ("cjk_1", "文"),
            ("cjk_2", "检索"),
            ("cjk_long", "跨语言文档语义检索与原文标量高亮"),
            ("english_short", "AI"),
            ("english_long", "normalization"),
        ] {
            latency(label, || {
                index
                    .search_lexical(query, 50, &docs, &cancel)
                    .unwrap()
                    .len()
            });
        }
        drop(stop);
        sampler.join().unwrap()
    });
    println!(
        "rss_baseline_bytes={baseline} rss_sampled_peak_bytes={max_rss} rss_increase_bytes={}",
        max_rss - baseline
    );
}
