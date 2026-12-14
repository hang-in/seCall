use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use secall_core::{
    hooks::run_post_ingest_hook,
    ingest::{
        detect::{
            detect_parser, find_claude_sessions, find_codex_sessions, find_gemini_sessions,
            find_sessions_for_cwd,
        },
        AgentKind,
    },
    jobs::ProgressSink,
    search::tokenizer::create_tokenizer,
    search::{Bm25Indexer, SearchEngine},
    store::{get_default_db_path, Database, SessionRepo},
    vault::{Config, Vault},
};

use crate::output::{print_ingest_result, OutputFormat};

/// `ingest` 명령 인자 — REST DTO/Job 어댑터에서 동일 구조 사용.
///
/// P33 Task 03(REST 핸들러)에서 어댑터를 통해 사용된다.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct IngestArgs {
    pub path: Option<String>,
    pub auto: bool,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub min_turns: usize,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub no_semantic: bool,
    /// vector embedding sub-loop 스킵 (BM25/구조 인덱싱만 수행)
    #[serde(default)]
    pub no_embed: bool,
    /// ingest 후 신규 세션을 graph에 자동 증분 추가 (기본: false)
    #[serde(default)]
    pub auto_graph: bool,
}

/// `ingest` 결과 요약 — REST 응답 / SSE Done payload용.
#[derive(Debug, Default, serde::Serialize)]
pub struct IngestOutcome {
    pub ingested: usize,
    pub skipped: usize,
    pub errors: usize,
    pub skipped_min_turns: usize,
    pub hook_failures: usize,
    pub new_session_ids: Vec<String>,
    /// auto_graph로 추가된 graph 노드 수 (auto_graph=true 시에만 Some)
    pub graph_nodes_added: Option<usize>,
    /// auto_graph로 추가된 graph 엣지 수 (auto_graph=true 시에만 Some)
    pub graph_edges_added: Option<usize>,
}

