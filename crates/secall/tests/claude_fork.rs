use std::{fs, path::Path, process::Command};

use secall_core::store::Database;
use serde_json::{json, Value};

const MAIN: &str = "11111111-1111-4111-8111-111111111111";
const FORK: &str = "22222222-2222-4222-8222-222222222222";

fn event_id(n: u8) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn transcript(session: &str) -> String {
    let (first, question, answer) = if session == MAIN {
        (3, "Choose blue.", "Main response.")
    } else {
        (5, "Choose green.", "Fork response.")
    };

    // Claude Code copies both old events, including their original sessionId.
    // The next user event on each branch has a different UUID but the same parent.
    let mut text = String::new();
    for (sid, id, parent, role, content) in [
        (MAIN, 1, None, "user", "Choose a colour."),
        (MAIN, 2, Some(1), "assistant", "Which one?"),
        (session, first, Some(2), "user", question),
        (session, first + 1, Some(first), "assistant", answer),
    ] {
        let content = if role == "assistant" {
            json!([{"type": "text", "text": content}])
        } else {
            json!(content)
        };
        let event = json!({
            "type": role, "sessionId": sid, "uuid": event_id(id),
            "parentUuid": parent.map(event_id), "isSidechain": false,
            "cwd": "/home/example/workspace/project",
            "timestamp": format!("2025-01-01T00:00:0{id}.000Z"),
            "message": {"role": role, "content": content}
        });
        text.push_str(&event.to_string());
        text.push('\n');
    }
    text
}

