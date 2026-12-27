use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use chrono::DateTime;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::types::{Action, AgentKind, Role, Session, TokenUsage, Turn};
use super::SessionParser;

const TOOL_OUTPUT_MAX_CHARS: usize = 1000;

pub struct ClaudeCodeParser;

impl SessionParser for ClaudeCodeParser {
    fn can_parse(&self, path: &Path) -> bool {
        // Match ~/.claude/projects/**/*.jsonl pattern
        let path_str = path.to_string_lossy();
        (path_str.contains("/.claude/projects/") || path_str.contains("\\.claude\\projects\\"))
            && path.extension().map(|e| e == "jsonl").unwrap_or(false)
    }

    fn parse(&self, path: &Path) -> crate::error::Result<Session> {
        self.parse_with_lineage(path).map(|(session, _)| session)
    }

    fn parse_with_lineage(
        &self,
        path: &Path,
    ) -> crate::error::Result<(Session, Option<super::SessionFork>)> {
        parse_with_fork(path)
            .map(|(s, f)| (s, Some(super::SessionFork::Claude(f))))
            .map_err(|e| crate::error::SecallError::Parse {
                path: path.to_string_lossy().into_owned(),
                source: e,
            })
    }

    fn agent_kind(&self) -> AgentKind {
        AgentKind::ClaudeCode
    }
}

pub fn parse_claude_jsonl(path: &Path) -> Result<Session> {
    Ok(parse_with_fork(path)?.0)
}

/// The raw parent ID and the branch that actually stores the shared turns can
/// differ: a copied child can arrive on its own before the original file.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ClaudeFork {
    pub parent_id: String,
    pub child_id: String,
    pub anchor_uuid: String,
    pub shared_turns: usize,
    pub prefix_owner: String,
    pub shared_sha256: String,
}

/// An ordinary transcript can later become the owner of a fork. Keep a
/// rolling SHA-256 at each possible boundary in SQLite, not in the note.
#[derive(Clone, Debug)]
pub struct ClaudeSource {
    pub fork: Option<ClaudeFork>,
    pub(crate) prefixes: Vec<(usize, String, [u8; 32])>,
}

impl ClaudeSource {
    pub(crate) fn digest_at(&self, n: usize, anchor_uuid: &str) -> Result<String> {
        let (_, _, digest) = self
            .prefixes
            .iter()
            .find(|(count, id, _)| *count == n && id == anchor_uuid)
            .ok_or_else(|| anyhow!("unverified Claude fork anchor"))?;
        Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
    }
}