#[derive(Debug, serde::Serialize)]
pub struct IngestError {
    pub path: String,
    pub session_id: Option<String>,
    pub phase: IngestPhase,
    pub message: String,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestPhase {
    Detection,
    Parsing,
    DuplicateCheck,
    VaultWrite,
    Indexing,
}

pub struct IngestStats {
    pub ingested: usize,
    pub skipped: usize,
    pub errors: usize,
    pub skipped_min_turns: usize,
    pub hook_failures: usize,
    pub new_session_ids: Vec<String>,
    pub error_details: Vec<IngestError>,
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    path: Option<String>,
    auto: bool,
    cwd: Option<PathBuf>,
    min_turns: usize,
    force: bool,
    no_semantic: bool,
    no_embed: bool,
    auto_graph: bool,
    format: &OutputFormat,
) -> Result<()> {
    let config = Config::load_or_default();
    let db_path = get_default_db_path();
    let db = Database::open(&db_path)?;
    let vault = Vault::new(config.vault.path.clone());
    vault.init()?;

    // Build search engine (BM25 + optional vector)
    let tok = create_tokenizer(&config.search.tokenizer)
        .map_err(|e| anyhow!("tokenizer init failed: {e}"))?;
    let vector_indexer = if no_embed {
        None
    } else {
        secall_core::search::vector::create_vector_indexer(&config).await
    };
    let engine = SearchEngine::new(Bm25Indexer::new(tok), vector_indexer);

    // Collect paths to ingest
    let paths = collect_paths(path.as_deref(), auto, cwd.as_deref())?;

    if paths.is_empty() {
        println!("No sessions to ingest.");
        return Ok(());
    }

    let stats = ingest_sessions(
        &config,
        &db,
        paths,
        &engine,
        &vault,
        min_turns,
        force,
        no_semantic,
        no_embed,
        format,
        None,
    )
    .await?;

    match format {
        OutputFormat::Text => {
            if stats.ingested > 0
                || stats.skipped > 0
                || stats.errors > 0
                || stats.skipped_min_turns > 0
            {
                eprintln!(
                    "\nSummary: {} ingested, {} skipped (duplicate), {} errors",
                    stats.ingested, stats.skipped, stats.errors
                );
                if stats.skipped_min_turns > 0 {
                    eprintln!(
                        "         {} skipped (too few turns)",
                        stats.skipped_min_turns
                    );
                }
                if stats.hook_failures > 0 {
                    eprintln!("         {} hook failure(s)", stats.hook_failures);
                }
                if !stats.error_details.is_empty() {
                    eprintln!("\nErrors:");
                    for err in &stats.error_details {
                        let phase = format!("{:?}", err.phase);
                        let loc = err.session_id.as_deref().unwrap_or(&err.path);
                        eprintln!("  [{phase}] {loc} — {}", err.message);
                    }
                }
            }
        }
        OutputFormat::Json => {
            let summary = serde_json::json!({
                "summary": {
                    "ingested": stats.ingested,
                    "skipped": stats.skipped,
                    "errors": stats.errors,
                    "skipped_min_turns": stats.skipped_min_turns,
                },
                "errors": stats.error_details,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).unwrap_or_default()
            );
        }
    }

    if stats.ingested == 0 && stats.errors > 0 {
        return Err(anyhow!("all sessions failed"));
    }

    // auto_graph: 신규 세션을 graph에 증분 추가
    if auto_graph && !stats.new_session_ids.is_empty() {
        match secall_core::graph::extract::extract_for_sessions(
            &db,
            &config.vault.path,
            &stats.new_session_ids,
        ) {
            Ok(report) => {
                eprintln!(
                    "Graph: {} nodes / {} edges added for {} session(s)",
                    report.nodes_added, report.edges_added, report.sessions_processed
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "graph incremental failed");
                eprintln!("Graph incremental failed: {e}");
            }
        }
    }

    Ok(())
}

/// Progress 보고가 가능한 ingest 본체. CLI는 NoopSink, REST/Job은 BroadcastSink로 호출.
///
/// 기존 `run`이 수행하는 print 출력은 IngestOutcome 직렬화에 포함되지 않으므로
/// REST 응답에 필요한 통계만 IngestOutcome으로 반환한다. 내부 호출은 동일한
/// `ingest_sessions`를 사용하므로 핵심 로직 회귀는 발생하지 않는다.
pub async fn run_with_progress(args: IngestArgs, sink: &dyn ProgressSink) -> Result<IngestOutcome> {
    let IngestArgs {
        path,
        auto,
        cwd,
        min_turns,
        force,
        no_semantic,
        no_embed,
        auto_graph,
    } = args;

    let config = Config::load_or_default();
    let db_path = get_default_db_path();
    let db = Database::open(&db_path)?;
    let vault = Vault::new(config.vault.path.clone());
    vault.init()?;

    let tok = create_tokenizer(&config.search.tokenizer)
        .map_err(|e| anyhow!("tokenizer init failed: {e}"))?;
    let vector_indexer = if no_embed {
        None
    } else {
        secall_core::search::vector::create_vector_indexer(&config).await
    };
    let engine = SearchEngine::new(Bm25Indexer::new(tok), vector_indexer);

    // ── detect phase ──
    sink.phase_start("detect").await;
    let paths = collect_paths(path.as_deref(), auto, cwd.as_deref())?;
    sink.message(&format!("Detected {} session file(s).", paths.len()))
        .await;
    sink.phase_complete("detect", Some(serde_json::json!({ "count": paths.len() })))
        .await;

    if paths.is_empty() {
        return Ok(IngestOutcome::default());
    }

    // ── parse_and_insert phase ──
    sink.phase_start("parse_and_insert").await;
    // P36 — cancel check before entering long inner loop
    if sink.is_cancelled() {
        sink.message("취소 요청 — 부분 결과로 종료합니다 (detect phase 완료)")
            .await;
        return Ok(IngestOutcome::default());
    }
    let stats = ingest_sessions(
        &config,
        &db,
        paths,
        &engine,
        &vault,
        min_turns,
        force,
        no_semantic,
        no_embed,
        &OutputFormat::Text,
        Some(sink),
    )
    .await?;
    sink.message(&format!(
        "{} ingested, {} skipped, {} errors.",
        stats.ingested, stats.skipped, stats.errors
    ))
    .await;
    sink.phase_complete(
        "parse_and_insert",
        Some(serde_json::json!({
            "ingested": stats.ingested,
            "skipped": stats.skipped,
            "errors": stats.errors,
        })),
    )
    .await;

    if stats.ingested == 0 && stats.errors > 0 {
        return Err(anyhow!("all sessions failed"));
    }

    let mut outcome = IngestOutcome {
        ingested: stats.ingested,
        skipped: stats.skipped,
        errors: stats.errors,
        skipped_min_turns: stats.skipped_min_turns,
        hook_failures: stats.hook_failures,
        new_session_ids: stats.new_session_ids,
        graph_nodes_added: None,
        graph_edges_added: None,
    };

    // P36 — cancel check between parse_and_insert and graph phase
    if sink.is_cancelled() {
        sink.message("취소 요청 — 부분 결과로 종료합니다 (parse_and_insert phase 완료)")
            .await;
        return Ok(outcome);
    }

    // ── graph phase (auto_graph) ──
    if auto_graph && !outcome.new_session_ids.is_empty() {
        sink.phase_start("graph").await;
        match secall_core::graph::extract::extract_for_sessions(
            &db,
            &config.vault.path,
            &outcome.new_session_ids,
        ) {
            Ok(report) => {
                sink.message(&format!(
                    "graph: {} nodes / {} edges added ({} sessions processed).",
                    report.nodes_added, report.edges_added, report.sessions_processed
                ))
                .await;
                outcome.graph_nodes_added = Some(report.nodes_added);
                outcome.graph_edges_added = Some(report.edges_added);
                sink.phase_complete(
                    "graph",
                    Some(serde_json::json!({
                        "nodes_added": report.nodes_added,
                        "edges_added": report.edges_added,
                        "sessions_processed": report.sessions_processed,
                    })),
                )
                .await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "graph incremental failed");
                sink.message(&format!("graph incremental failed: {e}"))
                    .await;
                sink.phase_complete("graph", Some(serde_json::json!({ "error": e.to_string() })))
                    .await;
            }
        }
    }

    Ok(outcome)
}

