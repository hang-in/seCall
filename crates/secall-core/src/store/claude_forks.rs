//! Keep the first copy of a fork's prefix intact. In particular, ingesting a
//! fork by itself must not discard history just because the parent is absent.
use anyhow::{ensure, Result};
use rusqlite::{params, OptionalExtension};

use super::{Database, SessionRepo};
use crate::ingest::{
    claude::{ClaudeFork, ClaudeSource},
    AgentKind, Session, TokenUsage,
};

impl Database {
    /// Store raw transcript proofs only for a session that retains its prefix.
    pub fn save_claude_source(&self, id: &str, source: &ClaudeSource) -> crate::error::Result<()> {
        if let Some(fork) = &source.fork {
            if fork.child_id == id {
                self.save_claude_fork(fork)?;
            }
            if fork.prefix_owner != id {
                return Ok(());
            }
        }
        let mut insert = self.conn().prepare(
            "INSERT INTO claude_sources(session_id, turn_count, anchor_uuid, digest)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (n, uuid, digest) in &source.prefixes {
            insert.execute(params![id, n, uuid, &digest[..]])?;
        }
        Ok(())
    }

    /// Called in the same transaction as BM25 indexing and on vault reindex.
    pub fn save_claude_fork(&self, fork: &ClaudeFork) -> crate::error::Result<()> {
        self.conn().execute(
            "INSERT OR REPLACE INTO claude_forks
             (child_id, parent_id, anchor_uuid, shared_turns, prefix_owner, shared_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                fork.child_id,
                fork.parent_id,
                fork.anchor_uuid,
                fork.shared_turns,
                fork.prefix_owner,
                fork.shared_sha256
            ],
        )?;
        Ok(())
    }

    /// An already indexed child can own the common turns if it arrived first.
    fn early_child(&self, parent: &str) -> rusqlite::Result<Option<ClaudeFork>> {
        self.conn()
            .query_row(
                "SELECT child_id, anchor_uuid, shared_turns, shared_sha256 FROM claude_forks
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
                        shared_sha256: r.get(3)?,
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
        source: &mut ClaudeSource,
    ) -> Result<()> {
        let incoming = source.fork.clone();
        // Replacing a closed owner (--force) must not silently invalidate
        // references held by already indexed continuations.
        let mut protected = self.conn().prepare(
            "SELECT DISTINCT shared_turns, anchor_uuid, shared_sha256
             FROM claude_forks WHERE prefix_owner = ?1",
        )?;
        let mut rows = protected.query([&session.id])?;
        while let Some(row) = rows.next()? {
            let n: usize = row.get(0)?;
            let anchor = row.get_ref(1)?.as_str()?;
            ensure!(
                n > 0
                    && n <= session.turns.len()
                    && source.digest_at(n, anchor)? == row.get_ref(2)?.as_str()?,
                "Claude fork owner lost or changed shared turns"
            );
            // A trimmed note can be restored before its missing owner. In
            // that case all protected boundaries still have to match above.
            if self.session_exists(&session.id)? {
                self.verify_prefix(&session.id, &session.turns[..n], anchor, source)?;
            }
        }
        let existing = self
            .conn()
            .query_row(
                "SELECT parent_id, anchor_uuid, shared_turns, prefix_owner, shared_sha256
             FROM claude_forks WHERE child_id = ?1",
                [&session.id],
                |r| {
                    Ok(ClaudeFork {
                        parent_id: r.get(0)?,
                        child_id: session.id.clone(),
                        anchor_uuid: r.get(1)?,
                        shared_turns: r.get(2)?,
                        prefix_owner: r.get(3)?,
                        shared_sha256: r.get(4)?,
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
                None => return Ok(()),
            },
        };

        if let Some(old) = existing {
            ensure!(old == fork, "Claude fork lineage changed");
        }
        if fork.prefix_owner != session.id {
            let n = fork.shared_turns;
            ensure!(
                n > 0
                    && (n < session.turns.len()
                        || (n == session.turns.len() && session.id == fork.parent_id)),
                "invalid Claude fork boundary"
            );
            self.verify_prefix(
                &fork.prefix_owner,
                &session.turns[..n],
                &fork.anchor_uuid,
                source,
            )?;
            session.turns.drain(..n);
            if let Some(ts) = session.turns.first().and_then(|t| t.timestamp) {
                session.start_time = ts;
            }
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
        source.fork = Some(fork);
        Ok(())
    }

    fn verify_prefix(
        &self,
        owner: &str,
        prefix: &[crate::ingest::Turn],
        anchor: &str,
        source: &ClaudeSource,
    ) -> Result<()> {
        let meta = self.get_session_meta(owner)?;
        ensure!(
            meta.agent == AgentKind::ClaudeCode.as_str(),
            "fork owner is not Claude Code"
        );
        let n = prefix.len();
        let digest = source.digest_at(n, anchor)?;
        let native = self
            .conn()
            .query_row(
                "SELECT lower(hex(digest)) FROM claude_sources
                 WHERE session_id = ?1 AND turn_count = ?2 AND anchor_uuid = ?3",
                params![owner, n, anchor],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if let Some(proof) = native {
            ensure!(
                proof == digest,
                "Claude fork prefix differs from the original transcript"
            );
        } else {
            // Markdown reindex can leave zero rows or lossy reconstructed
            // turns. Only an exact previously verified boundary is usable.
            let saved: bool = self.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM claude_forks WHERE prefix_owner = ?1
                   AND shared_turns = ?2 AND shared_sha256 = ?3 AND anchor_uuid = ?4)
                   AND NOT EXISTS(SELECT 1 FROM claude_sources WHERE session_id = ?1)",
                params![owner, n, digest, anchor],
                |r| r.get(0),
            )?;
            ensure!(
                saved,
                "unverified Claude fork prefix; re-ingest the original owner JSONL"
            );
            return Ok(());
        }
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
