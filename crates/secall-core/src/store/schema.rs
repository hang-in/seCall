pub const CURRENT_SCHEMA_VERSION: u32 = 12;

// The child may arrive before the parent. Only the child's existence is mandatory.
pub const CREATE_CLAUDE_FORKS: &str = "
CREATE TABLE IF NOT EXISTS claude_forks (
    child_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    parent_id TEXT NOT NULL,
    anchor_uuid TEXT NOT NULL,
    shared_turns INTEGER NOT NULL CHECK(shared_turns > 0),
    prefix_owner TEXT NOT NULL,
    shared_sha256 TEXT NOT NULL CHECK(length(shared_sha256) = 64)
);
CREATE TABLE IF NOT EXISTS claude_sources (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    turn_count INTEGER NOT NULL,
    anchor_uuid TEXT NOT NULL,
    digest BLOB NOT NULL CHECK(length(digest) = 32),
    PRIMARY KEY (session_id, anchor_uuid)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_claude_forks_parent ON claude_forks(parent_id);
CREATE INDEX IF NOT EXISTS idx_claude_forks_owner ON claude_forks(prefix_owner);
";

pub const CREATE_SESSIONS: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id          TEXT PRIMARY KEY,
    agent       TEXT NOT NULL,
    model       TEXT,
    project     TEXT,
    cwd         TEXT,
    git_branch  TEXT,
    start_time  TEXT NOT NULL,
    end_time    TEXT,
    turn_count  INTEGER DEFAULT 0,
    tokens_in   INTEGER DEFAULT 0,
    tokens_out  INTEGER DEFAULT 0,
    tools_used  TEXT,
    tags        TEXT,
    vault_path    TEXT,
    host          TEXT,
    summary       TEXT,
    ingested_at   TEXT NOT NULL,
    status        TEXT DEFAULT 'raw',
    session_type  TEXT DEFAULT 'interactive',
    is_favorite   INTEGER DEFAULT 0,
    notes         TEXT,
    semantic_extracted_at INTEGER,
    is_archived   INTEGER NOT NULL DEFAULT 0,
    archived_at   TEXT
);
";

pub const CREATE_TURNS: &str = "
CREATE TABLE IF NOT EXISTS turns (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id),
    turn_index  INTEGER NOT NULL,
    role        TEXT NOT NULL,
    timestamp   TEXT,
    content     TEXT NOT NULL,
    has_tool    INTEGER DEFAULT 0,
    tool_names  TEXT,
    thinking    TEXT,
    tokens_in   INTEGER DEFAULT 0,
    tokens_out  INTEGER DEFAULT 0,
    UNIQUE(session_id, turn_index)
);
";

pub const CREATE_TURNS_FTS: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS turns_fts USING fts5(
    content,
    session_id UNINDEXED,
    turn_id UNINDEXED,
    tokenize='unicode61'
);
";

pub const CREATE_INGEST_LOG: &str = "
CREATE TABLE IF NOT EXISTS ingest_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL,
    action      TEXT NOT NULL,
    timestamp   TEXT NOT NULL,
    details     TEXT
);
";

pub const CREATE_CONFIG: &str = "
CREATE TABLE IF NOT EXISTS config (
    key   TEXT PRIMARY KEY,
    value TEXT
);
";

pub const CREATE_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id);
CREATE INDEX IF NOT EXISTS idx_sessions_project ON sessions(project);
CREATE INDEX IF NOT EXISTS idx_sessions_agent ON sessions(agent);
CREATE INDEX IF NOT EXISTS idx_sessions_date ON sessions(start_time);
CREATE INDEX IF NOT EXISTS idx_sessions_favorite ON sessions(is_favorite) WHERE is_favorite = 1;
";

pub const CREATE_QUERY_CACHE: &str = "
CREATE TABLE IF NOT EXISTS query_cache (
    query_hash  TEXT PRIMARY KEY,
    original    TEXT NOT NULL,
    expanded    TEXT NOT NULL,
    created_at  TEXT NOT NULL DEFAULT (datetime('now'))
);
";

pub const CREATE_GRAPH_NODES: &str = "
CREATE TABLE IF NOT EXISTS graph_nodes (
    id    TEXT PRIMARY KEY,
    type  TEXT NOT NULL,
    label TEXT NOT NULL,
    meta  TEXT
);
";

pub const CREATE_GRAPH_EDGES: &str = "
CREATE TABLE IF NOT EXISTS graph_edges (
    source     TEXT NOT NULL REFERENCES graph_nodes(id),
    target     TEXT NOT NULL REFERENCES graph_nodes(id),
    relation   TEXT NOT NULL,
    confidence TEXT NOT NULL DEFAULT 'EXTRACTED',
    weight     REAL DEFAULT 1.0,
    meta       TEXT,
    UNIQUE(source, target, relation)
);
";

pub const CREATE_GRAPH_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_graph_nodes_type ON graph_nodes(type);
CREATE INDEX IF NOT EXISTS idx_graph_edges_source ON graph_edges(source);
CREATE INDEX IF NOT EXISTS idx_graph_edges_target ON graph_edges(target);
CREATE INDEX IF NOT EXISTS idx_graph_edges_relation ON graph_edges(relation);
";

// P33 Task 00: Job 시스템용 jobs 테이블.
//
// status 값:
//   'started'     — 큐 진입 또는 spawn 직후
//   'running'     — 실제 phase 실행 중
//   'completed'   — 정상 종료
//   'failed'      — 에러로 종료
//   'interrupted' — 서버 재시작 등으로 중단
//
// kind 값: 'sync' | 'ingest' | 'wiki_update'
pub const CREATE_JOBS: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id            TEXT PRIMARY KEY,
    kind          TEXT NOT NULL,
    status        TEXT NOT NULL,
    started_at    TEXT NOT NULL,
    completed_at  TEXT,
    error         TEXT,
    result        TEXT,
    metadata      TEXT
);
CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
CREATE INDEX IF NOT EXISTS idx_jobs_started_at ON jobs(started_at);
";

pub const CREATE_WIKI_VECTORS: &str = "
CREATE TABLE IF NOT EXISTS wiki_vectors (
    wiki_path     TEXT PRIMARY KEY,
    embedding     BLOB NOT NULL,
    model_id      TEXT NOT NULL,
    content_hash  TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_wiki_vectors_model ON wiki_vectors(model_id);
";