/// ingest 핵심 로직 — sync.rs에서도 재사용
///
/// P36 — `sink` 가 `Some` 이면 file 단위 루프 시작과 vector/semantic sub-loop
/// 시작 지점에서 `is_cancelled()` 폴링하여 부분 누적 통계로 early return 한다.
/// CLI 경로(NoopSink) 는 항상 `false` 반환이므로 동작 변화 없음.
#[allow(clippy::too_many_arguments)]
pub async fn ingest_sessions(
    config: &Config,
    db: &Database,
    paths: Vec<PathBuf>,
    engine: &SearchEngine,
    vault: &Vault,
    min_turns: usize,
    force: bool,
    no_semantic: bool,
    no_embed: bool,
    format: &OutputFormat,
    sink: Option<&dyn ProgressSink>,
) -> Result<IngestStats> {
    let mut ingested = 0usize;
    let mut skipped = 0usize;
    let mut errors = 0usize;
    let mut skipped_min_turns = 0usize;
    let mut hook_failures = 0usize;
    let mut new_session_ids: Vec<String> = Vec::new();
    let mut error_details: Vec<IngestError> = Vec::new();

    // BM25/vault 완료 후 벡터 임베딩을 일괄 처리하기 위한 수집 목록.
    let mut vector_tasks: Vec<secall_core::ingest::Session> = Vec::new();

    let compiled_rules = compile_classification_rules(config)?;

    let total_paths = paths.len();
    for (path_idx, session_path) in paths.iter().enumerate() {
        // P36 — cancel check at top of file loop (safe: no DB tx open)
        if let Some(s) = sink {
            if s.is_cancelled() {
                s.message(&format!(
                    "취소 요청 — {}/{} 파일까지 처리 후 종료합니다",
                    path_idx, total_paths
                ))
                .await;
                return Ok(IngestStats {
                    ingested,
                    skipped,
                    errors,
                    skipped_min_turns,
                    hook_failures,
                    new_session_ids,
                    error_details,
                });
            }
            if total_paths > 0 {
                s.progress((path_idx as f32) / (total_paths as f32)).await;
            }
        }
        ingest_path(
            config,
            &compiled_rules,
            db,
            engine,
            vault,
            session_path,
            format,
            min_turns,
            force,
            &mut ingested,
            &mut skipped,
            &mut errors,
            &mut skipped_min_turns,
            &mut new_session_ids,
            &mut vector_tasks,
            &mut error_details,
            &mut hook_failures,
        );
    }

    // 벡터 인덱싱 일괄 처리 (BM25/vault와 분리하여 체감 속도 개선)
    if no_embed && !vector_tasks.is_empty() {
        eprintln!(
            "Skipping vector embedding for {} session(s) (--no-embed)",
            vector_tasks.len()
        );
        // 후속 semantic / wiki 단계가 길어질 수 있어 사용 끝난 핸들 즉시 해제.
        vector_tasks.clear();
    }
    if !no_embed && !vector_tasks.is_empty() {
        let cancelled = embed_vector_tasks(
            config,
            db,
            engine,
            &vector_tasks,
            &mut error_details,
            &mut errors,
            sink,
        )
        .await;
        if cancelled {
            return Ok(IngestStats {
                ingested,
                skipped,
                errors,
                skipped_min_turns,
                hook_failures,
                new_session_ids,
                error_details,
            });
        }
        // P47 — embed 단계 끝나면 Ollama embedding 모델을 즉시 unload
        unload_ollama_embed_model(config).await;
    }

    // 시맨틱 엣지 추출 (graph build 경유 아닌 ingest 직접 연동)
    let semantic_enabled = config.graph.semantic
        && config.graph.semantic_backend != "disabled"
        && config.embedding.backend != "none"
        && !no_semantic
        && !new_session_ids.is_empty();
    if semantic_enabled {
        // 임베딩 모델 unload — P37 Task 01: helper 로 분리하여 graph::run_rebuild 와 공유
        unload_embedding_model_if_needed(config).await;
        let cancelled = extract_semantic_edges_batch(config, db, &new_session_ids, sink).await;
        if cancelled {
            return Ok(IngestStats {
                ingested,
                skipped,
                errors,
                skipped_min_turns,
                hook_failures,
                new_session_ids,
                error_details,
            });
        }
    }

    Ok(IngestStats {
        ingested,
        skipped,
        errors,
        skipped_min_turns,
        hook_failures,
        new_session_ids,
        error_details,
    })
}

/// 분류 규칙(`config.ingest.classification.rules`)을 한 번만 컴파일.
///
/// regex 패턴 컴파일 실패 또는 `pattern`/`project` 둘 다 없는 룰은 fast-fail.
fn compile_classification_rules(config: &Config) -> Result<Vec<CompiledRule>> {
    let classification = &config.ingest.classification;
    classification
        .rules
        .iter()
        .map(|rule| {
            if let Some(pattern) = &rule.pattern {
                regex::Regex::new(pattern)
                    .map(|re| CompiledRule::Pattern(re, rule.session_type.clone()))
                    .map_err(|e| anyhow!("invalid regex pattern {:?}: {}", pattern, e))
            } else if let Some(project) = &rule.project {
                Ok(CompiledRule::Project(project.clone(), rule.session_type.clone()))
            } else {
                Err(anyhow!(
                    "classification rule missing both 'pattern' and 'project' fields (session_type: {:?})",
                    rule.session_type
                ))
            }
        })
        .collect()
}

/// 1:1 파서 fast-dedup 힌트 키.
///
/// CodexParser 는 `rollout-<timestamp>-<uuid>.jsonl` 파일명에서 후행 uuid 만
/// session id 로 저장한다. dedup 힌트도 동일 규칙을 써야 stem != stored id 로
/// codex 세션 중복/오픈 감지가 빗나가 매번 재인제스트되는 것을 막는다. 그래서
/// codex 의 `fallback_session_id`(rollout- prefix + trailing uuid 정규화)를 그대로
/// 공유한다. uuid 형태가 아닌 다른 1:1 파서 파일명은 그대로 유지된다.
fn fast_dedup_key(session_path: &Path) -> String {
    session_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(secall_core::ingest::codex::fallback_session_id)
        .unwrap_or_default()
}

/// 세션 ID 의 앞 8자를 char 경계 안전하게 잘라 반환한다.
///
/// `&id[..8.min(id.len())]` 슬라이싱은 len<8 만 방어할 뿐 byte offset 8 이
/// UTF-8 char 경계가 아닐 때(비-ASCII/멀티바이트 ID) panic 한다. 로그·진행
/// 출력용 짧은 식별자이므로 char 단위로 앞 8자를 취해 절대 panic 하지 않게 한다.
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// 단일 파일/아카이브에 여러 대화를 담을 수 있어 반드시 `parse_all()` 1:N
/// 경로로 인제스트해야 하는 agent 종류인지 판정한다.
///
/// GeminiWeb ZIP 은 대화 N개를 담을 수 있으므로 `parse()` 1:1 경로로 라우팅되면
/// 첫 대화만 남고 나머지 N-1개가 조용히 유실된다(#6). ClaudeAi/ChatGpt export 도 동일.
fn uses_multi_session_path(kind: AgentKind) -> bool {
    matches!(
        kind,
        AgentKind::ClaudeAi | AgentKind::ChatGpt | AgentKind::GeminiWeb
    )
}

