//! `devsql timeline` -- one ordered stream of what changed in a repo and which
//! assets appeared: commits, files first added by a commit, and file writes
//! agents made through Claude. `--serve` opens a live page that polls it.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use multicast::command::{CommandContext, CommandDef, CommandHandler, Example, TypedContext};
use multicast::output::CommandResult;
use serde_json::{json, Value};

use super::{engine_from_paths, legacy_context, read_only_mcp, typed_from_result, ToolError};

// ---------------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------------

#[derive(multicast::Options, serde::Deserialize, serde::Serialize)]
#[allow(dead_code)]
struct TimelineOptions {
    /// Git repository path
    #[multicast(alias = "r", default = ".")]
    repo: String,
    /// Claude data directory (defaults to ~/.claude)
    #[multicast(alias = "d")]
    data_dir: Option<String>,
    /// Window start: a duration back from now (30m, 24h, 7d) or a date/time
    #[multicast(alias = "s", default = "24h")]
    since: String,
    /// Only events at or after this RFC 3339 time (the previous cursor; drop
    /// repeats by id). Pages forward: the oldest events come first
    after: Option<String>,
    /// Only assets: files that first appeared in the window
    #[multicast(default = false)]
    assets: bool,
    /// Leave out agent file writes recorded in Claude history
    #[multicast(default = false)]
    no_agents: bool,
    /// Maximum number of events: the newest, or with --after the next ones, plus
    /// any sharing the last event's second
    #[multicast(alias = "n", default = 2000)]
    limit: i64,
    /// Serve the live timeline page instead of printing events (command line only)
    #[multicast(default = false)]
    serve: bool,
    /// Port for --serve
    #[multicast(default = 7979)]
    port: i64,
}

#[derive(schemars::JsonSchema, serde::Deserialize, serde::Serialize)]
struct TimelineOutput {
    repo: String,
    since: String,
    cursor: Option<String>,
    events: Vec<Value>,
    lanes: Vec<Value>,
    total: usize,
    /// More events matched than were returned; with --after, poll again
    truncated: bool,
}

