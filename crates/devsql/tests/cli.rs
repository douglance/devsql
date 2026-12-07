//! CLI integration tests for `devsql recall`.

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

fn write(path: &std::path::Path, contents: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).expect("mkdir");
    std::fs::write(path, contents).expect("write");
}

/// Build a temporary `~/.claude`-shaped data dir with two sessions and two
/// history prompts. One prompt matches BOTH query terms; the other matches one.
fn create_claude_data_dir() -> TempDir {
    let temp = TempDir::new().expect("temp");
    let root = temp.path();
    let slug = "-Users-test-Developer-app";

    // sessions: title comes from the `ai-title` record.
    write(
        &root.join("projects").join(slug).join("sess-both.jsonl"),
        &[
            r#"{"type":"user","content":"hi","timestamp":"2026-06-01T10:00:00.000Z","cwd":"/Users/test/Developer/app"}"#,
            r#"{"type":"ai-title","aiTitle":"vision simulator session","sessionId":"sess-both"}"#,
        ]
        .join("\n"),
    );
    write(
        &root.join("projects").join(slug).join("sess-one.jsonl"),
        &[
            r#"{"type":"user","content":"hi","timestamp":"2026-05-01T10:00:00.000Z","cwd":"/Users/test/Developer/app"}"#,
            r#"{"type":"ai-title","aiTitle":"vision notes only","sessionId":"sess-one"}"#,
        ]
        .join("\n"),
    );

    // history: display strings; numeric epoch-ms timestamps.
    write(
        &root.join("history.jsonl"),
        &[
            r#"{"display":"apple vision pro simulator boot sequence","timestamp":1754402102000,"project":"/Users/test/Developer/app"}"#,
            r#"{"display":"vision notes only, nothing else","timestamp":1754402100000,"project":"/Users/test/Developer/app"}"#,
        ]
        .join("\n"),
    );

    temp
}

fn create_codex_data_dir() -> TempDir {
    let temp = TempDir::new().expect("temp");
    write(
        &temp
            .path()
            .join("sessions/2026/07/27/rollout-codex-recall.jsonl"),
        concat!(
            "{\"timestamp\":\"2026-07-27T10:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-recall\",\"cwd\":\"/Users/test/Developer/app\",\"thread_source\":\"user\"}}\n",
            "{\"timestamp\":\"2026-07-27T10:00:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"debug auth callback Authorization: Bearer abc.def.ghi\"}]}}\n"
        ),
    );
    temp
}