/// 단일 경로의 detect/parse/ingest_single_session 처리.
///
/// ClaudeAi/ChatGpt/GeminiWeb 는 `parse_all()` 1:N 경로, 그 외는 filename-stem
/// 힌트로 중복 체크 후 `parse()` 1:1 경로. 카운터/에러 누적 모두 `&mut` 로 받음.
#[allow(clippy::too_many_arguments)]
fn ingest_path(
    config: &Config,
    compiled_rules: &[CompiledRule],
    db: &Database,
    engine: &SearchEngine,
    vault: &Vault,
    session_path: &Path,
    format: &OutputFormat,
    min_turns: usize,
    force: bool,
    ingested: &mut usize,
    skipped: &mut usize,
    errors: &mut usize,
    skipped_min_turns: &mut usize,
    new_session_ids: &mut Vec<String>,
    vector_tasks: &mut Vec<secall_core::ingest::Session>,
    error_details: &mut Vec<IngestError>,
    hook_failures: &mut usize,
) {
    // detect_parser()를 한 번 호출 — 포맷 탐지와 라우팅을 동시에 결정
    let parser = match detect_parser(session_path) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(path = %session_path.display(), error = %e, "failed to detect session format");
            error_details.push(IngestError {
                path: session_path.display().to_string(),
                session_id: None,
                phase: IngestPhase::Detection,
                message: e.to_string(),
            });
            *errors += 1;
            return;
        }
    };

    // ClaudeAi/ChatGpt/GeminiWeb 는 항상 parse_all() 경로 (1:N)
    // agent_kind()로 판단하여 포맷·인코딩 방식과 무관하게 정확히 라우팅
    // (GeminiWeb ZIP 은 N개 대화를 담을 수 있어 parse() 1:1 경로면 첫 대화만 남고 나머지 유실됨)
    if uses_multi_session_path(parser.agent_kind()) {
        match parser.parse_all(session_path) {
            Ok(sessions) => {
                eprintln!(
                    "Parsed {} conversations from {}",
                    sessions.len(),
                    session_path.display()
                );
                for session in sessions {
                    ingest_single_session(
                        config,
                        compiled_rules,
                        db,
                        engine,
                        vault,
                        session,
                        None,
                        format,
                        min_turns,
                        force,
                        ingested,
                        skipped,
                        errors,
                        skipped_min_turns,
                        new_session_ids,
                        vector_tasks,
                        error_details,
                        hook_failures,
                    );
                }
            }
            Err(e) => {
                tracing::warn!(path = %session_path.display(), error = %e, "failed to parse multi-session file");
                error_details.push(IngestError {
                    path: session_path.display().to_string(),
                    session_id: None,
                    phase: IngestPhase::Parsing,
                    message: e.to_string(),
                });
                *errors += 1;
            }
        }
        return;
    }

    // 1:1 파서: filename-stem 힌트로 빠른 중복 체크 (--force 시 스킵)
    // codex 는 `rollout-` prefix 를 벗긴 id 로 저장되므로 힌트도 정규화한다.
    // Defer replacing an open session until its parsed ID and fork boundary
    // have been checked. A filename hint alone is not proof of identity.
    let mut refresh_open = None;
    if !force {
        let session_id_owned = fast_dedup_key(session_path);
        let session_id_hint = session_id_owned.as_str();

        match db.session_exists(session_id_hint) {
            Ok(true) => {
                // 오픈 세션(end_time IS NULL)이면 파일이 변경됐을 수 있으므로 재인제스트
                match db.is_session_open(session_id_hint) {
                    Ok(true) => {
                        refresh_open = Some(session_id_hint.to_owned());
                        tracing::debug!(session = session_id_hint, "re-ingesting open session");
                    }
                    Ok(false) => {
                        *skipped += 1;
                        return;
                    }
                    Err(e) => {
                        tracing::warn!(session = session_id_hint, "open check failed: {}", e);
                        *skipped += 1;
                        return;
                    }
                }
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(path = %session_path.display(), error = %e, "DB check failed, skipping");
                error_details.push(IngestError {
                    path: session_path.display().to_string(),
                    session_id: None,
                    phase: IngestPhase::DuplicateCheck,
                    message: e.to_string(),
                });
                *errors += 1;
                return;
            }
        }
    }

    let parsed = if parser.agent_kind() == AgentKind::ClaudeCode {
        secall_core::ingest::claude::parse_with_fork(session_path)
    } else {
        parser
            .parse(session_path)
            .map(|session| (session, None))
            .map_err(Into::into)
    };
    match parsed {
        Ok((session, fork)) => {
            let force = force || refresh_open.as_deref() == Some(session.id.as_str());
            ingest_single_session(
                config,
                compiled_rules,
                db,
                engine,
                vault,
                session,
                fork,
                format,
                min_turns,
                force,
                ingested,
                skipped,
                errors,
                skipped_min_turns,
                new_session_ids,
                vector_tasks,
                error_details,
                hook_failures,
            );
        }
        Err(e) => {
            tracing::warn!(path = %session_path.display(), error = %e, "failed to parse session file");
            error_details.push(IngestError {
                path: session_path.display().to_string(),
                session_id: None,
                phase: IngestPhase::Parsing,
                message: e.to_string(),
            });
            *errors += 1;
        }
    }
}

/// 수집된 벡터 task 를 일괄 임베딩. 취소 시 `true` 반환 (caller 가 early return).
///
/// P36 — sub-loop 진입 시점에 cancel 폴링. 기존 메시지/카운터 의미 동일.
async fn embed_vector_tasks(
    config: &Config,
    db: &Database,
    engine: &SearchEngine,
    vector_tasks: &[secall_core::ingest::Session],
    error_details: &mut Vec<IngestError>,
    errors: &mut usize,
    sink: Option<&dyn ProgressSink>,
) -> bool {
    let total = vector_tasks.len();
    eprintln!("Embedding {total} session(s)...");
    let tz = config.timezone();
    for (i, session) in vector_tasks.iter().enumerate() {
        // P36 — cancel check at top of embedding sub-loop
        if let Some(s) = sink {
            if s.is_cancelled() {
                s.message(&format!(
                    "취소 요청 — embedding {}/{} 후 종료합니다",
                    i, total
                ))
                .await;
                return true;
            }
        }
        let short = short_id(&session.id);
        eprintln!(
            "  [{}/{total}] {short} ({} turns)",
            i + 1,
            session.turns.len()
        );
        if let Err(e) = engine.index_session_vectors(db, session, tz).await {
            tracing::warn!(session = short.as_str(), error = %e, "vector embedding failed");
            error_details.push(IngestError {
                path: String::new(),
                session_id: Some(session.id.clone()),
                phase: IngestPhase::Indexing,
                message: e.to_string(),
            });
            *errors += 1;
        }
    }
    false
}

