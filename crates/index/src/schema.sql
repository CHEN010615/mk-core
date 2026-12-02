CREATE TABLE documents (
    doc_key INTEGER PRIMARY KEY,
    doc_id TEXT NOT NULL UNIQUE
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
    UNIQUE (doc_key, ordinal)
) STRICT;

CREATE INDEX chunks_rank_metadata ON chunks(doc_key, rowid, exact_len);

CREATE VIRTUAL TABLE cjk_fts USING fts5(
    cjk_text, content='chunks', content_rowid='rowid', tokenize='trigram case_sensitive 1'
);

CREATE TABLE lexical_stats (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    chunk_count INTEGER NOT NULL,
    exact_len INTEGER NOT NULL
) STRICT;
INSERT INTO lexical_stats VALUES (1, 0, 0);

CREATE TRIGGER index_chunk AFTER INSERT ON chunks BEGIN
    INSERT INTO cjk_fts(rowid, cjk_text) VALUES (new.rowid, new.cjk_text);
    UPDATE lexical_stats
        SET chunk_count = chunk_count + 1, exact_len = exact_len + new.exact_len;
END;

CREATE TRIGGER unindex_chunk AFTER DELETE ON chunks BEGIN
    INSERT INTO cjk_fts(cjk_fts, rowid, cjk_text) VALUES ('delete', old.rowid, old.cjk_text);
    UPDATE lexical_stats
        SET chunk_count = chunk_count - 1, exact_len = exact_len - old.exact_len;
END;

CREATE TABLE exact_postings (
    kind INTEGER NOT NULL,
    term TEXT NOT NULL,
    chunk_rowid INTEGER NOT NULL REFERENCES chunks ON DELETE CASCADE,
    frequency INTEGER NOT NULL,
    PRIMARY KEY (kind, term, chunk_rowid)
) STRICT, WITHOUT ROWID;
CREATE INDEX exact_postings_by_chunk ON exact_postings(chunk_rowid);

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
    UNIQUE (model_id, model_sha256, dimensions, max_tokens, document_prefix, query_prefix, pooling, quantization)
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