/// What a timeline request asks for, independent of where it came from
/// (command line or the live page).
#[derive(Clone)]
pub struct TimelineQuery {
    pub repo: PathBuf,
    pub data_dir: Option<String>,
    pub since: DateTime<Utc>,
    pub after: Option<DateTime<Utc>>,
    pub assets_only: bool,
    pub agents: bool,
    pub limit: usize,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct TimelineEvent {
    pub id: String,
    pub ts: String,
    pub kind: &'static str,
    pub lane: String,
    pub title: String,
    pub actor: String,
    pub files: Vec<FileChange>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct FileChange {
    pub path: String,
    pub status: &'static str,
}

// ---------------------------------------------------------------------------
// Window parsing
// ---------------------------------------------------------------------------

/// Parse `30m`, `24h`, `7d`, `2w`, a date, or an RFC 3339 time into an instant.
pub fn parse_since(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Some(unit) = text.chars().last() {
        if let Ok(n) = text[..text.len() - unit.len_utf8()].parse::<i64>() {
            let span = match unit {
                'm' => Duration::try_minutes(n),
                'h' => Duration::try_hours(n),
                'd' => Duration::try_days(n),
                'w' => Duration::try_weeks(n),
                _ => return None,
            }?;
            return now.checked_sub_signed(span);
        }
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(text) {
        return Some(t.with_timezone(&Utc));
    }
    if let Ok(d) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return d
            .and_hms_opt(0, 0, 0)
            .and_then(|t| chrono::Local.from_local_datetime(&t).single())
            .map(|t| t.with_timezone(&Utc));
    }
    None
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The lane a commit belongs to: its conventional prefix (`client: ...`,
/// `feat(sim): ...` gives `sim`), or `other`.
pub fn commit_lane(summary: &str) -> String {
    let Some((head, _)) = summary.split_once(':') else {
        return "other".into();
    };
    let head = head.trim().trim_end_matches('!');
    let head = match (head.find('('), head.ends_with(')')) {
        (Some(open), true) => &head[open + 1..head.len() - 1],
        _ => head,
    };
    let ok = !head.is_empty()
        && head.len() <= 24
        && head
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.'));
    if ok {
        head.to_ascii_lowercase()
    } else {
        "other".into()
    }
}

// ---------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------

fn git_events(q: &TimelineQuery) -> Result<Vec<TimelineEvent>, ToolError> {
    let git_err = |e: git2::Error| ToolError {
        code: "GIT_ERROR",
        message: format!("Failed to read git history: {e}"),
    };
    let repo = git2::Repository::discover(&q.repo).map_err(git_err)?;
    let mut walk = repo.revwalk().map_err(git_err)?;
    walk.set_sorting(git2::Sort::TIME).map_err(git_err)?;
    if walk.push_head().is_err() {
        return Ok(Vec::new()); // empty repository
    }
    // Commit times are whole seconds while agent writes carry milliseconds. The
    // window starts where asked, but a cursor covers its whole second, so a
    // commit sharing that second is not lost; callers drop repeats by event id.
    let start = (q.since.timestamp_millis() + 999).div_euclid(1000);
    let floor = q.after.map_or(start, |a| a.timestamp().max(start));
    let mut events = Vec::new();
    for oid in walk {
        let commit = repo.find_commit(oid.map_err(git_err)?).map_err(git_err)?;
        let when = Utc
            .timestamp_opt(commit.time().seconds(), 0)
            .single()
            .unwrap_or_else(Utc::now);
        // TIME sorting is newest first, so the first commit before the floor
        // ends the window. Clock skew can hide a few older-dated commits.
        if when.timestamp() < floor {
            break;
        }
        let tree = commit.tree().map_err(git_err)?;
        let parent_tree = commit.parent(0).ok().and_then(|p| p.tree().ok());
        let diff = repo
            .diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
            .map_err(git_err)?;
        let files: Vec<FileChange> = diff
            .deltas()
            .filter_map(|d| {
                let status = match d.status() {
                    git2::Delta::Added | git2::Delta::Copied => "added",
                    git2::Delta::Deleted => "deleted",
                    git2::Delta::Renamed => "renamed",
                    git2::Delta::Modified | git2::Delta::Typechange => "modified",
                    _ => return None,
                };
                let path = d.new_file().path().or_else(|| d.old_file().path())?;
                Some(FileChange {
                    path: path.to_string_lossy().into_owned(),
                    status,
                })
            })
            .collect();
        let summary = commit.summary().unwrap_or("").to_string();
        let lane = commit_lane(&summary);
        let actor = commit.author().name().unwrap_or("").to_string();
        let ts = rfc3339(when);
        let short = oid_short(&commit.id());
        // A merge repeats files from the commits it brings in; only those that
        // no parent has are new.
        let other_parents: Vec<_> = commit
            .parents()
            .skip(1)
            .filter_map(|p| p.tree().ok())
            .collect();
        let added = files.iter().filter(|f| {
            f.status == "added"
                && !other_parents
                    .iter()
                    .any(|tree| tree.get_path(Path::new(&f.path)).is_ok())
        });
        for f in added {
            events.push(TimelineEvent {
                id: format!("asset:{short}:{}", f.path),
                ts: ts.clone(),
                kind: "asset",
                lane: lane.clone(),
                title: f.path.clone(),
                actor: actor.clone(),
                files: vec![f.clone()],
            });
        }
        if !q.assets_only {
            events.push(TimelineEvent {
                id: format!("commit:{short}"),
                ts,
                kind: "commit",
                lane,
                title: summary,
                actor,
                files,
            });
        }
    }
    Ok(events)
}

fn oid_short(oid: &git2::Oid) -> String {
    oid.to_string()[..9].to_string()
}

/// File writes agents made through Claude's Write/Edit tools inside the repo.
/// Writes made through shell commands are not recorded as file targets, so
/// this lane undercounts agents that edit that way.
fn agent_events(q: &TimelineQuery, repo_root: &Path) -> Result<Vec<TimelineEvent>, ToolError> {
    let (mut engine, _) = engine_from_paths(&repo_root.to_string_lossy(), q.data_dir.as_deref())?;
    engine
        .load_claude_tables(&["tool_calls"])
        .map_err(|e| ToolError {
            code: "LOAD_ERROR",
            message: format!("Failed to load Claude tool calls: {e}"),
        })?;
    let prefix = format!("{}/", repo_root.to_string_lossy().trim_end_matches('/'));
    let floor = q.after.map_or(q.since, |a| a.max(q.since));
    // Times are stored as written, so text order is only roughly time order: ask
    // for a day more and compare exactly below. No LIMIT, because repeated calls
    // and skipped paths would use it up.
    let sql = format!(
        "SELECT tool_name, target, source_id, session_id, timestamp FROM tool_calls \
         WHERE tool_name IN ('Write','Edit','MultiEdit','NotebookEdit') \
           AND substr(target, 1, {prefix_len}) = '{prefix_sql}' AND timestamp >= '{floor}' \
         ORDER BY timestamp",
        prefix_len = prefix.chars().count(),
        prefix_sql = prefix.replace('\'', "''"),
        floor = rfc3339(floor - Duration::days(1)),
    );
    let rows = engine.query(&sql).map_err(|e| ToolError {
        code: "QUERY_ERROR",
        message: format!("Agent write query failed: {e}"),
    })?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let tool = row.get("tool_name")?.as_str()?;
            let target = row.get("target")?.as_str()?;
            let time = DateTime::parse_from_rfc3339(row.get("timestamp")?.as_str()?).ok()?;
            if time.timestamp_millis() < floor.timestamp_millis() {
                return None;
            }
            let ts = rfc3339(time.to_utc());
            let session = row.get("session_id").and_then(Value::as_str).unwrap_or("");
            let path = target.strip_prefix(&prefix)?.to_string();
            if path.split('/').any(|part| part == "..") {
                return None; // may lead outside the repo
            }
            let (kind, status) = if tool == "Write" {
                ("agent_write", "written")
            } else {
                ("agent_edit", "modified")
            };
            Some(TimelineEvent {
                id: match row.get("source_id").and_then(Value::as_str) {
                    Some(call) => format!("{kind}:{call}"),
                    None => format!("{kind}:{session}:{ts}:{path}"),
                },
                ts,
                kind,
                lane: "agents".into(),
                title: path.clone(),
                actor: session.chars().take(8).collect(),
                files: vec![FileChange { path, status }],
            })
        })
        .collect())
}

/// How many of `events` (oldest first) one forward page returns. Commit times
/// are whole seconds and the cursor is inclusive, so a page never splits a second
/// and always moves past the cursor's own; otherwise a poll could skip events or
/// return the same ones forever.
fn page_len(events: &[TimelineEvent], limit: usize, after: DateTime<Utc>) -> usize {
    let second =
        |e: &TimelineEvent| DateTime::parse_from_rfc3339(&e.ts).map_or(i64::MIN, |t| t.timestamp());
    let mut end = limit.min(events.len());
    while end > 0 && end < events.len() {
        let last = second(&events[end - 1]);
        if last > after.timestamp() && second(&events[end]) != last {
            break;
        }
        end += 1;
    }
    end
}

/// Build the timeline: every source merged, oldest first. Keeps the newest
/// `limit` events, or with `after` the next page of them.
pub fn build_timeline(q: &TimelineQuery) -> Result<Value, ToolError> {
    let repo = git2::Repository::discover(&q.repo).map_err(|e| ToolError {
        code: "GIT_ERROR",
        message: format!("Not a git repository: {e}"),
    })?;
    let root = repo
        .workdir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| q.repo.clone());
    let mut events = git_events(q)?;
    if q.agents && !q.assets_only {
        events.extend(agent_events(q, &root)?);
    }
    events.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.id.cmp(&b.id)));
    // A resumed conversation repeats earlier tool calls in its own transcript.
    let mut seen = HashSet::new();
    events.retain(|e| seen.insert(e.id.clone()));
    let matched = events.len();
    match q.after {
        Some(after) => events.truncate(page_len(&events, q.limit, after)),
        None => {
            events.drain(..matched.saturating_sub(q.limit));
        }
    }
    let mut lanes: BTreeMap<&str, usize> = BTreeMap::new();
    for e in &events {
        *lanes.entry(e.lane.as_str()).or_default() += 1;
    }
    let mut lanes: Vec<(&str, usize)> = lanes.into_iter().collect();
    lanes.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    // A commit from the cursor's own second must not move the cursor back.
    // These are all UTC milliseconds, so text order is time order.
    let cursor = events
        .last()
        .map(|e| e.ts.clone())
        .max(q.after.map(rfc3339));
    Ok(json!({
        "repo": root.to_string_lossy().trim_end_matches('/'),
        "since": rfc3339(q.since),
        "cursor": cursor,
        "total": events.len(),
        "truncated": events.len() < matched,
        "lanes": lanes.iter().map(|(name, n)| json!({"name": name, "events": n})).collect::<Vec<_>>(),
        "events": events,
    }))
}