/// 신규 세션들의 시맨틱 엣지 일괄 추출. 취소 시 `true` 반환.
///
/// 호출 전 caller 가 semantic_enabled 가드와 embedding 모델 unload 수행.
async fn extract_semantic_edges_batch(
    config: &Config,
    db: &Database,
    new_session_ids: &[String],
    sink: Option<&dyn ProgressSink>,
) -> bool {
    eprintln!(
        "Extracting semantic edges for {} session(s)...",
        new_session_ids.len()
    );
    let total_sem = new_session_ids.len();
    // P37 rework — graph rebuild 와 동일하게 sub-loop 진입 시 timestamp 한 번 계산.
    // 성공한 세션마다 같은 값으로 `semantic_extracted_at` 갱신 → 새 세션도
    // `--retry-failed` 후속 실행 시 NULL 로 잡히지 않도록 한다.
    let semantic_now_secs = chrono::Utc::now().timestamp();
    for (sem_idx, session_id) in new_session_ids.iter().enumerate() {
        // P36 — cancel check at top of semantic loop (before LLM-ish call)
        if let Some(s) = sink {
            if s.is_cancelled() {
                s.message(&format!(
                    "취소 요청 — semantic {}/{} 후 종료합니다",
                    sem_idx, total_sem
                ))
                .await;
                return true;
            }
        }
        let short_owned = short_id(session_id);
        let short = short_owned.as_str();
        // P37 Task 01: 단일 세션 helper 로 추출 (rebuild 경로와 동일 helper).
        // 동작 변경 없음 — 기존 tracing::warn/debug 메시지 그대로 보존.
        match extract_one_session_semantic(db, config, session_id).await {
            ExtractOneResult::Extracted(n) => {
                eprintln!("  [{}/{}] {} — {} edges", sem_idx + 1, total_sem, short, n);
                tracing::debug!(session = short, edges = n, "semantic edges extracted");
                // P37 rework — 추출 성공 세션은 timestamp 갱신.
                // graph rebuild 경로(graph.rs:280) 와 동일 동작 → ingest 후 NULL 로 남지 않음.
                // 갱신 실패는 자가 치유 (다음 retry-failed 가 다시 처리) — warn 만 남김.
                if let Err(e) = db.update_semantic_extracted_at(session_id, semantic_now_secs) {
                    tracing::warn!(
                        session = short,
                        error = %e,
                        "failed to update semantic_extracted_at"
                    );
                }
            }
            ExtractOneResult::Skipped(reason) => {
                eprintln!(
                    "  [{}/{}] {} — skipped ({})",
                    sem_idx + 1,
                    total_sem,
                    short,
                    reason
                );
                tracing::debug!(session = short, "semantic extraction skipped: {}", reason)
            }
            ExtractOneResult::Failed(e) => {
                eprintln!(
                    "  [{}/{}] {} — FAILED: {}",
                    sem_idx + 1,
                    total_sem,
                    short,
                    e
                );
                tracing::warn!(session = short, "semantic extraction skipped: {}", e)
            }
        }
    }
    false
}

/// P37 Task 01 — 단일 세션 시맨틱 엣지 추출 결과.
///
/// `ingest::ingest_sessions` 의 시맨틱 sub-loop 와
/// `graph::run_rebuild` 가 동일 helper 를 사용하기 위한 공통 반환 타입.
pub enum ExtractOneResult {
    /// 추출 성공. payload 는 새로 저장된 엣지 수.
    Extracted(usize),
    /// vault 파일 누락/파싱 실패 등으로 추출 자체를 시도하지 않음.
    /// reason 은 사용자/로그에 노출 가능한 짧은 설명.
    Skipped(String),
    /// 추출 시도했지만 LLM/DB 등 외부 호출 실패.
    Failed(anyhow::Error),
}

/// P37 Task 01 — 단일 세션의 시맨틱 엣지를 추출한다.
///
/// ingest 와 graph rebuild 가 공유하는 helper. vault 마크다운을 읽어
/// frontmatter + body 를 파싱하고 `extract_and_store` 호출.
/// 동작 변경 없음 — 기존 ingest 시맨틱 sub-loop 의 분기 의미를 그대로 옮김.
pub async fn extract_one_session_semantic(
    db: &Database,
    config: &Config,
    session_id: &str,
) -> ExtractOneResult {
    let short_owned = short_id(session_id);
    let short = short_owned.as_str();

    let vault_path_opt = match db.get_session_vault_path(session_id) {
        Ok(vp) => vp,
        Err(e) => {
            tracing::warn!(session = short, "DB error reading vault path: {}", e);
            return ExtractOneResult::Skipped(format!("DB error reading vault path: {e}"));
        }
    };

    let md_path = match vault_path_opt {
        Some(vp) => config.vault.path.join(&vp),
        None => {
            tracing::debug!(
                session = short,
                "no vault path, skipping semantic extraction"
            );
            return ExtractOneResult::Skipped("no vault path".to_string());
        }
    };

    let content = match std::fs::read_to_string(&md_path) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(session = short, "failed to read vault file: {}", e);
            return ExtractOneResult::Skipped(format!("failed to read vault file: {e}"));
        }
    };

    let fm = match secall_core::ingest::markdown::parse_session_frontmatter(&content) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(session = short, "failed to parse frontmatter: {}", e);
            return ExtractOneResult::Skipped(format!("failed to parse frontmatter: {e}"));
        }
    };

    let body = secall_core::ingest::markdown::extract_body_text(&content);
    match secall_core::graph::semantic::extract_and_store(db, &config.graph, &fm, &body).await {
        Ok(n) => ExtractOneResult::Extracted(n),
        Err(e) => ExtractOneResult::Failed(anyhow::anyhow!(e)),
    }
}

