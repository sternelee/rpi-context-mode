//! SQLite FTS5 knowledge base: chunking, indexing, search and stats.

use crate::util::{extract_snippet, fts_query, query_tokens, truncate_chars};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_CHUNK_BYTES: usize = 4096;

#[derive(Debug, Clone)]
pub struct Chunk {
    pub title: String,
    pub content: String,
    pub has_code: bool,
}

#[derive(Debug, Clone)]
pub struct IndexResult {
    pub source_id: i64,
    pub label: String,
    pub total_chunks: usize,
    pub code_chunks: usize,
    pub bytes: usize,
}

#[derive(Debug, Clone)]
pub struct ChunkRow {
    pub title: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub id: i64,
    pub title: String,
    pub content: String,
    pub label: String,
    pub content_type: String,
    pub created_at: i64,
    pub rank: f64,
}

#[derive(Debug, Clone, Default)]
pub struct StoreStats {
    pub sources: usize,
    pub chunks: usize,
    pub code_chunks: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Relevance,
    Timeline,
}

pub struct Store {
    conn: Connection,
}

fn like_pattern(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

impl Store {
    pub fn open(root: &Path) -> Result<Self, String> {
        let path = crate::config::store_path(root);
        Self::open_path(&path)
    }

    pub fn open_path(path: &Path) -> Result<Self, String> {
        crate::config::ensure_parent(path)?;
        let conn = Connection::open(path)
            .map_err(|error| format!("cannot open context store {}: {error}", path.display()))?;
        let store = Self { conn };
        store.init()?;
        Ok(store)
    }

    pub fn path(root: &Path) -> std::path::PathBuf {
        crate::config::store_path(root)
    }

    fn init(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                r#"
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA busy_timeout = 5000;
                PRAGMA foreign_keys = ON;
                CREATE TABLE IF NOT EXISTS sources (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    label TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    origin TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL,
                    bytes INTEGER NOT NULL DEFAULT 0,
                    chunk_count INTEGER NOT NULL DEFAULT 0,
                    code_chunk_count INTEGER NOT NULL DEFAULT 0,
                    content_hash TEXT NOT NULL DEFAULT ''
                );
                CREATE INDEX IF NOT EXISTS idx_sources_label ON sources(label);
                CREATE TABLE IF NOT EXISTS chunks (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
                    title TEXT NOT NULL,
                    content TEXT NOT NULL,
                    content_type TEXT NOT NULL,
                    created_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_chunks_source ON chunks(source_id);
                CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
                    title,
                    content,
                    content='chunks',
                    content_rowid='id',
                    tokenize='porter unicode61'
                );
                CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
                    INSERT INTO chunks_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
                END;
                CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
                    INSERT INTO chunks_fts(chunks_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
                END;
                CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
                    INSERT INTO chunks_fts(chunks_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
                    INSERT INTO chunks_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
                END;
                CREATE TABLE IF NOT EXISTS fetch_cache (
                    url TEXT PRIMARY KEY,
                    label TEXT NOT NULL,
                    fetched_at INTEGER NOT NULL,
                    bytes INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE IF NOT EXISTS meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                );
                "#,
            )
            .map_err(|error| format!("cannot initialize context store: {error}"))
    }

    pub fn index_content(
        &self,
        label: &str,
        kind: &str,
        origin: &str,
        content: &str,
    ) -> Result<IndexResult, String> {
        if content.trim().is_empty() {
            return Err("cannot index empty content".into());
        }
        let bytes = content.len();
        let chunks = chunk_text(content);
        if chunks.is_empty() {
            return Err("content produced no indexable chunks".into());
        }
        let created_at = now_ms();
        let code_chunks = chunks.iter().filter(|chunk| chunk.has_code).count();
        let hash = crate::util::sha256_hex(content);
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|error| format!("cannot start index transaction: {error}"))?;
        tx.execute(
            "INSERT INTO sources (label, kind, origin, created_at, bytes, chunk_count, code_chunk_count, content_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                label,
                kind,
                origin,
                created_at,
                bytes as i64,
                chunks.len() as i64,
                code_chunks as i64,
                hash
            ],
        )
        .map_err(|error| format!("cannot insert source: {error}"))?;
        let source_id = tx.last_insert_rowid();
        {
            let mut insert = tx
                .prepare("INSERT INTO chunks (source_id, title, content, content_type, created_at) VALUES (?1, ?2, ?3, ?4, ?5)")
                .map_err(|error| format!("cannot prepare chunk insert: {error}"))?;
            for chunk in &chunks {
                insert
                    .execute(params![
                        source_id,
                        chunk.title,
                        chunk.content,
                        if chunk.has_code { "code" } else { "prose" },
                        created_at
                    ])
                    .map_err(|error| format!("cannot insert chunk: {error}"))?;
            }
        }
        tx.commit()
            .map_err(|error| format!("cannot commit index transaction: {error}"))?;
        Ok(IndexResult {
            source_id,
            label: label.to_string(),
            total_chunks: chunks.len(),
            code_chunks,
            bytes,
        })
    }

    pub fn index_json(
        &self,
        label: &str,
        kind: &str,
        origin: &str,
        raw: &str,
    ) -> Result<IndexResult, String> {
        let text = match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| raw.to_string()),
            Err(_) => raw.to_string(),
        };
        self.index_content(label, kind, origin, &text)
    }

    pub fn chunks_for_source(&self, source_id: i64) -> Result<Vec<ChunkRow>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT title, content FROM chunks WHERE source_id = ?1 ORDER BY id")
            .map_err(|error| format!("cannot prepare chunk query: {error}"))?;
        let rows = stmt
            .query_map(params![source_id], |row| {
                Ok(ChunkRow {
                    title: row.get(0)?,
                    content: row.get(1)?,
                })
            })
            .map_err(|error| format!("cannot query chunks: {error}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| format!("cannot read chunk row: {error}"))?);
        }
        Ok(out)
    }

    pub fn search(
        &self,
        query: &str,
        limit: usize,
        source: Option<&str>,
        content_type: Option<&str>,
        sort: SortMode,
        source_id: Option<i64>,
    ) -> Result<Vec<SearchResult>, String> {
        let tokens = query_tokens(query);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }
        let limit = limit.clamp(1, 20) as i64;
        let mut results: Vec<SearchResult> = Vec::new();
        let mut seen: HashMap<i64, usize> = HashMap::new();

        if sort == SortMode::Relevance {
            for all in [true, false] {
                let expr = fts_query(&tokens, all);
                if expr.is_empty() {
                    continue;
                }
                if let Ok(rows) = self.search_fts(&expr, limit, source, content_type, source_id) {
                    for row in rows {
                        if let Some(existing) = seen.get(&row.id).copied() {
                            if row.rank < results[existing].rank {
                                results[existing] = row;
                            }
                        } else {
                            seen.insert(row.id, results.len());
                            results.push(row);
                        }
                    }
                }
                if results.len() >= limit as usize {
                    break;
                }
            }
        }

        // Timeline ignores FTS ranking but still uses query matching.
        if sort == SortMode::Timeline && results.is_empty() {
            let expr = fts_query(&tokens, false);
            if let Ok(rows) =
                self.search_fts_timeline(&expr, limit, source, content_type, source_id)
            {
                results = rows;
            }
        }

        if results.len() < limit as usize {
            if let Ok(rows) =
                self.search_like(&tokens, limit, source, content_type, source_id, sort)
            {
                for row in rows {
                    if let Some(existing) = seen.get(&row.id).copied() {
                        if sort == SortMode::Relevance && row.rank < results[existing].rank {
                            results[existing] = row;
                        }
                    } else if results.len() < limit as usize {
                        seen.insert(row.id, results.len());
                        results.push(row);
                    }
                }
            }
        }

        if sort == SortMode::Relevance {
            results.sort_by(|a, b| {
                a.rank
                    .partial_cmp(&b.rank)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        } else {
            results.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        }
        results.truncate(limit as usize);
        Ok(results)
    }

    fn search_fts(
        &self,
        expr: &str,
        limit: i64,
        source: Option<&str>,
        content_type: Option<&str>,
        source_id: Option<i64>,
    ) -> Result<Vec<SearchResult>, String> {
        let sql = r#"
            SELECT c.id, c.title, c.content, s.label, c.content_type, c.created_at,
                   bm25(chunks_fts, 5.0, 1.0) AS rank
            FROM chunks_fts
            JOIN chunks c ON c.id = chunks_fts.rowid
            JOIN sources s ON s.id = c.source_id
            WHERE chunks_fts MATCH ?1
              AND (?2 IS NULL OR s.label LIKE ?2 ESCAPE '\')
              AND (?3 IS NULL OR c.content_type = ?3)
              AND (?4 IS NULL OR c.source_id = ?4)
            ORDER BY rank
            LIMIT ?5
        "#;
        let source_pattern = source.map(like_pattern);
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|error| format!("cannot prepare search: {error}"))?;
        let rows = stmt
            .query_map(
                params![expr, source_pattern, content_type, source_id, limit],
                |row| {
                    Ok(SearchResult {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        content: row.get(2)?,
                        label: row.get(3)?,
                        content_type: row.get(4)?,
                        created_at: row.get(5)?,
                        rank: row.get(6)?,
                    })
                },
            )
            .map_err(|error| format!("search failed: {error}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| format!("cannot read search row: {error}"))?);
        }
        Ok(out)
    }

    fn search_fts_timeline(
        &self,
        expr: &str,
        limit: i64,
        source: Option<&str>,
        content_type: Option<&str>,
        source_id: Option<i64>,
    ) -> Result<Vec<SearchResult>, String> {
        let sql = r#"
            SELECT c.id, c.title, c.content, s.label, c.content_type, c.created_at,
                   bm25(chunks_fts, 5.0, 1.0) AS rank
            FROM chunks_fts
            JOIN chunks c ON c.id = chunks_fts.rowid
            JOIN sources s ON s.id = c.source_id
            WHERE chunks_fts MATCH ?1
              AND (?2 IS NULL OR s.label LIKE ?2 ESCAPE '\')
              AND (?3 IS NULL OR c.content_type = ?3)
              AND (?4 IS NULL OR c.source_id = ?4)
            ORDER BY c.created_at DESC, c.id DESC
            LIMIT ?5
        "#;
        let source_pattern = source.map(like_pattern);
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|error| format!("cannot prepare timeline search: {error}"))?;
        let rows = stmt
            .query_map(
                params![expr, source_pattern, content_type, source_id, limit],
                |row| {
                    Ok(SearchResult {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        content: row.get(2)?,
                        label: row.get(3)?,
                        content_type: row.get(4)?,
                        created_at: row.get(5)?,
                        rank: row.get(6)?,
                    })
                },
            )
            .map_err(|error| format!("timeline search failed: {error}"))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|error| format!("cannot read timeline row: {error}"))?);
        }
        Ok(out)
    }

    fn search_like(
        &self,
        tokens: &[String],
        limit: i64,
        source: Option<&str>,
        content_type: Option<&str>,
        source_id: Option<i64>,
        sort: SortMode,
    ) -> Result<Vec<SearchResult>, String> {
        let term = tokens
            .iter()
            .max_by_key(|token| token.len())
            .cloned()
            .unwrap_or_default();
        if term.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = format!("%{}%", term);
        let sql = r#"
            SELECT c.id, c.title, c.content, s.label, c.content_type, c.created_at
            FROM chunks c
            JOIN sources s ON s.id = c.source_id
            WHERE (c.content LIKE ?1 ESCAPE '\' OR c.title LIKE ?1 ESCAPE '\')
              AND (?2 IS NULL OR s.label LIKE ?2 ESCAPE '\')
              AND (?3 IS NULL OR c.content_type = ?3)
              AND (?4 IS NULL OR c.source_id = ?4)
            ORDER BY c.created_at DESC, c.id DESC
            LIMIT ?5
        "#;
        let source_pattern = source.map(like_pattern);
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|error| format!("cannot prepare fallback search: {error}"))?;
        let rows = stmt
            .query_map(
                params![pattern, source_pattern, content_type, source_id, limit * 4],
                |row| {
                    Ok(SearchResult {
                        id: row.get(0)?,
                        title: row.get(1)?,
                        content: row.get(2)?,
                        label: row.get(3)?,
                        content_type: row.get(4)?,
                        created_at: row.get(5)?,
                        rank: 0.0,
                    })
                },
            )
            .map_err(|error| format!("fallback search failed: {error}"))?;
        let mut out = Vec::new();
        for row in rows {
            let mut result = row.map_err(|error| format!("cannot read fallback row: {error}"))?;
            let lower_content = result.content.to_lowercase();
            let lower_title = result.title.to_lowercase();
            let matched = tokens
                .iter()
                .filter(|token| {
                    lower_content.contains(token.as_str()) || lower_title.contains(token.as_str())
                })
                .count();
            if matched == 0 {
                continue;
            }
            result.rank = -(matched as f64);
            out.push(result);
        }
        if sort == SortMode::Relevance {
            out.sort_by(|a, b| {
                a.rank
                    .partial_cmp(&b.rank)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        out.truncate(limit as usize);
        Ok(out)
    }

    pub fn distinctive_terms(&self, source_id: i64) -> Vec<String> {
        let mut stmt = match self
            .conn
            .prepare("SELECT content FROM chunks WHERE source_id = ?1 ORDER BY id LIMIT 80")
        {
            Ok(stmt) => stmt,
            Err(_) => return Vec::new(),
        };
        let rows = match stmt.query_map(params![source_id], |row| row.get::<_, String>(0)) {
            Ok(rows) => rows,
            Err(_) => return Vec::new(),
        };
        let mut counts: HashMap<String, usize> = HashMap::new();
        for content in rows.flatten() {
            for token in query_tokens(&content) {
                if token.len() < 4 || token.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                *counts.entry(token).or_insert(0) += 1;
            }
        }
        let mut pairs: Vec<(String, usize)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        pairs.into_iter().take(24).map(|(token, _)| token).collect()
    }

    pub fn stats(&self) -> Result<StoreStats, String> {
        let (sources, chunks, code_chunks, bytes): (i64, i64, i64, i64) = self
            .conn
            .query_row(
                r#"
                SELECT
                    (SELECT COUNT(*) FROM sources),
                    (SELECT COUNT(*) FROM chunks),
                    (SELECT COUNT(*) FROM chunks WHERE content_type = 'code'),
                    COALESCE((SELECT SUM(bytes) FROM sources), 0)
                "#,
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|error| format!("cannot read store stats: {error}"))?;
        Ok(StoreStats {
            sources: sources as usize,
            chunks: chunks as usize,
            code_chunks: code_chunks as usize,
            bytes: bytes.max(0) as u64,
        })
    }

    pub fn purge_all(&self) -> Result<usize, String> {
        let sources: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sources", [], |row| row.get(0))
            .unwrap_or(0);
        self.conn
            .execute_batch(
                "DELETE FROM chunks; DELETE FROM sources; DELETE FROM fetch_cache; DELETE FROM meta;",
            )
            .map_err(|error| format!("cannot purge store: {error}"))?;
        Ok(sources.max(0) as usize)
    }

    pub fn purge_source(&self, source: &str) -> Result<usize, String> {
        let pattern = like_pattern(source);
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sources WHERE label LIKE ?1 ESCAPE '\\'",
                params![pattern],
                |row| row.get(0),
            )
            .unwrap_or(0);
        // Delete chunks explicitly so the FTS delete trigger fires for every
        // row instead of relying on foreign-key cascade behavior.
        self.conn
            .execute(
                "DELETE FROM chunks WHERE source_id IN (SELECT id FROM sources WHERE label LIKE ?1 ESCAPE '\\')",
                params![pattern],
            )
            .map_err(|error| format!("cannot purge chunks: {error}"))?;
        self.conn
            .execute(
                "DELETE FROM sources WHERE label LIKE ?1 ESCAPE '\\'",
                params![pattern],
            )
            .map_err(|error| format!("cannot purge source: {error}"))?;
        let _ = self.conn.execute(
            "DELETE FROM fetch_cache WHERE label LIKE ?1 ESCAPE '\\'",
            params![pattern],
        );
        Ok(count.max(0) as usize)
    }

    pub fn fetch_cache_get(&self, url: &str) -> Result<Option<(String, i64, i64)>, String> {
        self.conn
            .query_row(
                "SELECT label, fetched_at, bytes FROM fetch_cache WHERE url = ?1",
                params![url],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|error| format!("cannot read fetch cache: {error}"))
    }

    pub fn fetch_cache_put(&self, url: &str, label: &str, bytes: usize) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO fetch_cache (url, label, fetched_at, bytes) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(url) DO UPDATE SET label = excluded.label, fetched_at = excluded.fetched_at, bytes = excluded.bytes",
                params![url, label, now_ms(), bytes as i64],
            )
            .map_err(|error| format!("cannot write fetch cache: {error}"))?;
        Ok(())
    }

    pub fn add_metric(&self, key: &str, delta: i64) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + CAST(excluded.value AS INTEGER) AS TEXT)",
                params![key, delta.to_string()],
            )
            .map_err(|error| format!("cannot update metric {key}: {error}"))?;
        Ok(())
    }

    #[cfg(test)]
    pub fn set_metric(&self, key: &str, value: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|error| format!("cannot set metric {key}: {error}"))?;
        Ok(())
    }

    #[cfg(test)]
    pub fn metric(&self, key: &str) -> i64 {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
    }

    pub fn metrics(&self) -> HashMap<String, i64> {
        let mut out = HashMap::new();
        if let Ok(mut stmt) = self.conn.prepare("SELECT key, value FROM meta") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            }) {
                for (key, value) in rows.flatten() {
                    if let Ok(parsed) = value.parse::<i64>() {
                        out.insert(key, parsed);
                    }
                }
            }
        }
        out
    }

    pub fn source_chunks_for_label(&self, label: &str) -> usize {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM chunks c JOIN sources s ON s.id = c.source_id WHERE s.label = ?1",
                params![label],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize
    }

    pub fn sources_summary(&self, limit: usize) -> Vec<(String, i64, i64)> {
        let mut out = Vec::new();
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT label, chunk_count, bytes FROM sources ORDER BY id DESC LIMIT ?1")
        else {
            return out;
        };
        if let Ok(rows) = stmt.query_map(params![limit as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        }) {
            for row in rows.flatten() {
                out.push(row);
            }
        }
        out
    }

    pub fn db_size(&self) -> u64 {
        let path = self
            .conn
            .query_row("PRAGMA database_list", [], |row| row.get::<_, String>(2))
            .ok()
            .unwrap_or_default();
        fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
    }
}

