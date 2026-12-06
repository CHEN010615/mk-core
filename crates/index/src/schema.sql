CREATE TABLE documents (
    doc_key INTEGER PRIMARY KEY,
    doc_id TEXT NOT NULL UNIQUE,
    lexical_metadata BLOB NOT NULL DEFAULT x''
) STRICT;

CREATE TABLE chunks (
    rowid INTEGER PRIMARY KEY,
    doc_key INTEGER NOT NULL REFERENCES documents ON DELETE CASCADE,
    ordinal INTEGER NOT NULL,
    chunk_id TEXT NOT NULL UNIQUE,
    page INTEGER NOT NULL,
    char_start INTEGER NOT NULL,
    char_end INTEGER NOT NULL,
    text TEXT NOT NULL,
    line_rects BLOB NOT NULL,
    cjk_text TEXT NOT NULL,
    exact_len INTEGER NOT NULL,
    trigram_len INTEGER NOT NULL DEFAULT 0,
    UNIQUE (doc_key, ordinal)
) STRICT;

CREATE INDEX chunks_rank_metadata ON chunks(doc_key, rowid, exact_len);

CREATE VIRTUAL TABLE cjk_fts USING fts5(
    cjk_text, content='chunks', content_rowid='rowid', tokenize='trigram case_sensitive 1'
);

CREATE TABLE lexical_stats (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    chunk_count INTEGER NOT NULL,
    exact_len INTEGER NOT NULL,
    trigram_len INTEGER NOT NULL
) STRICT;
INSERT INTO lexical_stats VALUES (1, 0, 0, 0);

CREATE TRIGGER index_chunk AFTER INSERT ON chunks BEGIN
    INSERT INTO cjk_fts(rowid, cjk_text) VALUES (new.rowid, new.cjk_text);
    UPDATE lexical_stats
        SET chunk_count = chunk_count + 1, exact_len = exact_len + new.exact_len,
            trigram_len = trigram_len + new.trigram_len;
END;

CREATE TRIGGER unindex_chunk AFTER DELETE ON chunks BEGIN
    INSERT INTO cjk_fts(cjk_fts, rowid, cjk_text) VALUES ('delete', old.rowid, old.cjk_text);
    UPDATE lexical_stats
        SET chunk_count = chunk_count - 1, exact_len = exact_len - old.exact_len,
            trigram_len = trigram_len - old.trigram_len;
END;

-- Batch postings by document: one SQL row per term and document, not per hit.
CREATE TABLE lexical_postings (
    kind INTEGER NOT NULL,
    term TEXT NOT NULL,
    doc_key INTEGER NOT NULL REFERENCES documents ON DELETE CASCADE,
    postings BLOB NOT NULL,
    posting_count INTEGER NOT NULL CHECK (posting_count > 0),
    PRIMARY KEY (kind, term, doc_key)
) STRICT, WITHOUT ROWID;
CREATE INDEX lexical_postings_by_doc ON lexical_postings(doc_key);

CREATE TABLE lexical_term_stats (
    kind INTEGER NOT NULL,
    term TEXT NOT NULL,
    chunk_count INTEGER NOT NULL CHECK (chunk_count >= 0),
    PRIMARY KEY (kind, term)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER count_postings AFTER INSERT ON lexical_postings BEGIN
    INSERT INTO lexical_term_stats VALUES (new.kind, new.term, new.posting_count)
    ON CONFLICT (kind, term) DO UPDATE
        SET chunk_count = chunk_count + excluded.chunk_count;
END;

CREATE TRIGGER uncount_postings AFTER DELETE ON lexical_postings BEGIN
    UPDATE lexical_term_stats SET chunk_count = chunk_count - old.posting_count
    WHERE kind = old.kind AND term = old.term;
    DELETE FROM lexical_term_stats
    WHERE kind = old.kind AND term = old.term AND chunk_count = 0;
END;

CREATE TABLE profiles (
    profile_key INTEGER PRIMARY KEY,
    model_id TEXT NOT NULL,
    model_sha256 BLOB NOT NULL,
    dimensions INTEGER NOT NULL,
    max_tokens INTEGER NOT NULL,
    document_prefix TEXT NOT NULL,
    query_prefix TEXT NOT NULL,
    pooling INTEGER NOT NULL,
    quantization TEXT NOT NULL,
    preprocessing_version INTEGER NOT NULL,
    UNIQUE (model_id, model_sha256, dimensions, max_tokens, document_prefix, query_prefix,
            pooling, quantization, preprocessing_version)
) STRICT;

CREATE TABLE vectors (
    profile_key INTEGER NOT NULL REFERENCES profiles ON DELETE CASCADE,
    chunk_rowid INTEGER NOT NULL REFERENCES chunks ON DELETE CASCADE,
    data BLOB NOT NULL,
    PRIMARY KEY (profile_key, chunk_rowid)
) STRICT, WITHOUT ROWID;
CREATE INDEX vectors_by_chunk ON vectors(chunk_rowid);
-- Count profile membership without reading the vector BLOB pages.
CREATE INDEX vector_profile_membership ON vectors(profile_key, chunk_rowid);