/// P37 Task 01 — 시맨틱 추출 직전 임베딩 모델 unload.
///
/// 16GB 시스템에서 qwen3-embedding(임베딩) 와 gemma4(LLM) 동시 로드 시
/// OOM 위험을 줄이기 위해 시맨틱 backend 가 ollama 인 경우에만 발사.
/// ingest 와 graph rebuild 둘 다 진입 시점에 한 번 호출한다.
pub async fn unload_embedding_model_if_needed(config: &Config) {
    if config.embedding.backend != "ollama" || config.graph.semantic_backend != "ollama" {
        return;
    }
    let embed_model = config
        .embedding
        .ollama_model
        .as_deref()
        .unwrap_or("qwen3-embedding:0.6b");
    let ollama_url = config
        .embedding
        .ollama_url
        .as_deref()
        .unwrap_or("http://localhost:11434");
    let unload_url = format!("{}/api/generate", ollama_url.trim_end_matches('/'));
    let body = serde_json::json!({"model": embed_model, "keep_alive": 0});
    match secall_core::http_post_json(&unload_url, &body).await {
        Ok(_) => tracing::debug!(
            model = embed_model,
            "unloaded embedding model before semantic extraction"
        ),
        Err(e) => tracing::debug!(model = embed_model, "embedding model unload skipped: {}", e),
    }
}

/// P47 — embed 단계 종료 후 Ollama embedding 모델 즉시 unload.
/// graph semantic 단계 진입 여부와 무관하게 ollama 백엔드 사용 시 항상 호출.
/// cloud / ort / openvino / openai 는 keep_alive 개념이 없으므로 early return.
pub async fn unload_ollama_embed_model(config: &Config) {
    if config.embedding.backend != "ollama" {
        return;
    }
    let embed_model = config
        .embedding
        .ollama_model
        .as_deref()
        .unwrap_or("qwen3-embedding:0.6b");
    let ollama_url = config
        .embedding
        .ollama_url
        .as_deref()
        .unwrap_or("http://localhost:11434");
    let unload_url = format!("{}/api/generate", ollama_url.trim_end_matches('/'));
    let body = serde_json::json!({"model": embed_model, "keep_alive": 0});
    if let Err(e) = secall_core::http_post_json(&unload_url, &body).await {
        tracing::debug!(model = embed_model, error = %e, "embed model unload skipped");
    } else {
        tracing::debug!(model = embed_model, "unloaded embedding model after ingest");
    }
}

/// 분류 규칙 — regex 패턴 또는 project 이름 매칭
pub(crate) enum CompiledRule {
    Pattern(regex::Regex, String),
    Project(String, String),
}

/// 컴파일된 규칙, 첫 번째 user turn 내용, 세션 project로 session_type 결정.
pub(crate) fn apply_classification(
    compiled_rules: &[CompiledRule],
    first_user_content: &str,
    project: Option<&str>,
    default_type: &str,
) -> String {
    if compiled_rules.is_empty() {
        return default_type.to_string();
    }
    compiled_rules
        .iter()
        .find_map(|rule| match rule {
            CompiledRule::Pattern(re, session_type) => {
                if re.is_match(first_user_content) {
                    Some(session_type.clone())
                } else {
                    None
                }
            }
            CompiledRule::Project(proj, session_type) => {
                if project.map(|p| p == proj).unwrap_or(false) {
                    Some(session_type.clone())
                } else {
                    None
                }
            }
        })
        .unwrap_or_else(|| default_type.to_string())
}

