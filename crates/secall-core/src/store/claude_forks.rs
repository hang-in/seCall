//! Keep the first copy of a fork's prefix intact. In particular, ingesting a
//! fork by itself must not discard history just because the parent is absent.
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};

use super::{Database, SessionRepo};
use crate::ingest::{claude::ClaudeFork, AgentKind, Session, TokenUsage};

impl Database {
    /// Called in the same transaction as BM25 indexing and on vault reindex.
    pub fn save_claude_fork(&self, fork: &ClaudeFork) -> crate::error::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO claude_forks
             (child_id, parent_id, anchor_uuid, shared_turns, prefix_owner)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                fork.child_id,
                fork.parent_id,
                fork.anchor_uuid,
                fork.shared_turns,
                fork.prefix_owner
            ],
        )?;
        Ok(())
    }

    /// An already indexed child can own the common turns if it arrived first.
    fn early_child(&self, parent: &str) -> rusqlite::Result<Option<ClaudeFork>> {
        self.conn()
            .query_row(
                "SELECT child_id, anchor_uuid, shared_turns FROM claude_forks
             WHERE parent_id = ?1 AND prefix_owner = child_id
             ORDER BY shared_turns DESC, child_id LIMIT 1",
                [parent],
                |r| {
                    let child: String = r.get(0)?;
                    Ok(ClaudeFork {
                        parent_id: parent.into(),
                        child_id: child.clone(),
                        prefix_owner: child,
                        anchor_uuid: r.get(1)?,
                        shared_turns: r.get(2)?,
                    })
                },
            )
            .optional()
    }

    /// Called before any replacement of a session. Never renumber a stored
    /// turn: only change the incoming in-memory projection.
    pub fn prepare_claude_fork(
        &self,
        session: &mut Session,
        incoming: Option<ClaudeFork>,
    ) -> Result<Option<ClaudeFork>> {
        // Replacing a closed owner (--force) must not silently invalidate
        // references held by already indexed continuations.
        let protected: Option<usize> = self.conn().query_row(
            "SELECT MAX(shared_turns) FROM claude_forks WHERE prefix_owner = ?1",
            [&session.id],
            |r| r.get(0),
        )?;
        if let Some(n) = protected {
            ensure!(
                n > 0 && n <= session.turns.len(),
                "Claude fork owner lost shared turns"
            );
            self.verify_prefix(&session.id, &session.turns[..n])?;
        }
        let existing = self
            .conn()
            .query_row(
                "SELECT parent_id, anchor_uuid, shared_turns, prefix_owner
             FROM claude_forks WHERE child_id = ?1",
                [&session.id],
                |r| {
                    Ok(ClaudeFork {
                        parent_id: r.get(0)?,
                        child_id: session.id.clone(),
                        anchor_uuid: r.get(1)?,
                        shared_turns: r.get(2)?,
                        prefix_owner: r.get(3)?,
                    })
                },
            )
            .optional()?;
        ensure!(
            existing.is_none() || incoming.is_some(),
            "Claude fork lost parent metadata"
        );
        let fork = match incoming {
            Some(mut f) => {
                if let Some(earlier) = self.early_child(&f.parent_id)? {
                    ensure!(
                        earlier.shared_turns >= f.shared_turns,
                        "cannot split an already indexed Claude fork prefix"
                    );
                    f.prefix_owner = earlier.child_id;
                } else if self.session_exists(&f.parent_id)? {
                    f.prefix_owner = f.parent_id.clone();
                }
                f
            }
            None => match self.early_child(&session.id)? {
                Some(f) => f,
                None => return Ok(None),
            },
        };

        if let Some(old) = existing {
            ensure!(old == fork, "Claude fork lineage changed");
        }
        if fork.prefix_owner != session.id {
            let n = fork.shared_turns;
            ensure!(
                n > 0 && n < session.turns.len(),
                "invalid Claude fork boundary"
            );
            self.verify_prefix(&fork.prefix_owner, &session.turns[..n])?;
            session.turns.drain(..n);
            session.start_time = session.turns[0].timestamp.unwrap_or(session.start_time);
            session.total_tokens = TokenUsage::default();
            for (idx, turn) in session.turns.iter_mut().enumerate() {
                turn.index = idx as u32;
                if let Some(t) = &turn.tokens {
                    session.total_tokens.input += t.input;
                    session.total_tokens.output += t.output;
                    session.total_tokens.cached += t.cached;
                }
            }
        }
        Ok(Some(fork))
    }

    fn verify_prefix(&self, owner: &str, prefix: &[crate::ingest::Turn]) -> Result<()> {
        let meta = self.get_session_meta(owner)?;
        ensure!(
            meta.agent == AgentKind::ClaudeCode.as_str(),
            "fork owner is not Claude Code"
        );
        let mut stmt = self.conn().prepare(
            "SELECT turn_index, role, content, timestamp, thinking, tokens_in, tokens_out, tool_names
             FROM turns WHERE session_id = ?1 ORDER BY turn_index LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![owner, prefix.len()])?;
        for t in prefix {
            let Some(row) = rows.next()? else {
                anyhow::bail!("incomplete Claude fork prefix")
            };
            let tools: Vec<_> = t
                .actions
                .iter()
                .filter_map(|a| match a {
                    crate::ingest::Action::ToolUse { name, .. } => Some(name),
                    _ => None,
                })
                .collect();
            ensure!(
                row.get_ref(7)?.as_str()? == serde_json::to_string(&tools)?
                    && row.get::<_, u32>(0)? == t.index
                    && row.get_ref(1)?.as_str()? == t.role.as_str()
                    && row.get_ref(2)?.as_str()? == t.content
                    && row.get::<_, Option<String>>(3)? == t.timestamp.map(|ts| ts.to_rfc3339())
                    && row.get::<_, Option<String>>(4)? == t.thinking
                    && row.get::<_, u64>(5)? == t.tokens.as_ref().map_or(0, |t| t.input)
                    && row.get::<_, u64>(6)? == t.tokens.as_ref().map_or(0, |t| t.output),
                "Claude fork prefix differs at turn {}",
                t.index
            );
        }
        Ok(())
    }
}