#[test]
fn recall_surfaces_matching_fixture() {
    let data = create_claude_data_dir();
    let codex_home = TempDir::new().expect("codex");

    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args([
            "recall",
            "vision",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("vision simulator session"))
        .stdout(predicate::str::contains("apple vision pro simulator boot"));
}

#[test]
fn recall_ranks_more_matches_first() {
    let data = create_claude_data_dir();
    let codex_home = TempDir::new().expect("codex");

    let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args([
            "recall",
            "vision simulator",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: Value = serde_json::from_slice(&output).expect("valid json");

    // The prompt hitting BOTH terms must sort first with score 2.
    let prompts = parsed["prompts"].as_array().expect("prompts array");
    assert_eq!(prompts.len(), 2, "both prompts match at least one term");
    assert_eq!(prompts[0]["score"], serde_json::json!(2));
    assert!(prompts[0]["prompt"]
        .as_str()
        .unwrap()
        .contains("simulator boot"));
    assert_eq!(prompts[1]["score"], serde_json::json!(1));

    // Sessions likewise: the two-term title outranks the one-term title.
    let sessions = parsed["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions[0]["score"], serde_json::json!(2));
    assert_eq!(
        sessions[0]["title"],
        serde_json::json!("vision simulator session")
    );
}

#[test]
fn recall_empty_terms_exit_zero() {
    let data = create_claude_data_dir();
    let codex_home = TempDir::new().expect("codex");

    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args([
            "recall",
            "a",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"total\": 0"));
}

#[test]
fn recall_returns_ranked_redacted_codex_threads() {
    let claude = TempDir::new().expect("claude");
    let codex_home = create_codex_data_dir();

    let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args([
            "recall",
            "auth callback",
            "--data-dir",
            claude.path().to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: Value = serde_json::from_slice(&output).expect("valid json");
    let threads = parsed["codex_threads"]
        .as_array()
        .expect("codex_threads array");
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0]["thread_id"], serde_json::json!("codex-recall"));
    assert_eq!(threads[0]["score"], serde_json::json!(2));
    let excerpt = threads[0]["excerpt"].as_str().expect("excerpt");
    assert!(excerpt.contains("debug auth callback"));
    assert!(excerpt.contains("Bearer <redacted>"));
    assert!(!excerpt.contains("abc.def.ghi"));
}

#[test]
fn recall_joins_unquoted_words_into_one_query() {
    let data = create_claude_data_dir();
    let codex_home = TempDir::new().expect("codex");

    let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args([
            "recall",
            "vision",
            "simulator",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: Value = serde_json::from_slice(&output).expect("valid json");
    assert_eq!(parsed["terms"], serde_json::json!(["vision", "simulator"]));
    assert_eq!(parsed["prompts"][0]["score"], serde_json::json!(2));
}

#[test]
fn recall_accepts_terms_as_a_query_flag() {
    let data = create_claude_data_dir();
    let codex_home = TempDir::new().expect("codex");

    let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args([
            "recall",
            "--query",
            "vision simulator",
            "--data-dir",
            data.path().to_str().unwrap(),
            "--format",
            "json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let parsed: Value = serde_json::from_slice(&output).expect("valid json");
    assert_eq!(parsed["terms"], serde_json::json!(["vision", "simulator"]));
}

#[test]
fn recall_without_terms_reports_the_missing_argument() {
    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .args(["recall", "--format", "json"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::contains("Missing required argument: query"));
}

#[test]
fn schema_questions_from_other_sql_shells_list_tables() {
    for query in ["SHOW TABLES", ".tables", "tables", "schema"] {
        Command::new(env!("CARGO_BIN_EXE_devsql"))
            .args([query, "--format", "json"])
            .assert()
            .success()
            .stdout(predicate::str::contains("\"table\": \"commits\""))
            .stdout(predicate::str::contains("work_tasks").not())
            .stdout(predicate::str::contains("work_events").not());
    }
}

#[test]
fn short_format_flag_is_accepted() {
    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .args(["-f", "json", "SELECT 1 AS value"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"value\": 1"));
}

#[test]
fn guessed_column_names_the_real_one() {
    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .args(["SELECT hash FROM commits LIMIT 1", "--format", "json"])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "Did you mean commits.id or commits.short_id?",
        ));
}

#[test]
fn date_of_null_is_null() {
    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .args(["SELECT DATE(NULL) AS d", "--format", "json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"d\": null"));
}

#[test]
fn root_and_named_query_are_compatible() {
    for args in [
        vec!["SELECT 1 AS value", "--format", "json"],
        vec!["query", "SELECT 1 AS value", "--format", "json"],
    ] {
        Command::new(env!("CARGO_BIN_EXE_devsql"))
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains("\"value\": 1"));
    }
}

#[test]
fn root_help_leads_agents_to_code_mode() {
    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("PRIMARY AGENT INTERFACE"))
        .stdout(predicate::str::contains("devsql --mcp"))
        .stdout(predicate::str::contains(
            "The direct CLI below is the human and scripting fallback.",
        ));
}

#[test]
fn table_and_csv_formats_remain_available() {
    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .args(["SELECT 1 AS value", "--format", "table"])
        .assert()
        .success()
        .stdout(predicate::str::contains("value"));

    Command::new(env!("CARGO_BIN_EXE_devsql"))
        .args(["SELECT 1 AS value", "--format", "csv"])
        .assert()
        .success()
        .stdout(predicate::str::contains("value\n1"));
}

#[test]
fn task_tracking_is_not_advertised() {
    let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let help = String::from_utf8(output).expect("help");
    for removed in [
        "devsql work",
        "WORKDAY MEMORY",
        "work_tasks",
        "work_events",
        "worklog",
    ] {
        assert!(
            !help.contains(removed),
            "task tracking is still advertised: {removed}"
        );
    }
}

#[test]
fn task_and_worklog_day_commands_are_removed() {
    let home = TempDir::new().expect("home");
    for args in [
        vec!["work", "start", "must not create a task"],
        vec!["today"],
        vec!["day", "yesterday"],
        vec!["days"],
    ] {
        Command::new(env!("CARGO_BIN_EXE_devsql"))
            .env("DEVSQL_HOME", home.path())
            .args(args)
            .assert()
            .failure();
        assert!(!home.path().join("worklog.sqlite").exists());
    }
}

#[test]
fn queries_do_not_load_or_modify_owned_worklog_tables() {
    let home = TempDir::new().expect("home");
    let path = home.path().join("worklog.sqlite");
    let conn = rusqlite::Connection::open(&path).expect("sentinel database");
    conn.execute("CREATE TABLE sentinel (value TEXT)", [])
        .expect("sentinel table");
    conn.execute("INSERT INTO sentinel VALUES ('preserve existing data')", [])
        .expect("sentinel row");
    drop(conn);
    let before = std::fs::read(&path).expect("before");
    for table in ["work_tasks", "work_events"] {
        let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
            .env("DEVSQL_HOME", home.path())
            .args([
                "query",
                &format!("SELECT * FROM {table}"),
                "--format",
                "json",
            ])
            .assert()
            .failure()
            .get_output()
            .clone();
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            diagnostic.contains(&format!("No table named `{table}`")),
            "{diagnostic}"
        );
        assert_eq!(std::fs::read(&path).expect("after"), before);
    }
}

#[test]
fn session_search_finds_older_archived_evidence_and_follows_the_record() {
    let codex = TempDir::new().unwrap();
    let archive = codex.path().join("archived_sessions");
    std::fs::create_dir(&archive).unwrap();
    let older = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"old-choice\",\"cwd\":\"/old\"}}\n",
        "{\"type\":\"response_item\",\"timestamp\":\"2026-01-01T00:00:00Z\",\"payload\":",
        "{\"type\":\"message\",\"role\":\"user\",\"content\":",
        "\"Use zirconoverride for the old decision. api_key=archive-secret-value\"}}\n"
    );
    let archive_file = archive.join("rollout-old-choice.jsonl.zst");
    std::fs::write(
        &archive_file,
        zstd::encode_all(older.as_bytes(), 0).unwrap(),
    )
    .unwrap();
    let recent = codex.path().join("sessions/rollout-recent.jsonl");
    write(
        &recent,
        &format!(
            "{}{}",
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"recent\",\"cwd\":\"/new\"}}\n",
            concat!(
                "{\"type\":\"response_item\",\"timestamp\":\"2026-02-01T00:00:00Z\",\"payload\":",
                "{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"background\"}}\n"
            )
            .repeat(50_000)
        ),
    );
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
            .env("CODEX_HOME", codex.path())
            .args(args)
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice::<Value>(&output).unwrap()
    };
    let result = run(&["session-search", "zirconoverride"]);
    let hit = &result["matches"][0];
    assert_eq!(hit["thread_id"], "old-choice");
    assert_eq!(hit["record_index"], 1);
    assert_eq!(hit["cwd"], "/old");
    assert!(hit["excerpt"].as_str().unwrap().contains("<redacted>"));
    assert!(!result.to_string().contains("archive-secret-value"));
    let native = run(&[
        "session",
        "old-choice",
        "--source",
        "codex",
        "--cursor",
        "1",
        "--limit",
        "1",
    ]);
    assert_eq!(native["messages"][0]["record_index"], 1);
    assert!(native["messages"][0]["content"]["content"]
        .as_str()
        .unwrap()
        .contains("zirconoverride"));
    assert_eq!(
        run(&["session-search", "zirconoverride", "--cwd", "/new"])["matches"],
        serde_json::json!([])
    );
}

fn history_rows(n: usize) -> TempDir {
    let temp = TempDir::new().expect("temp");
    let lines: Vec<String> = (0..n)
        .map(|i| {
            format!(
                r#"{{"display":"prompt {i}","timestamp":{},"project":"/p"}}"#,
                1_754_402_100_000u64 + i as u64
            )
        })
        .collect();
    write(&temp.path().join("history.jsonl"), &lines.join("\n"));
    temp
}

fn query_rows(data: &TempDir, sql: &str, extra: &[&str]) -> (usize, String) {
    let codex_home = TempDir::new().expect("codex");
    let mut args = vec![
        "query",
        sql,
        "--data-dir",
        data.path().to_str().unwrap(),
        "--format",
        "json",
    ];
    args.extend_from_slice(extra);
    let output = Command::new(env!("CARGO_BIN_EXE_devsql"))
        .env("CODEX_HOME", codex_home.path())
        .args(args)
        .assert()
        .success()
        .get_output()
        .clone();
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid json");
    (
        parsed.as_array().expect("rows array").len(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn query_caps_rows_and_says_so() {
    let data = history_rows(5);
    let (rows, stderr) = query_rows(&data, "SELECT display FROM history", &["--limit", "2"]);
    assert_eq!(rows, 2);
    assert!(stderr.contains("first 2 rows"), "stderr: {stderr}");
}

#[test]
fn query_cap_is_silent_when_nothing_was_cut() {
    let data = history_rows(5);
    let (rows, stderr) = query_rows(&data, "SELECT display FROM history", &["--limit", "5"]);
    assert_eq!(rows, 5);
    assert!(!stderr.contains("first"), "stderr: {stderr}");
}

#[test]
fn query_own_limit_wins_over_cap() {
    let data = history_rows(5);
    let (rows, stderr) = query_rows(
        &data,
        "SELECT display FROM history LIMIT 4",
        &["--limit", "2"],
    );
    assert_eq!(rows, 4);
    assert!(!stderr.contains("first"), "stderr: {stderr}");
}

#[test]
fn query_limit_zero_returns_every_row() {
    let data = history_rows(5);
    let (rows, _) = query_rows(&data, "SELECT display FROM history", &["--limit", "0"]);
    assert_eq!(rows, 5);
}

#[test]
fn query_default_cap_is_200() {
    let data = history_rows(250);
    let (rows, stderr) = query_rows(&data, "SELECT display FROM history", &[]);
    assert_eq!(rows, 200);
    assert!(stderr.contains("first 200 rows"), "stderr: {stderr}");
}