/// A renamed transcript is not a fork. Require a transition to the file UUID,
/// linked to an event already seen in the inherited part of this same file.
pub fn parse_with_fork(path: &Path) -> Result<(Session, ClaudeSource)> {
    let file = std::fs::File::open(path)?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut model: Option<String> = None;
    let mut cwd: Option<std::path::PathBuf> = None;
    let mut git_branch: Option<String> = None;
    let mut first_timestamp: Option<DateTime<chrono::Utc>> = None;
    let mut last_timestamp: Option<DateTime<chrono::Utc>> = None;
    let mut turns: Vec<Turn> = Vec::new();
    let mut total_tokens = TokenUsage::default();

    // Pending tool_use entries keyed by tool_use_id waiting for tool_result.
    // Value is (turn_index, action_index) so parallel tool calls spread across
    // multiple assistant lines are each attributed to the correct owning action.
    let mut pending_tool_uses: HashMap<String, (usize, usize)> = HashMap::new();

    // Assistant message ids already counted for tokens. claude-code splits one
    // assistant message (same message.id, identical usage object) across many
    // JSONL lines; count usage only the first time an id is seen.
    let mut seen_message_ids: HashSet<String> = HashSet::new();

    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let mut fork: Option<ClaudeFork> = None;
    // Hash full tool blocks before input summarization or output truncation.
    // Results may arrive out of order, so bind them to the owning turn.
    let mut tools: HashMap<usize, Sha256> = HashMap::new();
    let mut last_event = None;
    let mut chain = Sha256::new();
    let mut prefixes: Vec<(usize, String, [u8; 32])> = Vec::new();
    let mut seen_events = HashSet::new();
    let mut ambiguous_events = HashSet::new();
    let mut multiple_ancestors = false;
    let mut line_count = 0;

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        line_count += 1;

        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "JSON parse error (skipping line)");
                continue;
            }
        };

        let msg_type = match value["type"].as_str() {
            Some(t) => t,
            None => continue,
        };

        // Non-turn records (notably system events) can be the branch anchor.
        // Queue and UI metadata in between need not have a UUID at all.
        if let (Some(parent), Some(id)) = (session_id.as_deref(), value["sessionId"].as_str()) {
            let message = matches!(msg_type, "user" | "assistant") && value["isSidechain"] != true;
            if message && id != stem && id != parent {
                multiple_ancestors = true;
            }
            if message && fork.is_some() {
                anyhow::ensure!(id == stem, "ambiguous Claude fork history");
            }
            if message
                && id == stem
                && stem != parent
                && fork.is_none()
                && uuid::Uuid::try_parse(stem).is_ok()
                && uuid::Uuid::try_parse(parent).is_ok()
            {
                anyhow::ensure!(
                    !multiple_ancestors,
                    "nested Claude fork requires an explicit parent"
                );
                // Both files can share a date and project. The vault path uses
                // the first eight characters of each session ID.
                anyhow::ensure!(
                    !stem[..8].eq_ignore_ascii_case(&parent[..8]),
                    "Claude fork and parent share the same vault ID prefix"
                );
                let anchor = value["parentUuid"].as_str().unwrap_or("");
                let event = value["uuid"].as_str().unwrap_or("");
                anyhow::ensure!(
                    !turns.is_empty()
                        && last_event.as_deref() == Some(anchor)
                        && event != anchor
                        && uuid::Uuid::try_parse(event).is_ok()
                        && uuid::Uuid::try_parse(anchor).is_ok(),
                    "Claude session ID changed without a verifiable fork point"
                );
                fork = Some(ClaudeFork {
                    parent_id: parent.into(),
                    child_id: stem.into(),
                    anchor_uuid: anchor.into(),
                    shared_turns: turns.len(),
                    prefix_owner: stem.into(),
                    shared_sha256: String::new(),
                });
            }
        }
        // Extract timestamp
        let ts = value["timestamp"]
            .as_str()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));

        if let Some(t) = ts {
            if first_timestamp.is_none() {
                first_timestamp = Some(t);
            }
            last_timestamp = Some(t);
        }

        match msg_type {
            "user" => {
                // Extract session metadata from first user message
                if session_id.is_none() {
                    session_id = value["sessionId"].as_str().map(String::from);
                }
                if cwd.is_none() {
                    cwd = value["cwd"].as_str().map(std::path::PathBuf::from);
                }
                if git_branch.is_none() {
                    git_branch = value["gitBranch"].as_str().map(String::from);
                }

                let is_sidechain = value["isSidechain"].as_bool().unwrap_or(false);
                let message = &value["message"];
                let content_val = &message["content"];

                // Check if this is a tool_result message
                if content_val.is_array() {
                    let items = content_val.as_array().unwrap();
                    let has_tool_result = items
                        .iter()
                        .any(|item| item["type"].as_str() == Some("tool_result"));

                    if has_tool_result {
                        // Attach tool results to the owning assistant turn/action,
                        // located by tool_use_id. Parallel tool calls each emit their
                        // own result (often in separate user messages); remove only the
                        // matched id so the other pending outputs still resolve.
                        for item in items {
                            if item["type"].as_str() == Some("tool_result") {
                                let tool_use_id =
                                    item["tool_use_id"].as_str().unwrap_or("").to_string();
                                let output = extract_tool_result_content(&item["content"]);
                                let truncated = truncate_str(&output, TOOL_OUTPUT_MAX_CHARS);

                                // A result across the split belongs to an inherited
                                // action. Do not trim away that branch-specific data.
                                if let (Some(f), Some((idx, _))) =
                                    (&fork, pending_tool_uses.get(&tool_use_id))
                                {
                                    anyhow::ensure!(
                                        *idx >= f.shared_turns,
                                        "tool result crosses Claude fork point"
                                    );
                                }
                                // Locate the owning action by tool_use_id
                                if let Some((turn_idx, action_idx)) =
                                    pending_tool_uses.remove(&tool_use_id)
                                {
                                    tools
                                        .entry(turn_idx)
                                        .or_default()
                                        .update(serde_json::to_vec(item)?);
                                    if let Some(Action::ToolUse { output_summary, .. }) = turns
                                        .get_mut(turn_idx)
                                        .and_then(|turn| turn.actions.get_mut(action_idx))
                                    {
                                        *output_summary = truncated;
                                    }
                                }
                            }
                        }
                    }
                }

                // A tool_result may also contain user text. A result with no
                // text still participates in the event chain below.
                let text = extract_user_text(content_val);
                if !text.is_empty() {
                    turns.push(Turn {
                        index: turns.len() as u32,
                        role: Role::User,
                        timestamp: ts,
                        content: text,
                        actions: Vec::new(),
                        tokens: None,
                        thinking: None,
                        is_sidechain,
                    });
                }
            }

            "assistant" => {
                let message = &value["message"];

                // Extract model
                if model.is_none() {
                    model = message["model"].as_str().map(String::from);
                }

                let is_sidechain = value["isSidechain"].as_bool().unwrap_or(false);

                // De-duplicate token accounting by message.id: claude-code splits one
                // assistant message (same id, identical usage object) across many JSONL
                // lines (thinking, text, one per tool_use). Count usage and set the Turn
                // tokens only the first time a given message id is seen.
                let first_seen = match message["id"].as_str() {
                    Some(id) => seen_message_ids.insert(id.to_string()),
                    None => true, // no id: treat each line as its own message
                };

                // Parse usage
                let usage = &message["usage"];
                let tokens = if first_seen && !usage.is_null() {
                    let input = usage["input_tokens"].as_u64().unwrap_or(0);
                    let output = usage["output_tokens"].as_u64().unwrap_or(0);
                    let cached = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                    total_tokens.input += input;
                    total_tokens.output += output;
                    total_tokens.cached += cached;
                    Some(TokenUsage {
                        input,
                        output,
                        cached,
                    })
                } else {
                    None
                };

                // Parse content array
                let mut text_parts: Vec<String> = Vec::new();
                let mut actions: Vec<Action> = Vec::new();
                let mut thinking_parts: Vec<String> = Vec::new();
                let turn_index = turns.len();

                if let Some(content_arr) = message["content"].as_array() {
                    for item in content_arr {
                        match item["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = item["text"].as_str() {
                                    text_parts.push(t.to_string());
                                }
                            }
                            Some("thinking") => {
                                if let Some(t) = item["thinking"].as_str() {
                                    thinking_parts.push(t.to_string());
                                }
                            }
                            Some("tool_use") => {
                                tools
                                    .entry(turn_index)
                                    .or_default()
                                    .update(serde_json::to_vec(item)?);
                                let name = item["name"].as_str().unwrap_or("unknown").to_string();
                                let tool_use_id = item["id"].as_str().unwrap_or("").to_string();
                                let input_summary = summarize_tool_input(&name, &item["input"]);

                                let action_idx = actions.len();
                                if !tool_use_id.is_empty() {
                                    // Accumulate across lines of the same assistant
                                    // message; do NOT overwrite earlier parallel entries.
                                    pending_tool_uses
                                        .insert(tool_use_id.clone(), (turn_index, action_idx));
                                }

                                actions.push(Action::ToolUse {
                                    name,
                                    input_summary,
                                    output_summary: String::new(),
                                    tool_use_id: Some(tool_use_id),
                                });
                            }
                            _ => {}
                        }
                    }
                }

                let content = text_parts.join("\n\n");
                let thinking = if thinking_parts.is_empty() {
                    None
                } else {
                    Some(thinking_parts.join("\n\n"))
                };

                let turn = Turn {
                    index: turns.len() as u32,
                    role: Role::Assistant,
                    timestamp: ts,
                    content,
                    actions,
                    tokens,
                    thinking,
                    is_sidechain,
                };
                turns.push(turn);
            }

            _ => {}
        }

        // Different event boundaries can have the same number of turns.
        // Include links through the exact anchor, including system events
        // and tool results, without folding later events into its proof.
        if value["isSidechain"] != true {
            if let Some(id) = value["uuid"].as_str() {
                chain.update(serde_json::to_vec(&(msg_type, id, &value["parentUuid"]))?);
                last_event = Some(id.to_owned());
                if !seen_events.insert(id.to_owned()) {
                    ambiguous_events.insert(id.to_owned());
                }
                if !turns.is_empty() && uuid::Uuid::try_parse(id).is_ok() {
                    prefixes.push((turns.len(), id.to_owned(), chain.clone().finalize().into()));
                }
            }
        }
    }

    if line_count == 0 {
        return Err(anyhow!("empty session file"));
    }

    if turns.is_empty() {
        return Err(anyhow!(
            "claude session has no parseable turns: {}",
            path.display()
        ));
    }

    if let Some(branch) = &fork {
        anyhow::ensure!(
            turns.len() > branch.shared_turns,
            "Claude fork has no local turns"
        );
        session_id = Some(branch.child_id.clone());
    }
    let id = session_id
        .or_else(|| {
            // Derive from filename if not in content
            path.file_stem().and_then(|s| s.to_str()).map(String::from)
        })
        .unwrap_or_else(|| uuid_from_path(path));

    // Derive project from cwd
    let project = cwd
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .map(String::from);

    let start_time = first_timestamp.unwrap_or_else(chrono::Utc::now);
    let end_time = last_timestamp;

    // Compute the content digest after all tool results have been attached.
    prefixes.retain(|(_, id, _)| !ambiguous_events.contains(id));
    let mut hash = Sha256::new();
    let mut next = 0;
    for (n, _, digest) in &mut prefixes {
        while next < *n {
            hash.update(serde_json::to_vec(&turns[next])?);
            hash.update(tools.remove(&next).unwrap_or_default().finalize());
            next += 1;
        }
        *digest = hash.clone().chain_update(*digest).finalize().into();
    }
    let mut source = ClaudeSource {
        fork: None,
        prefixes,
    };
    if let Some(mut branch) = fork {
        branch.shared_sha256 = source.digest_at(branch.shared_turns, &branch.anchor_uuid)?;
        source.fork = Some(branch);
    }
    Ok((
        Session {
            id,
            agent: AgentKind::ClaudeCode,
            model,
            project,
            cwd,
            git_branch,
            host: Some(gethostname::gethostname().to_string_lossy().to_string()),
            start_time,
            end_time,
            turns,
            total_tokens,
            session_type: "interactive".to_string(),
            archived: false,
            archived_at: None,
        },
        source,
    ))
}

