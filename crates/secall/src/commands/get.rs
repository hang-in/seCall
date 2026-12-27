use anyhow::{anyhow, Result};
use secall_core::{
    store::{get_default_db_path, Database, SessionRepo},
    vault::Config,
};

pub fn run(id: String, full: bool) -> Result<()> {
    let db_path = get_default_db_path();
    let db = Database::open(&db_path)?;

    // Parse id: either "session_id" or "session_id:turn_index"
    let (session_id, turn_index) = parse_id(&id);

    // Check session exists
    if !db.session_exists(session_id)? {
        return Err(anyhow!("Session not found: {}", session_id));
    }

    let meta = db.get_session_meta(session_id)?;

    if let Some(turn_idx) = turn_index {
        // Get specific turn
        let turn = db.get_turn(session_id, turn_idx)?;
        println!("Session: {} | Turn {}", session_id, turn_idx + 1);
        println!("Role: {}", turn.role);
        println!("---");
        println!("{}", turn.content);
    } else if full {
        let config = Config::load_or_default();
        let path = meta.vault_path.as_ref().map(|p| config.vault.path.join(p));
        println!("{}", full_content(&db, session_id, path.as_deref())?);
    } else {
        // Summary
        println!("Session: {}", session_id);
        println!("Agent:   {}", meta.agent);
        if let Some(m) = &meta.model {
            println!("Model:   {}", m);
        }
        if let Some(p) = &meta.project {
            println!("Project: {}", p);
        }
        println!("Date:    {}", meta.date);
        if let Some(v) = &meta.vault_path {
            println!("File:    {}", v);
        }
    }

    Ok(())
}

fn full_content(db: &Database, id: &str, path: Option<&std::path::Path>) -> Result<String> {
    let read_error = match path.map(std::fs::read_to_string) {
        Some(Ok(md)) => return Ok(md),
        Some(Err(e)) => Some(e),
        None => None,
    };
    if let Some(md) = secall_core::mcp::server::full_session_from_db(db, id)? {
        return Ok(md);
    }
    match (path, read_error) {
        (Some(p), Some(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(format!("Vault file not found: {}", p.display()))
        }
        (_, Some(e)) => Err(e.into()),
        _ => Ok(format!("No vault path stored for session: {id}")),
    }
}

fn parse_id(id: &str) -> (&str, Option<u32>) {
    if let Some(colon_pos) = id.rfind(':') {
        if let Ok(n) = id[colon_pos + 1..].parse::<u32>() {
            return (&id[..colon_pos], Some(n));
        }
    }
    (id, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_prefers_vault_and_recovers_numbered_turns_when_missing() {
        let db = Database::open_memory().unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO sessions (id, agent, start_time, ingested_at)
             VALUES ('owner', 'claude-code', '2026-01-01', '2026-01-01');
             INSERT INTO turns (session_id, turn_index, role, content)
             VALUES ('owner', 1, 'assistant', 'Second'), ('owner', 0, 'user', 'First');",
            )
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("owner.md");
        for path in [Some(file.as_path()), None] {
            let md = full_content(&db, "owner", path).unwrap();
            assert_eq!(
                md,
                "## Turn 1 — User\n\nFirst\n\n## Turn 2 — Assistant\n\nSecond\n\n"
            );
        }
        std::fs::write(&file, "Original vault note").unwrap();
        assert_eq!(
            full_content(&db, "owner", Some(&file)).unwrap(),
            "Original vault note"
        );
    }
}