pub fn is_code_chunk(content: &str) -> bool {
    if content.contains("```") {
        return true;
    }
    let mut signals = 0usize;
    for line in content.lines().take(200) {
        let trimmed = line.trim_start();
        if trimmed.starts_with("#!/")
            || trimmed.starts_with("fn ")
            || trimmed.starts_with("pub fn ")
            || trimmed.starts_with("function ")
            || trimmed.starts_with("async function ")
            || trimmed.starts_with("def ")
            || trimmed.starts_with("class ")
            || trimmed.starts_with("import ")
            || trimmed.starts_with("from ")
            || trimmed.starts_with("const ")
            || trimmed.starts_with("let ")
            || trimmed.starts_with("return ")
            || trimmed.starts_with("SELECT ")
            || trimmed.starts_with("curl ")
            || trimmed.contains("=> {")
            || trimmed.ends_with(';')
            || trimmed == "}"
        {
            signals += 1;
            if signals >= 2 {
                return true;
            }
        }
    }
    false
}

fn chunk_title(content: &str, fallback: &str) -> String {
    for line in content.lines() {
        let trimmed = line.trim().trim_start_matches('#').trim();
        if !trimmed.is_empty() {
            return truncate_chars(trimmed, 80);
        }
    }
    truncate_chars(fallback, 80)
}