fn ingest(root: &Path, source: &Path, force: bool) {
    let output = Command::new(env!("CARGO_BIN_EXE_secall"))
        .current_dir(root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("SECALL_CONFIG_PATH", root.join("config.toml"))
        .env("SECALL_VAULT_PATH", root.join("vault"))
        .env("SECALL_DB_PATH", root.join("index.sqlite"))
        .arg("ingest")
        .arg(source)
        .args(force.then_some("--force"))
        .args(["--no-semantic", "--no-embed", "--format", "json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["errors"], 0, "{report}");
}

fn indexed_turns(root: &Path, first: &str, both: bool) -> Vec<(String, i64, String)> {
    let db = Database::open(&root.join("index.sqlite")).unwrap();
    let conn = db.conn();
    let mut stmt = conn
        .prepare(
            "SELECT session_id, turn_index, content FROM turns ORDER BY session_id, turn_index",
        )
        .unwrap();
    let rows: Vec<(String, i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let expected = if both { 6 } else { 4 };
    assert_eq!(rows.len(), expected, "{rows:?}");
    for (owner, text) in [
        (first, "Choose a colour."),
        (first, "Which one?"),
        (MAIN, "Choose blue."),
        (MAIN, "Main response."),
        (FORK, "Choose green."),
        (FORK, "Fork response."),
    ] {
        if both || owner == first {
            assert!(
                rows.iter().any(|(id, _, body)| id == owner && body == text),
                "{owner}: {text} missing in {rows:?}"
            );
        }
    }
    let count: usize = conn
        .query_row("SELECT count(*) FROM turns_fts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, expected);
    for (owner, word) in [(first, "colour"), (MAIN, "blue"), (FORK, "green")] {
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM turns_fts f JOIN turns t
                 ON f.session_id = t.session_id AND f.turn_id = t.turn_index
                 WHERE turns_fts MATCH ?1 AND instr(t.content, ?1) > 0 AND t.session_id = ?2",
                [word, owner],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(hits, i64::from(both || owner == first), "{word}");
    }
    rows
}

#[test]
fn claude_fork_keeps_both_branches_and_indexes_the_shared_prefix_once() {
    for order in [[MAIN, FORK], [FORK, MAIN]] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let project = root.join(".claude/projects/-home-example-workspace-project");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            root.join("config.toml"),
            "[search]\ntokenizer = \"lindera\"\n",
        )
        .unwrap();

        let paths = order.map(|sid| project.join(format!("{sid}.jsonl")));
        for (sid, path) in order.into_iter().zip(&paths) {
            fs::write(path, transcript(sid)).unwrap();
            ingest(root, path, false);
            if sid == order[0] {
                indexed_turns(root, sid, false);
            }
        }
        let original = indexed_turns(root, order[0], true);
        for force in [false, true] {
            for path in &paths {
                ingest(root, path, force);
                assert_eq!(indexed_turns(root, order[0], true), original);
            }
        }
    }
}

#[test]
fn claude_fork_requires_a_linked_transition_and_accepts_system_anchors() {
    use secall_core::ingest::claude::parse_with_fork;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(format!("{FORK}.jsonl"));
    fs::write(&file, transcript(MAIN)).unwrap();
    let (renamed, fork) = parse_with_fork(&file).unwrap();
    assert_eq!(renamed.id, MAIN);
    assert!(fork.is_none());

    let mut lines: Vec<Value> = transcript(FORK)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    lines[2]["parentUuid"] = json!(event_id(7));
    let write = |events: &[Value]| {
        fs::write(
            &file,
            events
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
    };
    write(&lines);
    assert!(parse_with_fork(&file).is_err());
    lines.insert(
        2,
        json!({"type":"system","uuid":event_id(7),"sessionId":MAIN}),
    );
    lines.insert(3, json!({"type":"queue-operation","sessionId":FORK}));
    write(&lines);
    let (session, fork) = parse_with_fork(&file).unwrap();
    assert_eq!(session.id, FORK);
    let fork = fork.unwrap();
    assert_eq!(fork.anchor_uuid, event_id(7));
    assert_eq!(fork.shared_turns, 2);
}

#[test]
fn changed_prefix_or_lineage_cannot_replace_an_indexed_branch() {
    use secall_core::{ingest::claude::parse_with_fork, store::SessionRepo};
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open_memory().unwrap();
    let path = dir.path().join(format!("{FORK}.jsonl"));
    fs::write(&path, transcript(FORK)).unwrap();
    let (mut child, fork) = parse_with_fork(&path).unwrap();
    let mut fork = db.prepare_claude_fork(&mut child, fork).unwrap().unwrap();
    db.insert_session(&child).unwrap();
    for turn in &child.turns {
        db.insert_turn(&child.id, turn).unwrap();
    }
    db.save_claude_fork(&fork).unwrap();
    assert!(db.prepare_claude_fork(&mut child, None).is_err());
    child.turns[0].content.push('!');
    assert!(db
        .prepare_claude_fork(&mut child, Some(fork.clone()))
        .is_err());
    child.turns[0].content.pop();
    fork.anchor_uuid = event_id(99);
    assert!(db.prepare_claude_fork(&mut child, Some(fork)).is_err());
    assert_eq!(db.count_turns_for_session(FORK).unwrap(), 4);
}

#[test]
fn claude_lineage_survives_vault_reindex() {
    use secall_core::{
        ingest::{claude::parse_with_fork, markdown::parse_session_frontmatter},
        vault::Vault,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("{FORK}.jsonl"));
    fs::write(&path, transcript(FORK)).unwrap();
    let (child, fork) = parse_with_fork(&path).unwrap();
    let vault = Vault::new(dir.path().to_owned());
    let lineage = fork.clone().map(secall_core::ingest::SessionFork::Claude);
    let rel = vault
        .write_session_with_fork(&child, chrono_tz::UTC, lineage.as_ref())
        .unwrap();
    let md = fs::read_to_string(dir.path().join(&rel)).unwrap();
    let fm = parse_session_frontmatter(&md).unwrap();
    assert_eq!(fm.claude_fork, fork);
    let db = Database::open_memory().unwrap();
    db.insert_session_from_vault(&fm, "", rel.to_str().unwrap())
        .unwrap();
    let n: i64 = db
        .conn()
        .query_row(
            "SELECT shared_turns FROM claude_forks
         WHERE child_id = ?1 AND parent_id = ?2 AND prefix_owner = ?1",
            [FORK, MAIN],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 2);
}