/// 단일 Session을 vault + BM25 + 벡터 목록에 ingest
#[allow(clippy::too_many_arguments)]
fn ingest_single_session(
    config: &Config,
    compiled_rules: &[CompiledRule],
    db: &Database,
    engine: &SearchEngine,
    vault: &Vault,
    mut session: secall_core::ingest::Session,
    fork: Option<secall_core::ingest::claude::ClaudeFork>,
    format: &OutputFormat,
    min_turns: usize,
    force: bool,
    ingested: &mut usize,
    skipped: &mut usize,
    errors: &mut usize,
    skipped_min_turns: &mut usize,
    new_session_ids: &mut Vec<String>,
    vector_tasks: &mut Vec<secall_core::ingest::Session>,
    error_details: &mut Vec<IngestError>,
    hook_failures: &mut usize,
) {
    // P49: TMPDIR / secall 자기참조 노이즈 세션 차단
    if let Some(reason) = secall_core::ingest::is_noise_session(&session) {
        tracing::info!(
            session = &session.id,
            cwd = ?session.cwd,
            reason = reason,
            "skipping noise session"
        );
        *skipped += 1;
        return;
    }

    // 턴 수 필터 — min_turns > 0 이면 짧은 세션 skip
    if min_turns > 0 && session.turns.len() < min_turns {
        *skipped_min_turns += 1;
        return;
    }

    let fork = if session.agent == AgentKind::ClaudeCode {
        match db.prepare_claude_fork(&mut session, fork) {
            Ok(value) => value,
            Err(e) => {
                error_details.push(IngestError {
                    path: String::new(),
                    session_id: Some(session.id.clone()),
                    phase: IngestPhase::DuplicateCheck,
                    message: e.to_string(),
                });
                *errors += 1;
                return;
            }
        }
    } else {
        None
    };

    // 세션 분류: 첫 번째 user turn의 내용 또는 project 이름을 규칙과 매칭
    {
        let first_user_content = session
            .turns
            .iter()
            .find(|t| t.role == secall_core::ingest::Role::User)
            .map(|t| t.content.as_str())
            .unwrap_or("");
        session.session_type = apply_classification(
            compiled_rules,
            first_user_content,
            session.project.as_deref(),
            &config.ingest.classification.default,
        );
    }

    // 실제 session.id 기준 중복 체크 (--force 시 기존 데이터 삭제 후 재삽입)
    // compact 후 turn 수가 크게 증가한 경우 자동 재인제스트
    match db.session_exists(&session.id) {
        Ok(true) if !force => {
            // DB turn 수와 파싱된 turn 수 비교 — compact 이후 turn 누락 감지
            let db_turn_count = match db.count_turns_for_session(&session.id) {
                Ok(count) => count,
                Err(e) => {
                    tracing::warn!(session = &session.id, error = %e, "failed to count turns, skipping");
                    *skipped += 1;
                    return;
                }
            };
            if session.turns.len() > db_turn_count + 10 && session.turns.len() > db_turn_count * 2 {
                tracing::info!(
                    session = &session.id,
                    db_turns = db_turn_count,
                    parsed_turns = session.turns.len(),
                    "re-ingesting session with significantly more turns"
                );
                if let Err(e) = db.delete_session_full(&session.id) {
                    tracing::warn!(session = &session.id, error = %e, "failed to delete session for auto re-ingest");
                    *errors += 1;
                    return;
                }
                // 아래로 계속 진행하여 재인제스트
            } else {
                *skipped += 1;
                return;
            }
        }
        Ok(true) => {
            // --force: 기존 세션 데이터 삭제 (turns, vectors 포함)
            if let Err(e) = db.delete_session_full(&session.id) {
                tracing::warn!(session = &session.id, error = %e, "failed to delete existing session for --force");
                error_details.push(IngestError {
                    path: String::new(),
                    session_id: Some(session.id.clone()),
                    phase: IngestPhase::DuplicateCheck,
                    message: e.to_string(),
                });
                *errors += 1;
                return;
            }
            tracing::info!(
                session = &session.id,
                "deleted existing session for re-ingest"
            );
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(session = &session.id, error = %e, "DB check failed, skipping");
            error_details.push(IngestError {
                path: String::new(),
                session_id: Some(session.id.clone()),
                phase: IngestPhase::DuplicateCheck,
                message: e.to_string(),
            });
            *errors += 1;
            return;
        }
    }

    // 1. vault 파일 쓰기
    let tz = config.timezone();
    let rel_path = match vault.write_session_with_fork(&session, tz, fork.as_ref()) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(session = &session.id, error = %e, "vault write failed");
            error_details.push(IngestError {
                path: String::new(),
                session_id: Some(session.id.clone()),
                phase: IngestPhase::VaultWrite,
                message: e.to_string(),
            });
            *errors += 1;
            return;
        }
    };

    let vault_path_str = rel_path.to_string_lossy().to_string();

    // 2. BM25 인덱싱 + vault_path 저장 (트랜잭션)
    let bm25_result = db.with_transaction(|| {
        let stats = engine.index_session_bm25(db, &session)?;
        db.update_session_vault_path(&session.id, &vault_path_str)?;
        if let Some(fork) = &fork {
            if fork.child_id == session.id {
                db.save_claude_fork(fork)?;
            }
        }
        Ok(stats)
    });

    let index_stats = match bm25_result {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(session = &session.id, error = %e, "indexing failed, rolling back");
            if let Err(rm_err) = std::fs::remove_file(config.vault.path.join(&rel_path)) {
                tracing::warn!(error = %rm_err, "failed to cleanup vault file");
            }
            error_details.push(IngestError {
                path: String::new(),
                session_id: Some(session.id.clone()),
                phase: IngestPhase::Indexing,
                message: e.to_string(),
            });
            *errors += 1;
            return;
        }
    };

    let abs_path = config.vault.path.join(&rel_path);
    print_ingest_result(&session, &abs_path, &index_stats, format);
    *ingested += 1;
    new_session_ids.push(session.id.clone());

    if let Err(e) = run_post_ingest_hook(config, &session, &abs_path, tz) {
        let short = short_id(&session.id);
        tracing::warn!(session = short.as_str(), error = %e, "post-ingest hook failed");
        *hook_failures += 1;
    }

    // 3. 벡터 임베딩을 위해 수집 (skip_embed_types에 포함된 session_type은 제외)
    let skip_embed = config
        .ingest
        .classification
        .skip_embed_types
        .contains(&session.session_type);
    if !skip_embed {
        vector_tasks.push(session);
    }
}

fn collect_paths(path: Option<&str>, auto: bool, cwd: Option<&Path>) -> Result<Vec<PathBuf>> {
    if auto {
        if let Some(cwd) = cwd {
            find_sessions_for_cwd(cwd)
        } else {
            // Collect sessions from all supported agents
            let mut paths = find_claude_sessions(None)?;
            paths.extend(find_codex_sessions(None)?);
            paths.extend(find_gemini_sessions(None)?);
            Ok(paths)
        }
    } else if let Some(p) = path {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            Ok(vec![pb])
        } else if pb.is_dir() {
            let mut paths = find_claude_sessions(Some(&pb))?;
            paths.extend(find_codex_sessions(Some(&pb))?);
            paths.extend(find_gemini_sessions(Some(&pb))?);
            Ok(paths)
        } else if pb.is_absolute() || p.contains('/') || pb.extension().is_some() {
            // 경로 구문을 가지지만 존재하지 않는 경우 → 그대로 전달해 Detection 단계에서 에러 리포트 생성
            Ok(vec![pb])
        } else {
            // 확장자/슬래시 없는 짧은 문자열 → 세션 ID로 조회
            find_session_by_id(p)
        }
    } else {
        Err(anyhow!("Provide a path, session ID, or use --auto"))
    }
}

