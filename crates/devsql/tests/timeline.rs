//! CLI and live-page coverage for `devsql timeline`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;

/// Stops the live page even when an assertion fails.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn repo_with_commit() -> TempDir {
    let dir = TempDir::new().expect("temp");
    let repo = git2::Repository::init(dir.path()).expect("init");
    let blob = repo.blob(b"one").expect("blob");
    let mut tree = repo.treebuilder(None).expect("tree builder");
    tree.insert("one.txt", blob, 0o100644).expect("insert");
    let tree = repo
        .find_tree(tree.write().expect("write tree"))
        .expect("tree");
    let who = git2::Signature::now("T", "t@example.com").expect("signature");
    repo.commit(Some("HEAD"), &who, &who, "sim: first step", &tree, &[])
        .expect("commit");
    dir
}

fn timeline(repo: &Path, data: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_devsql"));
    command.arg("timeline").arg("--repo").arg(repo);
    command.arg("--data-dir").arg(data);
    command
}

fn get(port: u16, path: &str, host: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("read timeout");
    write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").expect("request");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("reply");
    reply
}

#[test]
fn lists_commits_and_new_files() {
    let (repo, data) = (repo_with_commit(), TempDir::new().expect("data"));
    let output = timeline(repo.path(), data.path())
        .arg("--json")
        .output()
        .expect("run");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    let value: Value = serde_json::from_str(&text).expect("JSON");
    let events = value
        .pointer("/data/events")
        .or_else(|| value.get("events"))
        .and_then(Value::as_array)
        .expect("events");
    let kinds: Vec<_> = events.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(kinds.contains(&"commit"), "{text}");
    assert!(kinds.contains(&"asset"), "{text}");
}

#[test]
fn live_page_answers_only_local_hosts() {
    let (repo, data) = (repo_with_commit(), TempDir::new().expect("data"));
    let mut child = timeline(repo.path(), data.path())
        .args(["--serve", "--port", "0", "--since", "14d"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("serve");
    let stderr = child.stderr.take().expect("stderr");
    let _server = Server(child);
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let address = BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
            .find(|line| line.contains("http://127.0.0.1:"));
        let _ = sender.send(address);
    });
    let address = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("server starts in time")
        .expect("server address");
    let port: u16 = address
        .split("127.0.0.1:")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .and_then(|port| port.parse().ok())
        .expect("port");

    let local = format!("127.0.0.1:{port}");
    let page = get(port, "/", &local);
    assert!(page.contains("<html"));
    assert!(page.contains("\"14d\""), "the page opens on --since");
    assert!(get(port, "/events", &local).contains("first step"));

    let foreign = get(port, "/events", "evil.example");
    assert!(foreign.starts_with("HTTP/1.1 403"), "{foreign}");
    assert!(!foreign.contains("first step"), "{foreign}");
}
