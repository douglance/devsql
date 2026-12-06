use super::CodexIndex;
use crate::{redaction::redact_sensitive_text, Result};
use rusqlite::{params, OptionalExtension, TransactionBehavior};

const BATCH_SIZE: usize = 2_000;

#[derive(schemars::JsonSchema, serde::Deserialize, serde::Serialize)]
pub(crate) struct SearchHit {
    thread_id: String,
    record_index: i64,
    timestamp: Option<String>,
    role: String,
    cwd: Option<String>,
    excerpt: String,
}

#[derive(schemars::JsonSchema, serde::Deserialize, serde::Serialize)]
pub(crate) struct SearchOutput {
    matches: Vec<SearchHit>,
    last_sync_at_ms: Option<i64>,
    ingest_error_count: i64,
}

impl CodexIndex {
    pub(crate) fn search(
        &mut self,
        expression: &str,
        cwd: Option<&str>,
        limit: u32,
    ) -> Result<SearchOutput> {
        self.sync()?;
        self.prepare_message_search()?;

        loop {
            // Check coverage and read hits in the same snapshot. Another
            // process may have synced journals since the last batch.
            let snapshot = self.conn.transaction()?;
            let pending: bool = snapshot.query_row(
                "SELECT EXISTS(SELECT 1 FROM codex_search_pending)",
                [],
                |row| row.get(0),
            )?;
            if pending {
                drop(snapshot);
                self.index_message_batch()?;
                continue;
            }

            // Rank in the FTS index first. Loading message rows and
            // calculating snippets for every match makes broad queries slow.
            let mut statement = snapshot.prepare(
                "WITH candidates AS MATERIALIZED (
                     SELECT rowid AS id, rank AS score
                     FROM codex_message_fts
                     WHERE codex_message_fts MATCH ?1 AND (?2 IS NULL OR EXISTS (
                         SELECT 1 FROM codex_search_documents AS document
                         JOIN codex_threads AS thread USING (thread_id)
                         WHERE document.id = codex_message_fts.rowid AND thread.cwd = ?2
                     ))
                     ORDER BY rank, rowid
                     LIMIT ?3
                 )
                 SELECT message.thread_id, message.record_index, message.timestamp,
                        message.role, thread.cwd, candidates.id
                 FROM candidates
                 JOIN codex_search_documents AS document ON document.id = candidates.id
                 JOIN codex_messages AS message USING (thread_id, record_index)
                 JOIN codex_threads AS thread USING (thread_id)
                 ORDER BY candidates.score, candidates.id",
            )?;
            let mut snippet = snapshot.prepare(
                "SELECT snippet(codex_message_fts, 0, '', '', '…', 24)
                 FROM codex_message_fts WHERE codex_message_fts MATCH ?1 AND rowid = ?2",
            )?;
            let matches = statement
                .query_map(params![expression, cwd, limit], |row| {
                    let id: i64 = row.get(5)?;
                    let excerpt: String =
                        snippet.query_row(params![expression, id], |row| row.get(0))?;
                    Ok(SearchHit {
                        thread_id: row.get(0)?,
                        record_index: row.get(1)?,
                        timestamp: row.get(2)?,
                        role: row.get(3)?,
                        cwd: row.get(4)?,
                        excerpt: excerpt
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(320)
                            .collect(),
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            return Ok(SearchOutput {
                matches,
                last_sync_at_ms: snapshot
                    .query_row(
                        "SELECT CAST(value AS INTEGER) FROM index_meta
                         WHERE key = 'last_sync_completed_ms'",
                        [],
                        |row| row.get(0),
                    )
                    .optional()?,
                ingest_error_count: snapshot.query_row(
                    "SELECT count(*) FROM codex_ingest_errors",
                    [],
                    |row| row.get(0),
                )?,
            });
        }
    }

    fn prepare_message_search(&mut self) -> Result<()> {
        if self.message_search_ready()? {
            return Ok(());
        }
        // The search projection is additive. Existing cache users can keep
        // syncing messages without knowing how to build the search index.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS codex_message_fts USING fts5(text);
             CREATE TABLE IF NOT EXISTS codex_search_documents (
                 id INTEGER PRIMARY KEY,
                 thread_id TEXT NOT NULL,
                 record_index INTEGER NOT NULL,
                 UNIQUE (thread_id, record_index),
                 FOREIGN KEY (thread_id, record_index)
                     REFERENCES codex_messages(thread_id, record_index) ON DELETE CASCADE
             );
             CREATE TABLE IF NOT EXISTS codex_search_pending (
                 thread_id TEXT NOT NULL,
                 record_index INTEGER NOT NULL,
                 PRIMARY KEY (thread_id, record_index),
                 FOREIGN KEY (thread_id, record_index)
                     REFERENCES codex_messages(thread_id, record_index) ON DELETE CASCADE
             ) WITHOUT ROWID;
             CREATE TRIGGER IF NOT EXISTS codex_enqueue_search_message
             AFTER INSERT ON codex_messages
             WHEN new.is_canonical = 1 AND new.role IN ('user', 'assistant')
             BEGIN
                 INSERT INTO codex_search_pending VALUES (new.thread_id, new.record_index);
             END;
             CREATE TRIGGER IF NOT EXISTS codex_delete_search_message
             AFTER DELETE ON codex_search_documents
             BEGIN
                 DELETE FROM codex_message_fts WHERE rowid = old.id;
             END;
             INSERT OR IGNORE INTO codex_search_pending
                 SELECT thread_id, record_index FROM codex_messages
                 WHERE is_canonical = 1 AND role IN ('user', 'assistant')
                     AND NOT EXISTS (SELECT 1 FROM codex_search_documents
                         WHERE thread_id = codex_messages.thread_id
                           AND record_index = codex_messages.record_index);",
        )?;
        tx.commit()?;
        Ok(())
    }

    fn message_search_ready(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'codex_search_pending')",
            [],
            |row| row.get(0),
        )?)
    }

    fn index_message_batch(&mut self) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut pending = tx.prepare(
                "SELECT thread_id, record_index, coalesce(text, '') FROM
                 (SELECT * FROM codex_search_pending ORDER BY thread_id, record_index LIMIT ?)
                 JOIN codex_messages USING (thread_id, record_index)",
            )?;
            let messages = pending
                .query_map([BATCH_SIZE as i64], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut document = tx.prepare(
                "INSERT INTO codex_search_documents (thread_id, record_index) VALUES (?1, ?2)",
            )?;
            let mut fts =
                tx.prepare("INSERT INTO codex_message_fts (rowid, text) VALUES (?1, ?2)")?;
            let mut dequeue = tx.prepare(
                "DELETE FROM codex_search_pending WHERE thread_id = ?1 AND record_index = ?2",
            )?;
            for (thread, record, text) in messages {
                let id = document.insert(params![thread, record])?;
                fts.execute(params![id, redact_sensitive_text(&text)])?;
                dequeue.execute(params![thread, record])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_backfill_and_tracks_source_changes() {
        let folder = tempfile::tempdir().unwrap();
        let mut index = CodexIndex::open_at(
            &folder.path().join("unused-codex-home"),
            &folder.path().join("cache.sqlite"),
        )
        .unwrap();
        index.conn.execute_batch(
            "INSERT INTO codex_threads(thread_id, journal_path, state, compressed)
                 VALUES ('thread', 'session.jsonl', 'active', 0);
             INSERT INTO codex_messages(thread_id, record_index, text, role, is_canonical, source_path)
                 VALUES ('thread', 1, 'planet saturn', 'user', 1, 'session.jsonl'),
                        ('thread', 2, 'planet planet mars', 'assistant', 1, 'session.jsonl'),
                        ('thread', 3, 'hidden', 'developer', 1, 'session.jsonl');"
        ).unwrap();
        index.prepare_message_search().unwrap();
        // Simulate a stopped builder: the durable queue exists, with no
        // searchable documents populated yet.
        let cache = index.cache_path.clone();
        let root = index.codex_home.clone();
        drop(index);
        let mut index = CodexIndex::open_at(&root, &cache).unwrap();
        let result = index.search("planet", None, 10).unwrap();
        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].record_index, 2);
        assert!(index.search("hidden", None, 10).unwrap().matches.is_empty());
        index
            .conn
            .execute_batch(
                "INSERT OR REPLACE INTO codex_messages
                 (thread_id, record_index, text, role, is_canonical, source_path)
             VALUES ('thread', 1, 'mercury', 'user', 1, 'session.jsonl'),
                    ('thread', 4, 'venus', 'assistant', 1, 'session.jsonl');",
            )
            .unwrap();
        assert!(index.search("saturn", None, 10).unwrap().matches.is_empty());
        assert_eq!(
            index
                .search("mercury OR venus", None, 10)
                .unwrap()
                .matches
                .len(),
            2
        );
        index.conn.execute("DELETE FROM codex_threads", []).unwrap();
        assert!(index
            .search("planet OR mercury OR venus", None, 10)
            .unwrap()
            .matches
            .is_empty());
    }
}