fn split_long_section(section: &str, max_bytes: usize) -> Vec<String> {
    if section.len() <= max_bytes {
        return vec![section.to_string()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    for line in section.split_inclusive('\n') {
        if line.len() > max_bytes {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            let mut rest = line;
            while rest.len() > max_bytes {
                let mut end = max_bytes;
                while end > 0 && !rest.is_char_boundary(end) {
                    end -= 1;
                }
                if let Some(space) = rest[..end].rfind(char::is_whitespace) {
                    if space > end / 2 {
                        end = space + 1;
                    }
                }
                out.push(rest[..end].trim_end().to_string());
                rest = &rest[end..];
            }
            if !rest.trim().is_empty() {
                current.push_str(rest);
            }
            continue;
        }
        if current.len() + line.len() > max_bytes {
            out.push(std::mem::take(&mut current).trim_end().to_string());
        }
        current.push_str(line);
    }
    if !current.trim().is_empty() {
        out.push(current.trim_end().to_string());
    }
    out.into_iter()
        .filter(|item| !item.trim().is_empty())
        .collect()
}

/// Chunk markdown/text into bounded sections. Headings are preferred, blank
/// lines are the fallback for naturally sectioned output.
pub fn chunk_text(text: &str) -> Vec<Chunk> {
    let mut sections: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_fence = false;
    let mut heading_sections = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        let is_heading = !in_fence && {
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ')
        };
        if is_heading && !current.trim().is_empty() {
            sections.push(std::mem::take(&mut current).trim().to_string());
            heading_sections += 1;
        }
        current.push_str(line);
        current.push('\n');
    }
    if !current.trim().is_empty() {
        sections.push(current.trim().to_string());
    }

    if heading_sections == 0 {
        let blank_sections: Vec<String> = text
            .split("\n\n")
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect();
        if blank_sections.len() >= 3 && blank_sections.len() <= 200 && text.len() <= 5000 {
            sections = blank_sections;
        }
    }

    let mut chunks: Vec<Chunk> = Vec::new();
    for section in sections {
        for part in split_long_section(&section, MAX_CHUNK_BYTES) {
            let title = chunk_title(&part, "section");
            chunks.push(Chunk {
                title,
                has_code: is_code_chunk(&part),
                content: part,
            });
        }
    }
    if chunks.is_empty() && !text.trim().is_empty() {
        chunks.push(Chunk {
            title: chunk_title(text, "content"),
            has_code: is_code_chunk(text),
            content: text.trim().to_string(),
        });
    }
    chunks
}

/// Render a search hit with a focused snippet (shared by ctx_search/batch).
pub fn render_hit(query: &str, result: &SearchResult, max_chars: usize) -> String {
    let tokens = query_tokens(query);
    let snippet = extract_snippet(&result.content, &tokens, max_chars);
    format!(
        "### {}\nsource: {} ({})\n{}\n",
        result.title, result.label, result.content_type, snippet
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_db() -> std::path::PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "rpi-context-mode-store-{}-{seq}.db",
            std::process::id()
        ))
    }

    #[test]
    fn chunking_prefers_headings_and_bounds_size() {
        let text = "# Intro\nhello\n\n# Details\nworld\n";
        let chunks = chunk_text(text);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].title, "Intro");
        assert_eq!(chunks[1].title, "Details");

        let long = format!("# Big\n{}", "word ".repeat(4000));
        let chunks = chunk_text(&long);
        assert!(chunks.len() > 1);
        assert!(chunks
            .iter()
            .all(|chunk| chunk.content.len() <= MAX_CHUNK_BYTES + 8));
    }

    #[test]
    fn fts_index_and_search_roundtrip() {
        let path = temp_db();
        let store = Store::open_path(&path).unwrap();
        let indexed = store
            .index_content(
                "docs",
                "inline",
                "",
                "# Auth\nOAuth tokens rotate every hour.\n\n# Billing\nInvoices are generated monthly.",
            )
            .unwrap();
        assert_eq!(indexed.total_chunks, 2);
        let hits = store
            .search(
                "oauth rotation",
                2,
                Some("docs"),
                None,
                SortMode::Relevance,
                None,
            )
            .unwrap();
        assert!(!hits.is_empty());
        assert!(hits[0].content.contains("OAuth"));
        let stats = store.stats().unwrap();
        assert_eq!(stats.sources, 1);
        assert_eq!(stats.chunks, 2);
        let removed = store.purge_source("docs").unwrap();
        assert_eq!(removed, 1);
        assert_eq!(store.stats().unwrap().chunks, 0);
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path.display()));
        let _ = fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn fallback_search_matches_partial_terms_without_fts_hit() {
        let path = temp_db();
        let store = Store::open_path(&path).unwrap();
        store
            .index_content(
                "src",
                "file",
                "a.rs",
                "# Parser\nfn parse_expression() { todo!() }",
            )
            .unwrap();
        let hits = store
            .search("parse_expression", 2, None, None, SortMode::Relevance, None)
            .unwrap();
        assert!(!hits.is_empty());
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path.display()));
        let _ = fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn metrics_accumulate() {
        let path = temp_db();
        let store = Store::open_path(&path).unwrap();
        store.add_metric("bytes_indexed", 100).unwrap();
        store.add_metric("bytes_indexed", 50).unwrap();
        assert_eq!(store.metric("bytes_indexed"), 150);
        store.set_metric("calls.ctx_execute", "3").unwrap();
        assert_eq!(store.metric("calls.ctx_execute"), 3);
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(format!("{}-wal", path.display()));
        let _ = fs::remove_file(format!("{}-shm", path.display()));
    }
}