// ---------------------------------------------------------------------------
// Live page
// ---------------------------------------------------------------------------

const PAGE: &str = include_str!("timeline.html");

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let byte = s
                    .get(i + 1..i + 3)
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                out.push(byte.unwrap_or(b'%'));
                if byte.is_some() {
                    i += 2;
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

/// Whether a `Host` header names this machine's loopback address. A website that
/// points its own name at 127.0.0.1 still sends that name here, so refusing
/// other hosts keeps it from reading local history through the browser.
fn is_local_host(host: &str) -> bool {
    let name = match host.trim().rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host.trim(),
    };
    name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost")
}

/// Read the request line and `Host` header, bounded in size and time.
fn read_request(stream: &TcpStream) -> Option<(String, String)> {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok()?;
    let mut lines = BufReader::new(stream.take(16 * 1024)).lines();
    let request = lines.next()?.ok()?;
    let mut host = String::new();
    for line in lines {
        let line = line.ok()?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("host") {
                host = value.trim().to_string();
            }
        }
    }
    Some((request, host))
}

fn handle(mut stream: TcpStream, base: &TimelineQuery, page: &str) {
    let Some((line, host)) = read_request(&stream) else {
        return;
    };
    if !is_local_host(&host) {
        respond(
            &mut stream,
            "403 Forbidden",
            "text/plain",
            b"open this page at 127.0.0.1 or localhost",
        );
        return;
    }
    let target = line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match path {
        "/" | "/index.html" => respond(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            page.as_bytes(),
        ),
        "/events" => {
            let now = Utc::now();
            let mut q = base.clone();
            if let Some(since) = query_param(query, "since").and_then(|s| parse_since(&s, now)) {
                q.since = since;
            }
            q.after = query_param(query, "after")
                .and_then(|a| DateTime::parse_from_rfc3339(&a).ok())
                .map(|a| a.with_timezone(&Utc));
            let body = match build_timeline(&q) {
                Ok(v) => (json!({"ok": true, "data": v})).to_string(),
                Err(e) => json!({"ok": false, "code": e.code, "message": e.message}).to_string(),
            };
            respond(&mut stream, "200 OK", "application/json", body.as_bytes());
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found"),
    }
}

fn serve(base: TimelineQuery, since: &str, port: u16) -> Result<(), ToolError> {
    // `since` has been parsed, so it holds only a duration, date, or time.
    let page: Arc<str> = PAGE.replace("{{since}}", since.trim()).into();
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| ToolError {
        code: "BIND_ERROR",
        message: format!("Cannot listen on port {port}: {e}"),
    })?;
    let port = listener.local_addr().map_or(port, |addr| addr.port());
    eprintln!("devsql timeline: http://127.0.0.1:{port}/  (Ctrl-C to stop)");
    for stream in listener.incoming().flatten() {
        let (base, page) = (base.clone(), page.clone());
        std::thread::spawn(move || handle(stream, &base, &page));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

struct TimelineHandler;

fn query_from_options(options: &Value) -> Result<TimelineQuery, ToolError> {
    let now = Utc::now();
    let s = |k: &str| options.get(k).and_then(Value::as_str);
    let b = |k: &str| options.get(k).and_then(Value::as_bool).unwrap_or(false);
    let repo = match s("repo").unwrap_or(".") {
        "." => std::env::current_dir().map_err(|e| ToolError {
            code: "PATH_ERROR",
            message: format!("Cannot determine current directory: {e}"),
        })?,
        other => PathBuf::from(other),
    };
    let since_text = s("since").unwrap_or("24h");
    let since = parse_since(since_text, now).ok_or_else(|| ToolError {
        code: "INVALID_SINCE",
        message: format!(
            "Cannot read --since {since_text:?}; use 30m, 24h, 7d, a date, or an RFC 3339 time"
        ),
    })?;
    let after = match s("after") {
        Some(a) => Some(
            DateTime::parse_from_rfc3339(a)
                .map_err(|e| ToolError {
                    code: "INVALID_AFTER",
                    message: format!("--after must be an RFC 3339 time: {e}"),
                })?
                .with_timezone(&Utc),
        ),
        None => None,
    };
    Ok(TimelineQuery {
        repo,
        data_dir: s("data_dir").map(String::from),
        since,
        after,
        assets_only: b("assets"),
        agents: !b("no_agents"),
        limit: options
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(2000)
            .max(1) as usize,
    })
}

#[async_trait::async_trait]
impl CommandHandler for TimelineHandler {
    async fn run(&self, ctx: CommandContext) -> CommandResult {
        let q = match query_from_options(&ctx.options) {
            Ok(q) => q,
            Err(e) => return e.into(),
        };
        if ctx
            .options
            .get("serve")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            // A page that runs until Ctrl-C would hang a Code Mode or MCP call, so
            // serve only when this process was itself started with --serve.
            if !std::env::args().any(|arg| arg == "--serve" || arg.starts_with("--serve=")) {
                return ToolError {
                    code: "SERVE_UNAVAILABLE",
                    message:
                        "The live page runs only from the command line: devsql timeline --serve"
                            .to_string(),
                }
                .into();
            }
            let port = ctx
                .options
                .get("port")
                .and_then(Value::as_i64)
                .unwrap_or(7979);
            let Ok(port) = u16::try_from(port) else {
                return ToolError {
                    code: "INVALID_PORT",
                    message: format!("--port {port} is out of range"),
                }
                .into();
            };
            let since = ctx.options.get("since").and_then(Value::as_str);
            let since = since.unwrap_or("24h").to_string();
            return match tokio::task::spawn_blocking(move || serve(q, &since, port)).await {
                Ok(Ok(())) => CommandResult::Ok {
                    exit_code: None,
                    data: json!({"served": true}),
                    cta: None,
                },
                Ok(Err(e)) => e.into(),
                Err(e) => ToolError {
                    code: "SERVE_ERROR",
                    message: e.to_string(),
                }
                .into(),
            };
        }
        match tokio::task::spawn_blocking(move || build_timeline(&q)).await {
            Ok(Ok(data)) => CommandResult::Ok {
                exit_code: None,
                data,
                cta: None,
            },
            Ok(Err(e)) => e.into(),
            Err(e) => ToolError {
                code: "TIMELINE_ERROR",
                message: e.to_string(),
            }
            .into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

pub fn build() -> CommandDef {
    CommandDef::typed::<(), TimelineOptions, (), TimelineOutput, _, _>(
        "timeline",
        |ctx: TypedContext<(), TimelineOptions, ()>| async move {
            match legacy_context(ctx) {
                Ok(ctx) => typed_from_result(TimelineHandler.run(ctx).await),
                Err(error) => error.into_typed(),
            }
        },
    )
    .description(
        "Timeline of a repo's changes and created assets: commits, files first added, and agent \
         file writes, oldest first, grouped into lanes by commit prefix. Poll with --after <cursor>; \
         --serve opens a live page",
    )
    .options::<TimelineOptions>()
    .examples(vec![
        Example {
            command: "-r /path/to/repo --since 6h".to_string(),
            description: Some("Everything that changed in the last six hours".to_string()),
        },
        Example {
            command: "--assets --since 7d".to_string(),
            description: Some("Files created this week".to_string()),
        },
        Example {
            command: "--after 2026-11-16T19:00:00.000Z".to_string(),
            description: Some("Events since a previous cursor; drop repeats by id".to_string()),
        },
        Example {
            command: "-r /path/to/repo --serve".to_string(),
            description: Some("Watch the timeline live at http://127.0.0.1:7979/".to_string()),
        },
    ])
    .mcp(read_only_mcp())
    .done()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lanes_come_from_commit_prefixes() {
        assert_eq!(commit_lane("client: add hud"), "client");
        assert_eq!(commit_lane("feat(sim): faster tick"), "sim");
        assert_eq!(commit_lane("fix!: break it"), "fix");
        assert_eq!(commit_lane("Merge branch 'main'"), "other");
        assert_eq!(commit_lane("note: a: b"), "note");
        assert_eq!(commit_lane("this is a sentence: with colon"), "other");
    }

    #[test]
    fn since_accepts_durations_and_dates() {
        let now = Utc.with_ymd_and_hms(2026, 11, 16, 12, 0, 0).unwrap();
        assert_eq!(parse_since("90m", now), Some(now - Duration::minutes(90)));
        assert_eq!(parse_since("2d", now), Some(now - Duration::days(2)));
        assert_eq!(
            parse_since("2026-11-16T10:00:00Z", now),
            Some(Utc.with_ymd_and_hms(2026, 11, 16, 10, 0, 0).unwrap())
        );
        assert!(parse_since("2026-11-15", now).is_some());
        assert_eq!(parse_since("soon", now), None);
        assert_eq!(parse_since("", now), None);
        assert_eq!(parse_since("9999999999999999w", now), None);
        assert_eq!(parse_since("99999999999d", now), None);
    }

    #[test]
    fn percent_decoding_handles_cursor_values() {
        assert_eq!(
            percent_decode("2026-11-16T19%3A00%3A00.000Z"),
            "2026-11-16T19:00:00.000Z"
        );
        assert_eq!(percent_decode("a+b%"), "a b%");
    }

    #[test]
    fn percent_decoding_survives_malformed_input() {
        assert_eq!(percent_decode("%é"), "%é");
        assert_eq!(percent_decode("%4"), "%4");
        assert_eq!(percent_decode("%41"), "A");
    }

    #[test]
    fn only_loopback_hosts_may_read_the_page() {
        for host in ["127.0.0.1", "127.0.0.1:7979", "localhost:7979", "LOCALHOST"] {
            assert!(is_local_host(host), "{host}");
        }
        for host in [
            "",
            "evil.example",
            "evil.example:7979",
            "127.0.0.1.evil.example",
            "localhost.evil:80",
        ] {
            assert!(!is_local_host(host), "{host}");
        }
    }

    fn commit(
        repo: &git2::Repository,
        seconds: i64,
        parents: &[git2::Oid],
        files: &[&str],
    ) -> git2::Oid {
        let mut builder = repo.treebuilder(None).unwrap();
        for name in files {
            let blob = repo.blob(name.as_bytes()).unwrap();
            builder.insert(name, blob, 0o100644).unwrap();
        }
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let who = git2::Signature::new("T", "t@example.com", &git2::Time::new(seconds, 0)).unwrap();
        let parents: Vec<_> = parents
            .iter()
            .map(|p| repo.find_commit(*p).unwrap())
            .collect();
        let parents: Vec<_> = parents.iter().collect();
        repo.commit(None, &who, &who, "sim: step", &tree, &parents)
            .unwrap()
    }

    fn query(repo: &Path, data: &Path, since: i64) -> TimelineQuery {
        TimelineQuery {
            repo: repo.to_path_buf(),
            data_dir: Some(data.to_string_lossy().into_owned()),
            since: Utc.timestamp_opt(since, 0).unwrap(),
            after: None,
            assets_only: false,
            agents: false,
            limit: 100,
        }
    }

    #[test]
    fn merged_files_are_new_once_and_the_cursor_second_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let base = commit(&repo, 1_000, &[], &["a"]);
        let side = commit(&repo, 2_000, &[base], &["a", "b"]);
        let main = commit(&repo, 3_000, &[base], &["a", "c"]);
        let merge = commit(
            &repo,
            4_000,
            &[main, side],
            &["a", "b", "c", "only-in-merge"],
        );
        repo.set_head_detached(merge).unwrap();

        let mut q = query(dir.path(), dir.path(), 500);
        let events = git_events(&q).unwrap();
        let assets: Vec<_> = events.iter().filter(|e| e.kind == "asset").collect();
        assert_eq!(assets.len(), 4, "{assets:?}");
        assert!(assets.iter().any(|e| e.title == "only-in-merge"));
        assert_eq!(events.iter().filter(|e| e.kind == "commit").count(), 4);

        // An agent write later in the same second must not hide the commit.
        q.after = Some(Utc.timestamp_millis_opt(4_000_500).unwrap());
        assert_eq!(git_events(&q).unwrap().len(), 2);
        let page = build_timeline(&q).unwrap();
        assert_eq!(page["cursor"], "1970-01-01T01:06:40.500Z");

        // A window that opens partway through a second leaves that second out.
        q.after = None;
        q.since = Utc.timestamp_millis_opt(3_000_500).unwrap();
        assert_eq!(git_events(&q).unwrap().len(), 2);
    }

    #[test]
    fn agent_writes_match_the_exact_repo_path() {
        let data = tempfile::tempdir().unwrap();
        let project = data.path().join("projects/p");
        std::fs::create_dir_all(&project).unwrap();
        let root = Path::new("/w/it's_a%repo");
        let write = |id: usize, path: &str| {
            json!({
                "type": "assistant",
                "sessionId": "session-one",
                "timestamp": format!("2026-11-16T10:00:0{id}.000Z"),
                "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": format!("t{id}"), "name": "Write", "input": {"file_path": path, "content": "x"}}
                ]}
            })
            .to_string()
        };
        let lines = [
            write(1, "/w/it's_a%repo/src/new.rs"),
            write(2, "/w/it'sXa-other-repo/src/no.rs"),
            write(3, "/w/it's_a%repo-sibling/no.rs"),
            write(4, "/w/it's_a%repo/../elsewhere/no.rs"),
            // Same file and time as the first, but a separate tool call.
            write(1, "/w/it's_a%repo/src/new.rs").replace("\"t1\"", "\"t9\""),
            // Equivalent times written other ways, one of them before the window.
            write(5, "/w/it's_a%repo/zone.rs").replace("T10:00:05.000Z", "T12:00:05.000+02:00"),
            write(6, "/w/it's_a%repo/short.rs").replace("06.000Z", "06Z"),
            write(7, "/w/it's_a%repo/early.rs").replace("T10:00:07.000Z", "T10:00:07.000+02:00"),
            // A resumed conversation repeats the newest call.
            write(8, "/w/it's_a%repo/last.rs"),
            write(8, "/w/it's_a%repo/last.rs"),
        ];
        std::fs::write(project.join("session-one.jsonl"), lines.join("\n")).unwrap();

        let since = Utc
            .with_ymd_and_hms(2026, 11, 16, 9, 0, 0)
            .unwrap()
            .timestamp();
        let mut q = query(root, data.path(), since);
        q.limit = 2; // applied to the merged timeline, not to these rows
        let events = agent_events(&q, root).unwrap_or_else(|e| panic!("{}", e.message));
        let mut seen: Vec<_> = events
            .iter()
            .map(|e| (e.ts.as_str(), e.title.as_str(), e.id.as_str()))
            .collect();
        seen.sort_unstable();
        seen.dedup();
        let expected = [
            ("2026-11-16T10:00:01.000Z", "src/new.rs", "agent_write:t1"),
            ("2026-11-16T10:00:01.000Z", "src/new.rs", "agent_write:t9"),
            ("2026-11-16T10:00:05.000Z", "zone.rs", "agent_write:t5"),
            ("2026-11-16T10:00:06.000Z", "short.rs", "agent_write:t6"),
            ("2026-11-16T10:00:08.000Z", "last.rs", "agent_write:t8"),
        ];
        assert_eq!(seen, expected);
    }

    #[test]
    fn polling_with_a_small_limit_reaches_every_event() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let mut head = commit(&repo, 1_000, &[], &["a"]);
        // Three commits share one second, more than the page size of one.
        for (seconds, file) in [(2_000, "b"), (2_000, "c"), (2_000, "d"), (3_000, "e")] {
            head = commit(&repo, seconds, &[head], &[file]);
        }
        repo.set_head_detached(head).unwrap();

        let mut q = query(dir.path(), dir.path(), 500);
        q.limit = 1;
        q.after = Some(q.since);
        let mut seen = HashSet::new();
        for _ in 0..10 {
            let page = build_timeline(&q).unwrap();
            for event in page["events"].as_array().unwrap() {
                seen.insert(event["id"].as_str().unwrap().to_string());
            }
            if page["truncated"] == false {
                break;
            }
            let cursor = page["cursor"].as_str().unwrap();
            q.after = Some(DateTime::parse_from_rfc3339(cursor).unwrap().to_utc());
        }
        assert_eq!(seen.len(), 10, "5 commits and 5 new files: {seen:?}");
    }
}