fn extract_user_text(content: &Value) -> String {
    if content.is_string() {
        return content.as_str().unwrap_or("").to_string();
    }
    if let Some(arr) = content.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|item| {
                if item["type"].as_str() == Some("text") {
                    item["text"].as_str().map(String::from)
                } else {
                    None
                }
            })
            .collect();
        return parts.join("\n");
    }
    String::new()
}

fn extract_tool_result_content(content: &Value) -> String {
    let raw = if content.is_string() {
        content.as_str().unwrap_or("").to_string()
    } else if let Some(arr) = content.as_array() {
        arr.iter()
            .filter_map(|item| {
                if item["type"].as_str() == Some("text") {
                    item["text"].as_str().map(String::from)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    };

    // Tool output (PowerShell/Bash) frequently carries ANSI color/cursor escapes
    // and stray control bytes. Strip them before the content is stored/truncated.
    strip_ansi(&raw)
}

fn re_ansi() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // CSI sequences (colors/cursor): ESC [ params intermediates final
        // OSC sequences (titles etc.): ESC ] ... (BEL | ST)
        // Other Fe two-char escapes: ESC + 0x40..0x5F (excluding [ which starts CSI)
        Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\x5c-\x5f])")
            .unwrap()
    })
}

/// Strip ANSI escape sequences and stray C0 control bytes (keeping only
/// newline and tab) from a string.
fn strip_ansi(s: &str) -> String {
    let no_esc = re_ansi().replace_all(s, "");
    no_esc
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

fn summarize_tool_input(tool_name: &str, input: &Value) -> String {
    match tool_name {
        "Bash" | "bash" => input["command"].as_str().unwrap_or("").to_string(),
        "Read" | "read" => input["file_path"].as_str().unwrap_or("").to_string(),
        "Edit" | "edit" | "MultiEdit" => input["file_path"].as_str().unwrap_or("").to_string(),
        "Write" | "write" => input["file_path"].as_str().unwrap_or("").to_string(),
        "Grep" | "grep" => {
            let pattern = input["pattern"].as_str().unwrap_or("");
            let path = input["path"].as_str().unwrap_or("");
            format!("{pattern} in {path}")
        }
        "Glob" | "glob" => input["pattern"].as_str().unwrap_or("").to_string(),
        _ => {
            // Generic: show first 200 chars of JSON
            let s = input.to_string();
            truncate_str(&s, 200)
        }
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let truncated: String = chars[..max].iter().collect();
        format!("{}...", truncated)
    }
}

fn uuid_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn write_jsonl(lines: &[&str]) -> NamedTempFile {
        let mut f = NamedTempFile::new().unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        f
    }

    #[test]
    fn fork_proof_requires_the_same_event_path_through_the_exact_anchor() {
        let user = "11111111-1111-4111-8111-111111111111";
        let anchor = "22222222-2222-4222-8222-222222222222";
        let other = "33333333-3333-4333-8333-333333333333";
        let parse = |first: &str, parent: &str, last: &str| {
            let f = write_jsonl(&[
                &format!(
                    r#"{{"type":"user","uuid":"{first}","message":{{"content":"same text"}}}}"#
                ),
                &format!(r#"{{"type":"system","uuid":"{anchor}","parentUuid":"{parent}"}}"#),
                &format!(r#"{{"type":"system","uuid":"{last}","parentUuid":"{anchor}"}}"#),
            ]);
            parse_with_fork(f.path()).unwrap().1
        };
        let owner = parse(user, user, other);
        let expected = owner.digest_at(1, anchor).unwrap();
        assert_ne!(expected, owner.digest_at(1, user).unwrap());
        assert_ne!(
            expected,
            parse(other, user, user).digest_at(1, anchor).unwrap()
        );
        assert_ne!(
            expected,
            parse(user, other, other).digest_at(1, anchor).unwrap()
        );
        assert_eq!(
            expected,
            parse(user, user, user).digest_at(1, anchor).unwrap()
        );
        assert!(parse(user, user, anchor).digest_at(1, anchor).is_err());
        assert!(owner.digest_at(1, "").is_err());
    }

    #[test]
    fn test_parse_basic_user_assistant() {
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Hello there"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"test-session-123","cwd":"/Users/user/myproject","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_1","model":"claude-opus-4-6","content":[{"type":"text","text":"Hello! How can I help?"}],"usage":{"input_tokens":5,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}},"timestamp":"2026-04-05T10:00:01Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        assert_eq!(session.id, "test-session-123");
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].role, Role::User);
        assert_eq!(session.turns[1].role, Role::Assistant);
        assert_eq!(session.model.as_deref(), Some("claude-opus-4-6"));
    }

    #[test]
    fn test_parse_tool_use() {
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Run ls"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"s1","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_1","model":"claude","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls -la","description":"List files"}}],"usage":{"input_tokens":5,"output_tokens":3}},"timestamp":"2026-04-05T10:00:01Z"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"file1.txt\nfile2.txt","is_error":false}]},"timestamp":"2026-04-05T10:00:02Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        // user + assistant (tool_result doesn't create new turn)
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[1].actions.len(), 1);
        if let Action::ToolUse {
            name,
            output_summary,
            ..
        } = &session.turns[1].actions[0]
        {
            assert_eq!(name, "Bash");
            assert!(output_summary.contains("file1.txt"));
        }
    }

    #[test]
    fn test_parse_thinking_block() {
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Think about this"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"s2","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_1","model":"claude","content":[{"type":"thinking","thinking":"Let me reason..."},{"type":"text","text":"Here is my answer"}],"usage":{"input_tokens":5,"output_tokens":8}},"timestamp":"2026-04-05T10:00:01Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        assert_eq!(
            session.turns[1].thinking.as_deref(),
            Some("Let me reason...")
        );
        assert!(session.turns[1].content.contains("Here is my answer"));
    }

    #[test]
    fn test_skip_invalid_lines() {
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Hello"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"s3","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"INVALID JSON LINE"#,
            r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-04-05T10:00:01Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        assert_eq!(session.turns.len(), 1); // Only the valid user turn
    }

    #[test]
    fn test_empty_file_returns_err() {
        let f = write_jsonl(&[]);
        let result = parse_claude_jsonl(f.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_no_parseable_turns_returns_err() {
        // File has valid JSON lines, but none are user/assistant turns
        // (e.g. workflow journal / summary event records). Must not
        // produce a junk Session with empty turns.
        let lines = &[
            r#"{"type":"summary","summary":"Some session summary","leafUuid":"abc-123"}"#,
            r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-04-05T10:00:01Z"}"#,
        ];
        let f = write_jsonl(lines);
        let result = parse_claude_jsonl(f.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_token_aggregation() {
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Q1"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"s4","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"m1","model":"claude","content":[{"type":"text","text":"A1"}],"usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":200}},"timestamp":"2026-04-05T10:00:01Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        assert_eq!(session.total_tokens.input, 100);
        assert_eq!(session.total_tokens.output, 50);
        assert_eq!(session.total_tokens.cached, 200);
    }

    #[test]
    fn test_split_assistant_message_counts_tokens_once() {
        // Real claude-code splits ONE assistant message (same message.id, an
        // identical usage object repeated on each line) across many JSONL lines:
        // a thinking line, a text line, one line per tool_use. Usage must be
        // counted ONCE, not once per line.
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Q"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"dedup1","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_dup","model":"claude","content":[{"type":"thinking","thinking":"hmm"}],"usage":{"input_tokens":100,"output_tokens":200,"cache_read_input_tokens":10}},"timestamp":"2026-04-05T10:00:01Z"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_dup","model":"claude","content":[{"type":"text","text":"answer"}],"usage":{"input_tokens":100,"output_tokens":200,"cache_read_input_tokens":10}},"timestamp":"2026-04-05T10:00:02Z"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_dup","model":"claude","content":[{"type":"tool_use","id":"toolu_x","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":100,"output_tokens":200,"cache_read_input_tokens":10}},"timestamp":"2026-04-05T10:00:03Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        // Counted once, not 3x (would be 300 / 600 / 30 before the fix).
        assert_eq!(session.total_tokens.input, 100);
        assert_eq!(session.total_tokens.output, 200);
        assert_eq!(session.total_tokens.cached, 10);
        // Only the first line of the split message carries the Turn tokens.
        let with_tokens = session
            .turns
            .iter()
            .filter(|t| t.role == Role::Assistant && t.tokens.is_some())
            .count();
        assert_eq!(with_tokens, 1);
    }

    #[test]
    fn test_parallel_tool_outputs_all_captured() {
        // Two parallel tool calls — here split across two lines of the same
        // assistant message.id, as real claude-code emits them — with their
        // results delivered in separate user messages. Both outputs must be
        // captured and attributed to the correct action; none silently dropped.
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Do two things"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"par1","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_par","model":"claude","content":[{"type":"tool_use","id":"toolu_a","name":"Bash","input":{"command":"echo a"}}],"usage":{"input_tokens":5,"output_tokens":3}},"timestamp":"2026-04-05T10:00:01Z"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_par","model":"claude","content":[{"type":"tool_use","id":"toolu_b","name":"Bash","input":{"command":"echo b"}}],"usage":{"input_tokens":5,"output_tokens":3}},"timestamp":"2026-04-05T10:00:02Z"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_a","content":"output AAA","is_error":false}]},"timestamp":"2026-04-05T10:00:03Z"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_b","content":"output BBB","is_error":false}]},"timestamp":"2026-04-05T10:00:04Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();

        // Collect each ToolUse output by its input command, across all turns.
        let mut out_a: Option<String> = None;
        let mut out_b: Option<String> = None;
        for turn in &session.turns {
            for action in &turn.actions {
                if let Action::ToolUse {
                    input_summary,
                    output_summary,
                    ..
                } = action
                {
                    match input_summary.as_str() {
                        "echo a" => out_a = Some(output_summary.clone()),
                        "echo b" => out_b = Some(output_summary.clone()),
                        _ => {}
                    }
                }
            }
        }
        let out_a = out_a.expect("tool_use a should exist");
        let out_b = out_b.expect("tool_use b should exist");
        // Both outputs captured and attributed to the right action.
        assert!(
            out_a.contains("AAA"),
            "expected AAA in a's output, got {out_a:?}"
        );
        assert!(
            out_b.contains("BBB"),
            "expected BBB in b's output, got {out_b:?}"
        );
    }

    #[test]
    fn test_user_message_tool_result_plus_text_keeps_text() {
        // A user message can carry BOTH a tool_result and a free-text block.
        // The text must NOT be dropped along with the tool_result handling.
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"Run it"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"mix1","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_1","model":"claude","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":5,"output_tokens":3}},"timestamp":"2026-04-05T10:00:01Z"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"file1.txt","is_error":false},{"type":"text","text":"actually stop and do X instead"}]},"timestamp":"2026-04-05T10:00:02Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();

        // The free-text alongside the tool_result must surface as a User turn.
        let user_texts: Vec<&str> = session
            .turns
            .iter()
            .filter(|t| t.role == Role::User)
            .map(|t| t.content.as_str())
            .collect();
        assert!(
            user_texts
                .iter()
                .any(|t| t.contains("actually stop and do X instead")),
            "user text alongside tool_result must not be dropped, got {user_texts:?}"
        );

        // The tool_result is still attached to the owning assistant action.
        if let Action::ToolUse { output_summary, .. } = &session.turns[1].actions[0] {
            assert!(output_summary.contains("file1.txt"));
        } else {
            panic!("expected tool use action");
        }
    }

    #[test]
    fn test_tool_output_ansi_escapes_stripped() {
        // Tool output with ANSI color codes must be stored with the escapes removed.
        let lines = &[
            r#"{"type":"user","message":{"role":"user","content":"color"},"timestamp":"2026-04-05T10:00:00Z","sessionId":"ansi1","cwd":"/tmp","gitBranch":"main","version":"1.0"}"#,
            r#"{"type":"assistant","message":{"role":"assistant","id":"msg_1","model":"claude","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"echo hi"}}],"usage":{"input_tokens":5,"output_tokens":3}},"timestamp":"2026-04-05T10:00:01Z"}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"\u001b[32mhello\u001b[0m","is_error":false}]},"timestamp":"2026-04-05T10:00:02Z"}"#,
        ];
        let f = write_jsonl(lines);
        let session = parse_claude_jsonl(f.path()).unwrap();
        if let Action::ToolUse { output_summary, .. } = &session.turns[1].actions[0] {
            assert_eq!(
                output_summary, "hello",
                "ANSI escapes must be stripped, got {output_summary:?}"
            );
        } else {
            panic!("expected tool use action");
        }
    }

    #[test]
    fn test_strip_ansi_helper() {
        // Simple color codes.
        assert_eq!(strip_ansi("\x1b[32mhello\x1b[0m"), "hello");
        // Multiple SGR params.
        assert_eq!(strip_ansi("a\x1b[1;31mb\x1b[0mc"), "abc");
        // OSC title sequence terminated by BEL.
        assert_eq!(strip_ansi("\x1b]0;title\x07done"), "done");
        // Stray control bytes dropped, but newline/tab preserved.
        assert_eq!(strip_ansi("x\ry\n\tz\x07"), "xy\n\tz");
        // Plain text untouched.
        assert_eq!(strip_ansi("plain text 123"), "plain text 123");
    }
}