fn find_session_by_id(id: &str) -> Result<Vec<PathBuf>> {
    let base = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude")
        .join("projects");

    if !base.exists() {
        return Ok(Vec::new());
    }

    let mut found = Vec::new();
    for entry in walkdir::WalkDir::new(&base)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let p = entry.path();
        if p.extension().map(|e| e == "jsonl").unwrap_or(false) {
            let stem = p.file_stem().unwrap_or_default().to_string_lossy();
            if stem == id
                || stem.starts_with(&format!("{id}_"))
                || stem.starts_with(&format!("{id}-"))
            {
                found.push(p.to_path_buf());
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    fn pattern_rules(patterns: &[(&str, &str)]) -> Vec<CompiledRule> {
        patterns
            .iter()
            .map(|(p, t)| CompiledRule::Pattern(Regex::new(p).unwrap(), t.to_string()))
            .collect()
    }

    fn project_rules(projects: &[(&str, &str)]) -> Vec<CompiledRule> {
        projects
            .iter()
            .map(|(p, t)| CompiledRule::Project(p.to_string(), t.to_string()))
            .collect()
    }

    #[test]
    fn test_matches_first_rule() {
        let r = pattern_rules(&[("^\\[자동화\\]", "automated")]);
        assert_eq!(
            apply_classification(&r, "[자동화] 월간 보고", None, "interactive"),
            "automated"
        );
    }

    #[test]
    fn test_matches_second_rule() {
        let r = pattern_rules(&[("^\\[자동화\\]", "automated"), ("^# Wiki", "automated")]);
        assert_eq!(
            apply_classification(&r, "# Wiki Update", None, "interactive"),
            "automated"
        );
    }

    #[test]
    fn test_no_match_uses_default() {
        let r = pattern_rules(&[("^\\[자동화\\]", "automated")]);
        assert_eq!(
            apply_classification(&r, "일반 질문입니다", None, "interactive"),
            "interactive"
        );
    }

    #[test]
    fn test_empty_rules_returns_default() {
        assert_eq!(
            apply_classification(&[], "아무 내용", None, "interactive"),
            "interactive"
        );
    }

    #[test]
    fn test_empty_content() {
        let r = pattern_rules(&[("^\\[자동화\\]", "automated")]);
        assert_eq!(
            apply_classification(&r, "", None, "interactive"),
            "interactive"
        );
    }

    #[test]
    fn test_first_match_wins() {
        let r = pattern_rules(&[("test", "type-a"), ("test", "type-b")]);
        assert_eq!(
            apply_classification(&r, "test content", None, "default"),
            "type-a"
        );
    }

    #[test]
    fn test_project_rule_matches() {
        let r = project_rules(&[("macbook", "automated")]);
        assert_eq!(
            apply_classification(&r, "아무 내용", Some("macbook"), "interactive"),
            "automated"
        );
    }

    #[test]
    fn test_project_rule_no_match() {
        let r = project_rules(&[("macbook", "automated")]);
        assert_eq!(
            apply_classification(&r, "아무 내용", Some("otherproject"), "interactive"),
            "interactive"
        );
    }

    #[test]
    fn test_project_rule_no_project_field() {
        let r = project_rules(&[("macbook", "automated")]);
        assert_eq!(
            apply_classification(&r, "아무 내용", None, "interactive"),
            "interactive"
        );
    }

    #[test]
    fn test_fast_dedup_key_strips_codex_rollout_prefix() {
        // codex 파일명 `rollout-<timestamp>-<uuid>.jsonl` → 저장 id 는 후행 uuid.
        // dedup 힌트도 동일 규칙(fallback_session_id 공유)으로 uuid 만 취해야 한다.
        let p = Path::new(
            "/home/u/.codex/sessions/rollout-2026-02-15T09-20-58-12345678-1234-1234-1234-123456789abc.jsonl",
        );
        assert_eq!(
            fast_dedup_key(p).as_str(),
            "12345678-1234-1234-1234-123456789abc"
        );
    }

    #[test]
    fn test_fast_dedup_key_keeps_non_codex_stem() {
        // uuid 형태가 아닌 다른 1:1 파서 파일명은 그대로 유지된다.
        let p = Path::new("/home/u/sessions/session-xyz.jsonl");
        assert_eq!(fast_dedup_key(p).as_str(), "session-xyz");
    }

    #[test]
    fn test_mixed_rules_project_wins_first() {
        let r = vec![
            CompiledRule::Project("macbook".to_string(), "automated".to_string()),
            CompiledRule::Pattern(
                Regex::new("^\\[자동화\\]").unwrap(),
                "automated".to_string(),
            ),
        ];
        // project 규칙이 앞에 있으므로 macbook 프로젝트는 project 규칙으로 먼저 매칭
        assert_eq!(
            apply_classification(&r, "일반 내용", Some("macbook"), "interactive"),
            "automated"
        );
    }

    #[test]
    fn test_short_id_ascii() {
        assert_eq!(short_id("22836c74f2ebe4cc"), "22836c74");
    }

    #[test]
    fn test_short_id_shorter_than_eight() {
        // 8자 미만 입력은 통째로 반환 (패닉/잘림 없음)
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(""), "");
    }

    #[test]
    fn test_short_id_multibyte_no_panic() {
        // #16 회귀: byte offset 8 이 char 경계가 아닌 비-ASCII id 도 패닉하지 않고
        // char 단위 앞 8자를 반환해야 한다 (`&id[..8]` 는 여기서 패닉했다).
        let id = "한글아이디테스트값"; // 각 char 3바이트 → byte 8 은 char 경계 아님
        let short = short_id(id);
        assert_eq!(short.chars().count(), 8);
        assert_eq!(short, "한글아이디테스트");
    }

    #[test]
    fn test_short_id_emoji_no_panic() {
        // 4바이트 char(이모지) 혼합 id 도 패닉 없이 앞 8 char 반환
        let short = short_id("😀😀😀😀😀😀😀😀😀😀");
        assert_eq!(short.chars().count(), 8);
    }

    #[test]
    fn test_multi_session_routing_includes_gemini_web() {
        // #6 회귀: GeminiWeb 은 반드시 parse_all() 1:N 경로로 라우팅되어야
        // ZIP 내 N개 대화가 모두 인제스트된다.
        assert!(uses_multi_session_path(AgentKind::GeminiWeb));
        assert!(uses_multi_session_path(AgentKind::ClaudeAi));
        assert!(uses_multi_session_path(AgentKind::ChatGpt));
        // 1:1 파서는 기존대로 parse() 경로 유지
        assert!(!uses_multi_session_path(AgentKind::Codex));
        assert!(!uses_multi_session_path(AgentKind::ClaudeCode));
        assert!(!uses_multi_session_path(AgentKind::GeminiCli));
        assert!(!uses_multi_session_path(AgentKind::OpenCode));
    }
}
