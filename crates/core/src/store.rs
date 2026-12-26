use anyhow::{Context, Result, anyhow};
use jiff::{Timestamp, civil, tz::Offset};
use rusqlite::{Connection, OptionalExtension, ffi::sqlite3_auto_extension, params};
use serde::{Deserialize, Serialize};
use sqlite_vec::sqlite3_vec_init;
use std::path::Path;
use std::sync::Once;
use zerocopy::IntoBytes;

use crate::backup::backup_on_version_change;
use crate::changeset::{Op, Outcome, assign_sid, resolve};

static VEC_INIT: Once = Once::new();

pub(crate) const AUTO_LINK_THRESHOLD: f64 = 0.3;
pub(crate) const AUTO_LINK_MAX_NEIGHBORS: usize = 5;
pub(crate) const AUTO_MERGE_THRESHOLD: f64 = 0.15;
/// Successor hops followed when forwarding a retired memory.
const MAX_FORWARD_HOPS: usize = 8;

#[derive(Debug, Clone)]
pub struct ScoringConfig {
    pub similarity_weight: f64,
    pub recency_weight: f64,
    pub frequency_weight: f64,
    pub link_weight: f64,
    pub rating_weight: f64,
    pub half_life_days: f64,
    pub tag_boost_weight: f64,
    pub fts_weight: f64,
    pub boost_tags: Vec<String>,
}

impl Default for ScoringConfig {
    fn default() -> Self {
        Self {
            similarity_weight: 1.0,
            recency_weight: 0.1,
            frequency_weight: 0.05,
            link_weight: 0.1,
            rating_weight: 0.15,
            half_life_days: 7.0,
            tag_boost_weight: 0.2,
            fts_weight: 0.5,
            boost_tags: Vec::new(),
        }
    }
}

fn register_sqlite_vec() {
    VEC_INIT.call_once(|| unsafe {
        #[allow(clippy::missing_transmute_annotations)]
        sqlite3_auto_extension(Some(std::mem::transmute(sqlite3_vec_init as *const ())));
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Active,
    Retired,
}

impl Status {
    fn parse(s: &str) -> Self {
        if s == "retired" { Status::Retired } else { Status::Active }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    /// Short stable id: a unique prefix of the uuid.
    #[serde(default)]
    pub id: String,
    pub mnemonic: String,
    pub content: String,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mnemonics: Vec<String>,
    pub distance: f64,
    pub score: f64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub recall_count: i64,
    pub last_recalled_at: Option<Timestamp>,
    pub useful_count: i64,
    pub not_useful_count: i64,
    pub links: Vec<MemoryLink>,
    #[serde(default)]
    pub status: Status,
    /// Title of the memory that superseded this one, when retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryLink {
    pub source_mnemonic: String,
    pub target_mnemonic: String,
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub target_id: String,
    pub link_type: String,
    pub created_at: Timestamp,
}

pub struct MemoryStore {
    conn: Connection,
    scoring: ScoringConfig,
}

fn open_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(())
}

impl MemoryStore {
    pub fn new(db_path: &Path) -> Result<Self> {
        register_sqlite_vec();

        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating db directory: {}", parent.display()))?;
        }

        let mut conn = Connection::open(db_path)
            .with_context(|| format!("opening database: {}", db_path.display()))?;
        open_connection(&conn)?;
        backup_on_version_change(&mut conn, db_path, env!("CARGO_PKG_VERSION"))?;
        let store = Self {
            conn,
            scoring: ScoringConfig::default(),
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn in_memory() -> Result<Self> {
        register_sqlite_vec();
        let conn = Connection::open_in_memory()?;
        open_connection(&conn)?;
        let store = Self {
            conn,
            scoring: ScoringConfig::default(),
        };
        store.migrate()?;
        Ok(store)
    }

    pub fn set_boost_tags(&mut self, tags: Vec<String>) {
        self.scoring.boost_tags = tags;
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    fn migrate(&self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                mnemonic TEXT NOT NULL UNIQUE,
                content TEXT NOT NULL,
                tags TEXT DEFAULT '[]',
                created_at TEXT DEFAULT (datetime('now')),
                updated_at TEXT DEFAULT (datetime('now')),
                recall_count INTEGER NOT NULL DEFAULT 0,
                last_recalled_at TEXT
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS memory_vectors USING vec0(
                memory_id INTEGER PRIMARY KEY,
                embedding float[384]
            );

            CREATE TABLE IF NOT EXISTS memory_links (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
                target_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
                link_type TEXT NOT NULL CHECK(link_type IN ('related', 'supersedes', 'derived_from')),
                created_at TEXT DEFAULT (datetime('now')),
                UNIQUE(source_id, target_id, link_type)
            );",
        )?;

        // Handle existing DBs that lack the new columns
        let add_column = |sql: &str| -> Result<()> {
            match self.conn.execute_batch(sql) {
                Ok(_) => Ok(()),
                Err(e) if e.to_string().contains("duplicate column") => Ok(()),
                Err(e) => Err(e.into()),
            }
        };
        add_column("ALTER TABLE memories ADD COLUMN recall_count INTEGER NOT NULL DEFAULT 0;")?;
        add_column("ALTER TABLE memories ADD COLUMN last_recalled_at TEXT;")?;
        add_column("ALTER TABLE memories ADD COLUMN uuid TEXT;")?;
        add_column("ALTER TABLE memories ADD COLUMN useful_count INTEGER NOT NULL DEFAULT 0;")?;
        add_column("ALTER TABLE memories ADD COLUMN not_useful_count INTEGER NOT NULL DEFAULT 0;")?;

        // Backfill UUIDs for existing rows
        self.conn.execute_batch(
            "UPDATE memories SET uuid = lower(hex(randomblob(4)) || '-' || hex(randomblob(2)) || '-4' || substr(hex(randomblob(2)),2) || '-' || substr('89ab', abs(random()) % 4 + 1, 1) || substr(hex(randomblob(2)),2) || '-' || hex(randomblob(6))) WHERE uuid IS NULL;"
        )?;

        self.conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_memories_uuid ON memories(uuid);"
        )?;

        // --- Multiple mnemonics migration ---
        // 1. Add title column to memories
        add_column("ALTER TABLE memories ADD COLUMN title TEXT;")?;

        // 2. Backfill title from mnemonic
        self.conn.execute_batch(
            "UPDATE memories SET title = mnemonic WHERE title IS NULL;"
        )?;

        // 3. Unique index on title
        self.conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_memories_title ON memories(title);"
        )?;

        // 4. Create mnemonics table + backfill
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mnemonics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
                text TEXT NOT NULL UNIQUE,
                created_at TEXT DEFAULT (datetime('now'))
            );"
        )?;
        self.conn.execute_batch(
            "INSERT OR IGNORE INTO mnemonics (memory_id, text, created_at)
             SELECT id, mnemonic, created_at FROM memories;"
        )?;

        // 5. Create mnemonic_vectors virtual table
        self.conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS mnemonic_vectors USING vec0(
                mnemonic_id INTEGER PRIMARY KEY,
                embedding float[384]
            );"
        )?;

        // 6. Vector migration: copy from memory_vectors to mnemonic_vectors if needed
        let mv_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM mnemonic_vectors", [], |row| row.get(0),
        )?;
        let old_mv_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM memory_vectors", [], |row| row.get(0),
        )?;
        if mv_count == 0 && old_mv_count > 0 {
            let mut stmt = self.conn.prepare(
                "SELECT mv.memory_id, mv.embedding FROM memory_vectors mv"
            )?;
            let rows: Vec<(i64, Vec<u8>)> = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?.collect::<std::result::Result<Vec<_>, _>>()?;

            for (memory_id, embedding_blob) in &rows {
                let mnemonic_id: Option<i64> = self.conn.query_row(
                    "SELECT id FROM mnemonics WHERE memory_id = ?1 LIMIT 1",
                    params![memory_id],
                    |row| row.get(0),
                ).ok();
                if let Some(mn_id) = mnemonic_id {
                    self.conn.execute(
                        "INSERT OR IGNORE INTO mnemonic_vectors (mnemonic_id, embedding) VALUES (?1, ?2)",
                        params![mn_id, embedding_blob],
                    )?;
                }
            }
        }

        // 7. FTS rebuild: detect old-style triggers (referencing new.mnemonic)
        //    and rebuild to use title+content
        let needs_fts_rebuild = {
            let trigger_sql: Option<String> = self.conn.query_row(
                "SELECT sql FROM sqlite_master WHERE type='trigger' AND name='memory_fts_ai'",
                [],
                |row| row.get(0),
            ).ok();
            match trigger_sql {
                Some(sql) => sql.contains("new.mnemonic"),
                None => false, // no trigger yet, create fresh
            }
        };

        let fts_exists: bool = self.conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_fts'",
            [],
            |row| row.get::<_, i64>(0),
        ).map(|c| c > 0)?;

        if needs_fts_rebuild {
            // Drop old triggers and FTS table, recreate with title+content
            self.conn.execute_batch(
                "DROP TRIGGER IF EXISTS memory_fts_ai;
                 DROP TRIGGER IF EXISTS memory_fts_ad;
                 DROP TRIGGER IF EXISTS memory_fts_au;
                 DROP TABLE IF EXISTS memory_fts;"
            )?;
        }

        if needs_fts_rebuild || !fts_exists {
            self.conn.execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
                    title,
                    content,
                    content='memories',
                    content_rowid='id',
                    tokenize='porter unicode61'
                );

                CREATE TRIGGER IF NOT EXISTS memory_fts_ai AFTER INSERT ON memories BEGIN
                    INSERT INTO memory_fts(rowid, title, content)
                    VALUES (new.id, new.title, new.content);
                END;

                CREATE TRIGGER IF NOT EXISTS memory_fts_ad AFTER DELETE ON memories BEGIN
                    INSERT INTO memory_fts(memory_fts, rowid, title, content)
                    VALUES ('delete', old.id, old.title, old.content);
                END;

                CREATE TRIGGER IF NOT EXISTS memory_fts_au AFTER UPDATE ON memories BEGIN
                    INSERT INTO memory_fts(memory_fts, rowid, title, content)
                    VALUES ('delete', old.id, old.title, old.content);
                    INSERT INTO memory_fts(rowid, title, content)
                    VALUES (new.id, new.title, new.content);
                END;"
            )?;

            // Backfill FTS
            let mem_count: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM memories", [], |row| row.get(0),
            )?;
            if mem_count > 0 {
                self.conn.execute_batch(
                    "INSERT INTO memory_fts(rowid, title, content)
                     SELECT id, title, content FROM memories;"
                )?;
            }
        } else {
            // Fresh DB or already migrated — ensure FTS and triggers exist
            self.conn.execute_batch(
                "CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
                    title,
                    content,
                    content='memories',
                    content_rowid='id',
                    tokenize='porter unicode61'
                );

                CREATE TRIGGER IF NOT EXISTS memory_fts_ai AFTER INSERT ON memories BEGIN
                    INSERT INTO memory_fts(rowid, title, content)
                    VALUES (new.id, new.title, new.content);
                END;

                CREATE TRIGGER IF NOT EXISTS memory_fts_ad AFTER DELETE ON memories BEGIN
                    INSERT INTO memory_fts(memory_fts, rowid, title, content)
                    VALUES ('delete', old.id, old.title, old.content);
                END;

                CREATE TRIGGER IF NOT EXISTS memory_fts_au AFTER UPDATE ON memories BEGIN
                    INSERT INTO memory_fts(memory_fts, rowid, title, content)
                    VALUES ('delete', old.id, old.title, old.content);
                    INSERT INTO memory_fts(rowid, title, content)
                    VALUES (new.id, new.title, new.content);
                END;"
            )?;

            // Backfill FTS if empty (first run on existing DB)
            let fts_count: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM memory_fts", [], |row| row.get(0),
            )?;
            let mem_count: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM memories", [], |row| row.get(0),
            )?;
            if fts_count == 0 && mem_count > 0 {
                self.conn.execute_batch(
                    "INSERT INTO memory_fts(rowid, title, content)
                     SELECT id, title, content FROM memories;"
                )?;
            }
        }

        // --- Retirement and short ids ---
        add_column("ALTER TABLE memories ADD COLUMN status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active', 'retired'));")?;
        add_column("ALTER TABLE memories ADD COLUMN retired_at TEXT;")?;
        add_column("ALTER TABLE memories ADD COLUMN sid TEXT;")?;
        let missing: Vec<i64> = self.conn.prepare("SELECT id FROM memories WHERE sid IS NULL ORDER BY id")?
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        for id in missing {
            assign_sid(&self.conn, id)?;
        }
        self.conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_memories_sid ON memories(sid);
             CREATE INDEX IF NOT EXISTS idx_memories_status ON memories(status);"
        )?;

        // --- Tag roots ---
        add_column("ALTER TABLE memories ADD COLUMN root_of TEXT;")?;
        self.conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_memories_root_of ON memories(root_of) WHERE root_of IS NOT NULL;"
        )?;

        // --- Transcript ingest watermarks ---
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ingest_watermarks (
                session_id TEXT PRIMARY KEY,
                until_ts TEXT NOT NULL,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );"
        )?;

        // --- Auth tables migration ---
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT UNIQUE NOT NULL,
                acl TEXT NOT NULL DEFAULT '*:none',
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS oauth_providers (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT UNIQUE NOT NULL,
                provider_type TEXT NOT NULL,
                client_id TEXT NOT NULL,
                client_secret TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                config TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS user_identities (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                provider_id INTEGER NOT NULL REFERENCES oauth_providers(id) ON DELETE CASCADE,
                provider_username TEXT NOT NULL,
                provider_user_id TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE(provider_id, provider_user_id)
            );

            CREATE TABLE IF NOT EXISTS oauth_clients (
                client_id TEXT PRIMARY KEY,
                client_secret_hash TEXT,
                redirect_uris TEXT NOT NULL DEFAULT '[]',
                client_name TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS oauth_codes (
                code TEXT PRIMARY KEY,
                client_id TEXT NOT NULL,
                user_id INTEGER NOT NULL REFERENCES users(id),
                code_challenge TEXT NOT NULL,
                redirect_uri TEXT NOT NULL,
                expires_at TEXT NOT NULL,
                used INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS oauth_tokens (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                access_token_hash TEXT UNIQUE NOT NULL,
                refresh_token_hash TEXT UNIQUE,
                client_id TEXT NOT NULL,
                user_id INTEGER NOT NULL REFERENCES users(id),
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES users(id),
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (datetime('now'))
            );"
        )?;

        Ok(())
    }

    /// Timestamp of the last transcript entry ingested for `session_id`.
    pub fn ingest_watermark(&self, session_id: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT until_ts FROM ingest_watermarks WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Get all mnemonic texts for a memory.
    pub fn get_mnemonics_for_memory(conn: &Connection, memory_id: i64) -> Result<Vec<String>> {
        let mut stmt = conn.prepare(
            "SELECT text FROM mnemonics WHERE memory_id = ?1 ORDER BY id"
        )?;
        let results = stmt.query_map(params![memory_id], |row| row.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(results)
    }

    pub fn add_mnemonic(&self, title: &str, text: &str, embedding: &[f32]) -> Result<()> {
        self.apply(&[Op::AddAlias { target: title.into(), text: text.into(), embedding: embedding.to_vec() }])?;
        Ok(())
    }

    pub fn remove_mnemonic(&self, title: &str, text: &str) -> Result<()> {
        self.apply(&[Op::RemoveAlias { target: title.into(), text: text.into() }])?;
        Ok(())
    }

    pub fn memorize(
        &self,
        mnemonic: &str,
        content: &str,
        tags: &[String],
        embedding: &[f32],
    ) -> Result<MemorizeResult> {
        self.memorize_with_options(mnemonic, content, tags, embedding, false)
    }

    /// Like `memorize`, but when `skip_merge` is true, suppresses auto-merge
    /// and neighbor distance info (for shared/ACL-gated access).
    pub fn memorize_with_options(
        &self,
        mnemonic: &str,
        content: &str,
        tags: &[String],
        embedding: &[f32],
        skip_merge: bool,
    ) -> Result<MemorizeResult> {
        let op = Op::Memorize {
            mnemonic: mnemonic.into(),
            content: content.into(),
            tags: tags.to_vec(),
            embedding: embedding.to_vec(),
            auto_merge: !skip_merge,
        };
        match self.apply(&[op])?.pop() {
            Some(Outcome::Memorized(r)) => Ok(r),
            _ => unreachable!("Memorize yields Memorized"),
        }
    }

    /// Make `key` the root of `tag` (taking it from any previous root), or
    /// with `None` stop it being a root. See [`Op::SetRoot`].
    pub fn set_root(&self, key: &str, tag: Option<&str>) -> Result<()> {
        self.apply(&[Op::SetRoot { target: key.into(), tag: tag.map(Into::into) }])?;
        Ok(())
    }

    pub fn link(&self, source: &str, target: &str, link_type: &str) -> Result<()> {
        self.apply(&[Op::Link { source: source.into(), target: target.into(), link_type: link_type.into(), created_at: None }])?;
        Ok(())
    }

    pub fn unlink(&self, source: &str, target: &str, link_type: &str) -> Result<()> {
        self.apply(&[Op::Unlink { source: source.into(), target: target.into(), link_type: link_type.into() }])?;
        Ok(())
    }

    /// Merge two memories: keep absorbs discard's content, tags, links, and mnemonics;
    /// discard is retired as superseded by keep. `embedding` is of keep's title.
    pub fn merge(&self, keep: &str, discard: &str, embedding: &[f32]) -> Result<()> {
        self.apply(&[Op::Merge { keep: keep.into(), discard: discard.into(), embedding: embedding.to_vec() }])?;
        Ok(())
    }

    /// Hide a memory from recall and list, optionally naming its replacement.
    pub fn retire(&self, key: &str, superseded_by: Option<&str>) -> Result<()> {
        self.apply(&[Op::Retire { target: key.into(), superseded_by: superseded_by.map(Into::into) }])?;
        Ok(())
    }

    /// Undo `retire`. `embedding` is of the memory's title.
    pub fn restore(&self, key: &str, embedding: &[f32]) -> Result<()> {
        self.apply(&[Op::Restore { target: key.into(), embedding: embedding.to_vec() }])?;
        Ok(())
    }

    pub fn get_links(&self, key: &str) -> Result<Vec<MemoryLink>> {
        self.links_of(resolve(&self.conn, key)?)
    }

    fn links_of(&self, id: i64) -> Result<Vec<MemoryLink>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT s.title, t.title, s.sid, t.sid, ml.link_type, ml.created_at
             FROM memory_links ml
             JOIN memories s ON s.id = ml.source_id
             JOIN memories t ON t.id = ml.target_id
             WHERE ml.source_id = ?1 OR ml.target_id = ?1
             ORDER BY ml.id",
        )?;
        let links = stmt
            .query_map(params![id], |row| {
                Ok(MemoryLink {
                    source_mnemonic: row.get(0)?,
                    target_mnemonic: row.get(1)?,
                    source_id: row.get(2)?,
                    target_id: row.get(3)?,
                    link_type: row.get(4)?,
                    created_at: parse_sqlite_datetime(&row.get::<_, String>(5)?),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(links)
    }

    /// The most recent memory linked as superseding `id`.
    fn successor(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT source_id FROM memory_links WHERE target_id = ?1 AND link_type = 'supersedes'
                 ORDER BY id DESC LIMIT 1",
                params![id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Follow successors from a retired memory to the first active one, if any.
    fn forward(&self, mut id: i64) -> Result<Option<i64>> {
        for _ in 0..MAX_FORWARD_HOPS {
            match self.successor(id)? {
                Some(next) if self.status_of(next)? == Status::Active => return Ok(Some(next)),
                Some(next) => id = next,
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    fn status_of(&self, id: i64) -> Result<Status> {
        let s: String = self.conn.query_row("SELECT status FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
        Ok(Status::parse(&s))
    }

    fn load_memory(&self, id: i64, distance: f64) -> Result<Memory> {
        let mut mem = self.conn.query_row(
            "SELECT sid, title, content, tags, created_at, updated_at, recall_count,
                    last_recalled_at, useful_count, not_useful_count, status
             FROM memories WHERE id = ?1",
            params![id],
            |row| {
                Ok(Memory {
                    id: row.get(0)?,
                    mnemonic: row.get(1)?,
                    content: row.get(2)?,
                    tags: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
                    mnemonics: Vec::new(),
                    distance,
                    score: 0.0,
                    created_at: parse_sqlite_datetime(&row.get::<_, String>(4)?),
                    updated_at: parse_sqlite_datetime(&row.get::<_, String>(5)?),
                    recall_count: row.get(6)?,
                    last_recalled_at: row.get::<_, Option<String>>(7)?.as_deref().map(parse_sqlite_datetime),
                    useful_count: row.get(8)?,
                    not_useful_count: row.get(9)?,
                    links: Vec::new(),
                    status: Status::parse(&row.get::<_, String>(10)?),
                    superseded_by: None,
                })
            },
        )?;
        mem.mnemonics = Self::get_mnemonics_for_memory(&self.conn, id)?;
        mem.links = self.links_of(id)?;
        if mem.status == Status::Retired {
            mem.superseded_by = self.title_of(self.forward(id)?)?;
        }
        Ok(mem)
    }

    fn title_of(&self, id: Option<i64>) -> Result<Option<String>> {
        id.map(|id| self.conn.query_row("SELECT title FROM memories WHERE id = ?1", params![id], |r| r.get(0)))
            .transpose()
            .map_err(Into::into)
    }

    /// Nearest memories by any of their mnemonics: (memory id, best distance), closest first.
    fn knn(&self, embedding: &[f32], k: usize, include_retired: bool) -> Result<Vec<(i64, f64)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT mn.memory_id, v.distance, m.status
             FROM mnemonic_vectors v
             JOIN mnemonics mn ON mn.id = v.mnemonic_id
             JOIN memories m ON m.id = mn.memory_id
             WHERE v.embedding MATCH ?1 AND v.k = ?2
             ORDER BY v.distance",
        )?;
        let mut seen = std::collections::HashSet::new();
        let rows = stmt
            .query_map(params![embedding.as_bytes(), k], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?, r.get::<_, String>(2)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|(id, _, status)| (include_retired || status == "active") && seen.insert(*id))
            .map(|(id, d, _)| (id, d))
            .collect();
        Ok(rows)
    }

    pub fn find_nearest(
        &self,
        embedding: &[f32],
        threshold: f64,
        exclude_title: &str,
    ) -> Result<Vec<(String, f64)>> {
        let mut out = Vec::new();
        for (id, distance) in self.knn(embedding, (AUTO_LINK_MAX_NEIGHBORS + 1) * 3, false)? {
            let title: String = self.conn.query_row("SELECT title FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
            if title != exclude_title && distance < threshold {
                out.push((title, distance));
            }
        }
        Ok(out)
    }

    /// Active memories ranked by composite score. Retired ones are left out.
    pub fn recall(
        &self,
        query_embedding: &[f32],
        limit: usize,
        tags: Option<&[String]>,
        fts_query: Option<&str>,
        exclude_tags: Option<&[String]>,
    ) -> Result<Vec<Memory>> {
        let opts = RecallOptions { limit, tags, fts_query, exclude_tags, include_retired: false };
        Ok(self.recall_with(query_embedding, &opts)?.memories)
    }

    /// Rank, then bump recall stats on what is returned.
    pub fn recall_with(&self, query_embedding: &[f32], opts: &RecallOptions) -> Result<Recalled> {
        let recalled = self.rank(query_embedding, opts)?;
        let mut stmt = self.conn.prepare_cached(
            "UPDATE memories SET recall_count = recall_count + 1, last_recalled_at = datetime('now') WHERE sid = ?1",
        )?;
        for m in &recalled.memories {
            stmt.execute(params![m.id])?;
        }
        Ok(recalled)
    }

    /// Why a tag-filtered recall came back empty: the memories each filter tag
    /// reaches, tags resembling any that reach none, and how many results the
    /// query has without the filter. `min_score` and `readable` mirror the
    /// caller's own filtering of results.
    pub fn explain_empty(
        &self,
        query_embedding: &[f32],
        opts: &RecallOptions,
        min_score: f64,
        readable: &dyn Fn(&[String]) -> bool,
    ) -> Result<EmptyRecall> {
        let mut stmt = self.conn.prepare("SELECT tags FROM memories WHERE status = 'active'")?;
        let rows: Vec<Vec<String>> = stmt
            .query_map([], |r| Ok(serde_json::from_str(&r.get::<_, String>(0)?).unwrap_or_default()))?
            .collect::<std::result::Result<Vec<Vec<String>>, _>>()?
            .into_iter()
            .filter(|tags| readable(tags))
            .collect();

        let mut counts: std::collections::BTreeMap<&str, i64> = Default::default();
        for t in rows.iter().flatten() {
            *counts.entry(t).or_default() += 1;
        }
        let counts: Vec<TagCount> = counts.into_iter().map(|(tag, count)| TagCount { tag: tag.into(), count }).collect();

        let filters = opts
            .tags
            .unwrap_or_default()
            .iter()
            .map(|f| {
                let memories = rows.iter().filter(|tags| tags.iter().any(|t| tag_within(t, f))).count();
                let similar = if memories == 0 { similar_tags(f, &counts) } else { Vec::new() };
                FilterReach { tag: f.clone(), memories, similar }
            })
            .collect();

        let unfiltered = self
            .rank(query_embedding, &RecallOptions { tags: None, ..opts.clone() })?
            .memories
            .iter()
            .filter(|m| m.score >= min_score && readable(&m.tags))
            .count();

        Ok(EmptyRecall { filters, unfiltered })
    }

    /// Active memories ranked by composite score, with no side effects.
    fn rank(&self, query_embedding: &[f32], opts: &RecallOptions) -> Result<Recalled> {
        let limit = opts.limit;
        // Overfetch for reranking, dedup, tag filtering and retired memories.
        let base_fetch = limit * 5;
        let fetch_limit = if opts.tags.is_some() { base_fetch * 4 } else { base_fetch };

        // Build FTS match set if query provided
        let fts_matches: std::collections::HashSet<i64> = match opts.fts_query {
            Some(q) if !q.is_empty() => {
                let escaped = q.replace('"', "\"\"");
                let mut fts_stmt = self.conn.prepare("SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?1")?;
                fts_stmt
                    .query_map(params![format!("\"{}\"", escaped)], |row| row.get::<_, i64>(0))?
                    .filter_map(|r| r.ok())
                    .collect()
            }
            _ => std::collections::HashSet::new(),
        };

        let mut candidates: Vec<(i64, Memory)> = Vec::new();
        for (id, distance) in self.knn(query_embedding, fetch_limit, true)? {
            let mem = self.load_memory(id, distance)?;
            let within = |filter: &[String]| filter.iter().any(|f| mem.tags.iter().any(|t| tag_within(t, f)));
            let tag_ok = opts.tags.is_none_or(within);
            let excluded = opts.exclude_tags.is_some_and(within);
            if tag_ok && !excluded {
                candidates.push((id, mem));
            }
        }

        let similarity_map: std::collections::HashMap<String, f64> = candidates
            .iter()
            .map(|(_, m)| (m.mnemonic.clone(), 1.0 - m.distance))
            .collect();
        let lambda = (2.0_f64).ln() / self.scoring.half_life_days;
        let now = Timestamp::now();

        for (id, mem) in &mut candidates {
            let similarity = 1.0 - mem.distance;
            let recency = mem
                .last_recalled_at
                .map_or(0.0, |ts| (-lambda * days_between(ts, now)).exp());
            let frequency = (1.0 + mem.recall_count as f64).ln();
            let link_boost: f64 = mem
                .links
                .iter()
                .filter_map(|l| {
                    let other = if l.source_mnemonic == mem.mnemonic { &l.target_mnemonic } else { &l.source_mnemonic };
                    similarity_map.get(other).copied()
                })
                .take(3)
                .sum();
            let rating_signal = {
                let total = (mem.useful_count + mem.not_useful_count) as f64;
                if total > 0.0 {
                    let ratio = (mem.useful_count - mem.not_useful_count) as f64 / total;
                    ratio * total.sqrt() / (total.sqrt() + 1.0)
                } else {
                    0.0
                }
            };
            let tag_boost = if self.scoring.boost_tags.is_empty() {
                0.0
            } else {
                let matches = mem.tags.iter().filter(|t| self.scoring.boost_tags.contains(t)).count();
                matches as f64 / self.scoring.boost_tags.len() as f64
            };
            let fts_boost = if fts_matches.contains(id) { 1.0 } else { 0.0 };

            mem.score = self.scoring.similarity_weight * similarity
                + self.scoring.recency_weight * recency
                + self.scoring.frequency_weight * frequency
                + self.scoring.link_weight * link_boost
                + self.scoring.rating_weight * rating_signal
                + self.scoring.tag_boost_weight * tag_boost
                + self.scoring.fts_weight * fts_boost;
        }
        candidates.sort_by(|(_, a), (_, b)| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));

        // Retired memories that would have ranked become stubs pointing at their successor.
        let mut memories = Vec::new();
        let mut superseded = Vec::new();
        for (_, mem) in candidates {
            if memories.len() == limit {
                break;
            }
            if mem.status == Status::Retired && !opts.include_retired {
                if let Some(successor) = mem.superseded_by.clone() {
                    superseded.push(Superseded { mnemonic: mem.mnemonic, id: mem.id, successor });
                }
                continue;
            }
            memories.push(mem);
        }
        superseded.retain(|s| !memories.iter().any(|m| m.mnemonic == s.successor));
        superseded.dedup_by(|a, b| a.successor == b.successor);

        Ok(Recalled { memories, superseded })
    }

    /// Fetch memories by title, alias or short id. A retired memory forwards to
    /// its active successor unless `include_retired`.
    pub fn get(&self, keys: &[String], include_retired: bool) -> Result<Vec<Got>> {
        keys.iter()
            .map(|key| {
                let Ok(id) = resolve(&self.conn, key) else {
                    return Ok(Got { key: key.clone(), memory: None, forwarded_from: None });
                };
                let mem = self.load_memory(id, 0.0)?;
                if mem.status == Status::Retired
                    && !include_retired
                    && let Some(next) = self.forward(id)?
                {
                    return Ok(Got {
                        key: key.clone(),
                        memory: Some(self.load_memory(next, 0.0)?),
                        forwarded_from: Some(mem.mnemonic),
                    });
                }
                Ok(Got { key: key.clone(), memory: Some(mem), forwarded_from: None })
            })
            .collect()
    }

    /// Browse without search. With no tag, returns tag groups only; with a tag,
    /// a page of headlines for memories carrying it or any tag below it
    /// (`tag/…`, `tag:…`), plus its sub-groups. Tag `*` pages every memory.
    /// `visible` filters by a memory's tags.
    pub fn list(&self, opts: &ListOptions, visible: &dyn Fn(&[String]) -> bool) -> Result<ListPage> {
        let mut stmt = self.conn.prepare(
            "SELECT sid, title, tags, updated_at, length(content), status FROM memories
             WHERE ?1 OR status = 'active' ORDER BY title",
        )?;
        let rows: Vec<Headline> = stmt
            .query_map(params![opts.include_retired], |r| {
                Ok(Headline {
                    id: r.get(0)?,
                    mnemonic: r.get(1)?,
                    tags: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                    updated_at: parse_sqlite_datetime(&r.get::<_, String>(3)?),
                    chars: r.get(4)?,
                    status: Status::parse(&r.get::<_, String>(5)?),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|h| visible(&h.tags))
            .collect();

        let mut page = ListPage { total: rows.len(), ..Default::default() };
        let Some(tag) = opts.tag else {
            page.untagged = rows.iter().filter(|h| h.tags.is_empty()).count();
            page.groups = group_tags(&rows, None);
            return Ok(page);
        };

        let matching: Vec<Headline> = if tag == "*" {
            rows
        } else {
            page.groups = group_tags(&rows, Some(tag));
            rows.into_iter().filter(|h| h.tags.iter().any(|t| tag_within(t, tag))).collect()
        };
        page.total = matching.len();
        let start = opts.after.map_or(0, |after| matching.partition_point(|h| h.mnemonic.as_str() <= after));
        page.items = matching.into_iter().skip(start).take(opts.limit + 1).collect();
        if page.items.len() > opts.limit {
            page.items.truncate(opts.limit);
            page.next = page.items.last().map(|h| h.mnemonic.clone());
        }
        page.start = start;
        Ok(page)
    }

    /// Permanently delete retired memories retired at least `older_than_days`
    /// ago that nothing links to. Returns their titles.
    pub fn gc(&self, older_than_days: u32) -> Result<Vec<String>> {
        let tx = self.conn.unchecked_transaction()?;
        let doomed: Vec<(i64, String)> = tx
            .prepare(
                "SELECT id, title FROM memories m
                 WHERE status = 'retired' AND retired_at <= datetime('now', ?1)
                 AND NOT EXISTS (SELECT 1 FROM memory_links l WHERE l.target_id = m.id)",
            )?
            .query_map(params![format!("-{older_than_days} days")], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        for (id, _) in &doomed {
            purge(&tx, *id)?;
        }
        tx.commit()?;
        Ok(doomed.into_iter().map(|(_, t)| t).collect())
    }

    pub fn list_all_summaries(&self) -> Result<Vec<MemorySummary>> {
        let ids: Vec<i64> = self
            .conn
            .prepare("SELECT id FROM memories ORDER BY recall_count DESC, updated_at DESC")?
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        ids.into_iter()
            .map(|id| {
                let m = self.load_memory(id, 0.0)?;
                Ok(MemorySummary {
                    id: m.id,
                    mnemonic: m.mnemonic,
                    content: m.content,
                    tags: m.tags,
                    mnemonics: m.mnemonics,
                    recall_count: m.recall_count,
                    useful_count: m.useful_count,
                    not_useful_count: m.not_useful_count,
                    status: m.status,
                    superseded_by: m.superseded_by,
                })
            })
            .collect()
    }

    pub fn find_merge_candidates(
        &self,
        embedding: &[f32],
        threshold: f64,
        exclude: &std::collections::HashSet<String>,
        limit: usize,
    ) -> Result<Vec<MergeCandidate>> {
        let fetch = (limit + exclude.len() + 1) * 3; // extra for dedup
        let mut out = Vec::new();
        for (id, distance) in self.knn(embedding, fetch, false)? {
            if out.len() == limit || distance >= threshold {
                break;
            }
            let m = self.load_memory(id, distance)?;
            if !exclude.contains(&m.mnemonic) {
                out.push(MergeCandidate {
                    mnemonic: m.mnemonic,
                    content: m.content,
                    tags: m.tags,
                    distance,
                    recall_count: m.recall_count,
                });
            }
        }
        Ok(out)
    }

    /// Exact lookup by title, alias or short id, without forwarding.
    pub fn get_memory_by_mnemonic(&self, key: &str) -> Result<Option<Memory>> {
        match resolve(&self.conn, key) {
            Ok(id) => Ok(Some(self.load_memory(id, 0.0)?)),
            Err(_) => Ok(None),
        }
    }

    pub fn rate(&self, title: &str, useful: bool) -> Result<()> {
        let column = if useful {
            "useful_count"
        } else {
            "not_useful_count"
        };
        let rows = self.conn.execute(
            &format!(
                "UPDATE memories SET {column} = {column} + 1 WHERE title = ?1"
            ),
            params![title],
        )?;
        if rows == 0 {
            return Err(anyhow!("memory not found: {}", title));
        }
        Ok(())
    }

    /// Rate multiple memories at once. Returns the list of titles that were NOT found.
    pub fn rate_batch(&self, titles: &[String], useful: bool) -> Result<Vec<String>> {
        let column = if useful {
            "useful_count"
        } else {
            "not_useful_count"
        };
        let mut not_found = Vec::new();
        for title in titles {
            let rows = self.conn.execute(
                &format!(
                    "UPDATE memories SET {column} = {column} + 1 WHERE title = ?1"
                ),
                params![title],
            )?;
            if rows == 0 {
                not_found.push(title.clone());
            }
        }
        Ok(not_found)
    }

    /// Replace content and tags, renaming first if `new_title` differs.
    pub fn update_memory(
        &self,
        title: &str,
        new_title: &str,
        content: &str,
        tags: &[String],
        embedding: &[f32],
    ) -> Result<()> {
        self.apply(&[
            Op::Rename { target: title.into(), new_title: new_title.into(), embedding: embedding.to_vec() },
            Op::SetContent { target: new_title.into(), content: content.into() },
            Op::SetTags { target: new_title.into(), tags: tags.to_vec() },
        ])?;
        Ok(())
    }

    pub fn rename_memory(&self, old_title: &str, new_title: &str, embedding: &[f32]) -> Result<()> {
        self.apply(&[Op::Rename {
            target: old_title.into(),
            new_title: new_title.into(),
            embedding: embedding.to_vec(),
        }])?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn edit_memory(
        &self,
        title: &str,
        new_title: Option<&str>,
        add_tags: &[String],
        remove_tags: &[String],
        new_embedding: Option<&[f32]>,
        add_mnemonics: &[String],
        remove_mnemonics: &[String],
        mnemonic_embeddings: &[Vec<f32>],
    ) -> Result<EditResult> {
        let mut ops = Vec::new();
        if !add_tags.is_empty() || !remove_tags.is_empty() {
            ops.push(Op::Tags { target: title.into(), add: add_tags.to_vec(), remove: remove_tags.to_vec() });
        }
        let target = match new_title {
            Some(t) => {
                let embedding = new_embedding
                    .ok_or_else(|| anyhow!("new_embedding required when changing title"))?;
                ops.push(Op::Rename { target: title.into(), new_title: t.into(), embedding: embedding.to_vec() });
                t
            }
            None => title,
        };
        for (text, emb) in add_mnemonics.iter().zip(mnemonic_embeddings) {
            ops.push(Op::AddAlias { target: target.into(), text: text.clone(), embedding: emb.clone() });
        }
        for text in remove_mnemonics {
            ops.push(Op::RemoveAlias { target: target.into(), text: text.clone() });
        }
        self.edit(title, target, &ops)
    }

    /// Apply `ops` to one memory and report its resulting state. `title` is its
    /// key before the edit; `after` its key once `ops` have run.
    pub fn edit(&self, title: &str, after: &str, ops: &[Op]) -> Result<EditResult> {
        self.apply(ops)?;
        let id = resolve(&self.conn, after)?;
        let (new_title, tags_json): (String, String) = self.conn.query_row(
            "SELECT title, tags FROM memories WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(EditResult {
            re_embedded: new_title != title,
            old_mnemonic: title.to_string(),
            new_mnemonic: new_title,
            tags: serde_json::from_str(&tags_json).unwrap_or_default(),
            mnemonics: Self::get_mnemonics_for_memory(&self.conn, id)?,
        })
    }

    /// Rename `old_tag` and every tag below it; returns the memories changed.
    pub fn rename_tag(&self, old_tag: &str, new_tag: &str) -> Result<usize> {
        match self.apply(&[Op::RenameTag { from: old_tag.into(), to: new_tag.into() }])?.pop() {
            Some(Outcome::Retagged(n)) => Ok(n),
            _ => unreachable!("RenameTag yields Retagged"),
        }
    }

    /// For each of `tags` no active memory carries yet, existing tags it
    /// likely duplicates: a typo or case variant (`projct:foo`, `Project:foo`),
    /// or a bare segment of a longer tag (`foo`, `project:foo`).
    pub fn near_duplicate_tags(&self, tags: &[String]) -> Result<Vec<NearTag>> {
        let existing = self.list_tags(None)?;
        let mut seen = std::collections::HashSet::new();
        Ok(tags
            .iter()
            .filter(|t| seen.insert(t.as_str()) && !existing.iter().any(|e| &e.tag == *t))
            .filter_map(|t| {
                let similar = near_tags(t, &existing);
                (!similar.is_empty()).then(|| NearTag { tag: t.clone(), similar })
            })
            .collect())
    }

    /// Permanently delete a memory, its aliases, vectors and links.
    pub fn delete_memory(&self, key: &str) -> Result<bool> {
        let Ok(id) = resolve(&self.conn, key) else { return Ok(false) };
        let tx = self.conn.unchecked_transaction()?;
        purge(&tx, id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Tags on active memories, with counts; only those starting with `prefix` if given.
    pub fn list_tags(&self, prefix: Option<&str>) -> Result<Vec<TagCount>> {
        let mut stmt = self.conn.prepare(
            "SELECT json_each.value AS tag, COUNT(*) AS count
             FROM memories, json_each(memories.tags)
             WHERE memories.status = 'active' AND substr(json_each.value, 1, length(?1)) = ?1
             GROUP BY tag
             ORDER BY count DESC, tag ASC",
        )?;

        let results = stmt
            .query_map(params![prefix.unwrap_or("")], |row| {
                Ok(TagCount {
                    tag: row.get(0)?,
                    count: row.get(1)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(results)
    }

    pub fn get_all_links(&self) -> Result<Vec<MemoryLink>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.title, t.title, ml.link_type, ml.created_at, s.sid, t.sid
             FROM memory_links ml
             JOIN memories s ON s.id = ml.source_id
             JOIN memories t ON t.id = ml.target_id",
        )?;

        let links = stmt
            .query_map([], |row| {
                let created_at_str: String = row.get(3)?;
                Ok(MemoryLink {
                    source_mnemonic: row.get(0)?,
                    target_mnemonic: row.get(1)?,
                    source_id: row.get(4)?,
                    target_id: row.get(5)?,
                    link_type: row.get(2)?,
                    created_at: parse_sqlite_datetime(&created_at_str),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(links)
    }
}

const SQLITE_DATETIME: &str = "%Y-%m-%d %H:%M:%S";

/// Parse a SQLite UTC datetime string ("YYYY-MM-DD HH:MM:SS"); the Unix epoch if malformed.
pub(crate) fn parse_sqlite_datetime(s: &str) -> Timestamp {
    civil::DateTime::strptime(SQLITE_DATETIME, s)
        .and_then(|dt| Offset::UTC.to_timestamp(dt))
        .unwrap_or_default()
}

/// Format a timestamp as a SQLite UTC datetime string.
pub(crate) fn format_sqlite_datetime(ts: Timestamp) -> String {
    ts.strftime(SQLITE_DATETIME).to_string()
}

fn days_between(earlier: Timestamp, later: Timestamp) -> f64 {
    (later.duration_since(earlier).as_secs_f64() / 86400.0).max(0.0)
}

fn purge(conn: &Connection, id: i64) -> Result<()> {
    // vec0 tables have no FK cascade
    conn.execute(
        "DELETE FROM mnemonic_vectors WHERE mnemonic_id IN (SELECT id FROM mnemonics WHERE memory_id = ?1)",
        params![id],
    )?;
    conn.execute("DELETE FROM memory_vectors WHERE memory_id = ?1", params![id])?;
    conn.execute("DELETE FROM memories WHERE id = ?1", params![id])?;
    Ok(())
}

const TAG_SEPARATORS: [char; 2] = ['/', ':'];

/// `tag` is `parent` or sits below it (`parent/…`, `parent:…`).
pub(crate) fn tag_within(tag: &str, parent: &str) -> bool {
    tag.strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(TAG_SEPARATORS))
}

/// Up to five tags resembling `filter`: sharing its last segment (`foo` for
/// `project:foo`) or within a few edits of it. Closest first, then most used.
fn similar_tags(filter: &str, tags: &[TagCount]) -> Vec<TagCount> {
    let leaf = |t: &str| t.rsplit(TAG_SEPARATORS).next().unwrap_or(t).to_lowercase();
    let filter = filter.to_lowercase();
    let filter_leaf = leaf(&filter);
    let max_edits = (filter.len() / 3).max(2);
    let mut scored: Vec<(bool, usize, &TagCount)> = tags
        .iter()
        .filter_map(|tc| {
            let tag = tc.tag.to_lowercase();
            let tag_leaf = leaf(&tag);
            let shares = |hay: &str, needle: &str| needle.len() >= 3 && hay.contains(needle);
            let related = shares(&tag, &filter_leaf) || shares(&filter, &tag_leaf);
            let edits = strsim::levenshtein(&filter, &tag).min(strsim::levenshtein(&filter_leaf, &tag_leaf));
            (related || edits <= max_edits).then_some((!related, edits, tc))
        })
        .collect();
    scored.sort_by(|a, b| (a.0, a.1, -a.2.count).cmp(&(b.0, b.1, -b.2.count)));
    scored.into_iter().take(5).map(|(_, _, tc)| tc.clone()).collect()
}

/// Up to three tags `tag` likely duplicates: equal ignoring case, within one
/// edit for 5+ characters or two for 8+, or one being a bare segment that ends
/// the other (`foo`, `project:foo`). Closest first, then most used.
fn near_tags(tag: &str, existing: &[TagCount]) -> Vec<TagCount> {
    let tag = tag.to_lowercase();
    let max_edits = match tag.chars().count() {
        ..5 => 0,
        5..8 => 1,
        _ => 2,
    };
    let ends_with_segment = |long: &str, bare: &str| {
        !bare.contains(TAG_SEPARATORS)
            && long.strip_suffix(bare).is_some_and(|head| head.ends_with(TAG_SEPARATORS))
    };
    let mut scored: Vec<(usize, &TagCount)> = existing
        .iter()
        .filter_map(|tc| {
            let other = tc.tag.to_lowercase();
            let edits = strsim::levenshtein(&tag, &other);
            let segment = ends_with_segment(&other, &tag) || ends_with_segment(&tag, &other);
            (edits <= max_edits || segment).then_some((if segment { 0 } else { edits }, tc))
        })
        .collect();
    scored.sort_by_key(|&(edits, tc)| (edits, -tc.count));
    scored.into_iter().take(3).map(|(_, tc)| tc.clone()).collect()
}

/// Group tags one level below `parent` (or at the top level), counting
/// distinct memories and distinct tags in each group.
fn group_tags(rows: &[Headline], parent: Option<&str>) -> Vec<TagGroup> {
    use std::collections::{BTreeMap, HashSet};
    let mut groups: BTreeMap<String, (HashSet<&str>, HashSet<&str>)> = BTreeMap::new();
    for h in rows {
        for t in &h.tags {
            let (base, rest) = match parent {
                None => ("", t.as_str()),
                Some(p) if t.len() > p.len() && tag_within(t, p) => t.split_at(p.len() + 1),
                Some(_) => continue,
            };
            let seg_end = rest.find(TAG_SEPARATORS).unwrap_or(rest.len());
            let key = format!("{base}{}", &rest[..seg_end]);
            let entry = groups.entry(key).or_default();
            entry.0.insert(&h.id);
            entry.1.insert(t);
        }
    }
    let mut out: Vec<TagGroup> = groups
        .into_iter()
        .map(|(tag, (mems, tags))| TagGroup {
            subtags: tags.iter().filter(|t| **t != tag).count(),
            memories: mems.len(),
            tag,
        })
        .collect();
    out.sort_by(|a, b| b.memories.cmp(&a.memories).then_with(|| a.tag.cmp(&b.tag)));
    out
}


#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySummary {
    pub id: String,
    pub mnemonic: String,
    pub content: String,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mnemonics: Vec<String>,
    pub recall_count: i64,
    pub useful_count: i64,
    pub not_useful_count: i64,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RecallOptions<'a> {
    pub limit: usize,
    pub tags: Option<&'a [String]>,
    pub fts_query: Option<&'a str>,
    pub exclude_tags: Option<&'a [String]>,
    pub include_retired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Recalled {
    pub memories: Vec<Memory>,
    /// Retired memories that would have ranked, and what replaced them.
    pub superseded: Vec<Superseded>,
}

/// See [`MemoryStore::explain_empty`].
#[derive(Debug, Clone, Serialize)]
pub struct EmptyRecall {
    pub filters: Vec<FilterReach>,
    /// Results the query returns with no tag filter.
    pub unfiltered: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct FilterReach {
    pub tag: String,
    /// Active memories carrying the tag or a tag below it.
    pub memories: usize,
    /// Existing tags resembling it, when it reaches nothing.
    pub similar: Vec<TagCount>,
}

impl std::fmt::Display for EmptyRecall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for r in &self.filters {
            if r.memories > 0 {
                let noun = if r.memories == 1 { "memory" } else { "memories" };
                writeln!(f, "Tag `{}` matches {} {noun}, none ranked for this query.", r.tag, r.memories)?;
                continue;
            }
            write!(f, "Tag `{}` matches no memories.", r.tag)?;
            if !r.similar.is_empty() {
                let similar: Vec<String> = r.similar.iter().map(|t| format!("`{}` ({})", t.tag, t.count)).collect();
                write!(f, " Similar tags: {}.", similar.join(", "))?;
            }
            writeln!(f)?;
        }
        match self.unfiltered {
            0 => write!(f, "Without the tag filter: no results either."),
            1 => write!(f, "Without the tag filter: 1 result."),
            n => write!(f, "Without the tag filter: {n} results."),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Superseded {
    pub mnemonic: String,
    pub id: String,
    pub successor: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Got {
    pub key: String,
    pub memory: Option<Memory>,
    /// Title of the retired memory `key` named, when forwarded to its successor.
    pub forwarded_from: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ListOptions<'a> {
    pub tag: Option<&'a str>,
    /// Cursor: the last title of the previous page.
    pub after: Option<&'a str>,
    pub limit: usize,
    pub include_retired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Headline {
    pub id: String,
    pub mnemonic: String,
    pub tags: Vec<String>,
    pub updated_at: Timestamp,
    pub chars: usize,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize)]
pub struct TagGroup {
    pub tag: String,
    pub memories: usize,
    pub subtags: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ListPage {
    pub groups: Vec<TagGroup>,
    pub items: Vec<Headline>,
    /// Memories matching the filter, across all pages.
    pub total: usize,
    /// Index of the first item within the filter.
    pub start: usize,
    pub untagged: usize,
    pub next: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagCount {
    pub tag: String,
    pub count: i64,
}

/// A tag not yet in use and the existing tags it likely duplicates.
#[derive(Debug, Clone, Serialize)]
pub struct NearTag {
    pub tag: String,
    pub similar: Vec<TagCount>,
}

#[derive(Debug, Clone)]
pub struct MemorizeResult {
    /// Short id of the memory written.
    pub id: String,
    pub merged_with: Option<String>,
    /// The mnemonic named a retired memory, which is now active again.
    pub restored: bool,
    pub neighbors: Vec<MemorizeNeighbor>,
    /// Titles of the tag roots this memory is linked `derived_from`.
    pub roots: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct MemorizeNeighbor {
    pub mnemonic: String,
    pub distance: f64,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EditResult {
    pub old_mnemonic: String,
    pub new_mnemonic: String,
    pub tags: Vec<String>,
    pub mnemonics: Vec<String>,
    pub re_embedded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeCandidate {
    pub mnemonic: String,
    pub content: String,
    pub tags: Vec<String>,
    pub distance: f64,
    pub recall_count: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_datetime_roundtrip_and_wire_format() {
        let ts = parse_sqlite_datetime("2026-03-04 05:06:07");
        assert_eq!(format_sqlite_datetime(ts), "2026-03-04 05:06:07");
        assert_eq!(serde_json::to_string(&ts).unwrap(), "\"2026-03-04T05:06:07Z\"");
        assert_eq!(parse_sqlite_datetime("garbage"), Timestamp::UNIX_EPOCH);
    }

    #[test]
    fn test_memorize_and_recall() -> Result<()> {
        let store = MemoryStore::in_memory()?;

        // 384-dim fake embeddings
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.01).collect();
        let query: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.005).collect();

        store.memorize("test::fact1", "Rust is a systems language", &[], &emb1)?;
        store.memorize(
            "test::fact2",
            "SQLite is an embedded database",
            &["db".into()],
            &emb2,
        )?;

        let results = store.recall(&query, 5, None, None, None)?;
        assert_eq!(results.len(), 2);

        // Both should be returned, closest first
        assert!(results[0].distance <= results[1].distance);

        // Pre-update snapshot: count=0, never recalled
        assert_eq!(results[0].recall_count, 0);
        assert_eq!(results[1].recall_count, 0);
        assert!(results[0].last_recalled_at.is_none());
        assert!(results[1].last_recalled_at.is_none());

        Ok(())
    }

    #[test]
    fn test_upsert() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![0.2; 384];

        store.memorize("key", "original content", &[], &emb)?;
        store.memorize("key", "updated content", &[], &emb2)?;

        let results = store.recall(&emb2, 5, None, None, None)?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "updated content");

        Ok(())
    }

    #[test]
    fn test_recall_tracking() -> Result<()> {
        let store = MemoryStore::in_memory()?;

        let emb: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        store.memorize("tracked::fact", "some content", &[], &emb)?;

        // First recall — returned snapshot has count=0 (pre-update value)
        let results = store.recall(&emb, 5, None, None, None)?;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].recall_count, 0);
        assert!(results[0].last_recalled_at.is_none());

        // Second recall — DB was updated by the first recall, so now count=1
        let results = store.recall(&emb, 5, None, None, None)?;
        assert_eq!(results[0].recall_count, 1);
        assert!(results[0].last_recalled_at.is_some());

        // Third recall — count should be 2
        let results = store.recall(&emb, 5, None, None, None)?;
        assert_eq!(results[0].recall_count, 2);
        assert!(results[0].last_recalled_at.is_some());

        Ok(())
    }

    #[test]
    fn test_create_link() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        // Use a very different embedding so auto-link doesn't fire
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize("alpha", "first memory", &[], &emb1)?;
        store.memorize("beta", "second memory", &[], &emb2)?;

        store.link("alpha", "beta", "related")?;

        let links = store.get_links("alpha")?;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].source_mnemonic, "alpha");
        assert_eq!(links[0].target_mnemonic, "beta");
        assert_eq!(links[0].link_type, "related");

        // Link is also visible from beta's perspective
        let links_beta = store.get_links("beta")?;
        assert_eq!(links_beta.len(), 1);

        Ok(())
    }

    #[test]
    fn test_auto_link_similar_memories() -> Result<()> {
        let store = MemoryStore::in_memory()?;

        // Embeddings in the auto-link zone (distance between 0.15 and 0.3)
        // offset 0.01 → L2 distance ≈ sqrt(384 * 0.01²) ≈ 0.196
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.01).collect();

        store.memorize("similar::a", "topic A", &[], &emb1)?;
        store.memorize("similar::b", "topic B", &[], &emb2)?;

        let links = store.get_links("similar::b")?;
        assert!(
            !links.is_empty(),
            "auto-link should create a link between similar memories"
        );
        assert_eq!(links[0].link_type, "related");

        Ok(())
    }

    #[test]
    fn test_get_links() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];
        let emb3: Vec<f32> = vec![0.9; 384];

        store.memorize("x", "mem x", &[], &emb1)?;
        store.memorize("y", "mem y", &[], &emb2)?;
        store.memorize("z", "mem z", &[], &emb3)?;

        store.link("x", "y", "supersedes")?;
        store.link("z", "x", "derived_from")?;

        let links = store.get_links("x")?;
        assert_eq!(links.len(), 2);

        Ok(())
    }

    #[test]
    fn test_unlink() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize("a", "mem a", &[], &emb1)?;
        store.memorize("b", "mem b", &[], &emb2)?;

        store.link("a", "b", "related")?;
        assert_eq!(store.get_links("a")?.len(), 1);

        store.unlink("a", "b", "related")?;
        assert_eq!(store.get_links("a")?.len(), 0);

        Ok(())
    }

    #[test]
    fn test_links_survive_upsert() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize("p", "original", &[], &emb1)?;
        store.memorize("q", "other", &[], &emb2)?;
        store.link("p", "q", "related")?;

        // Upsert p with new content
        store.memorize("p", "updated", &[], &emb1)?;

        let links = store.get_links("p")?;
        assert!(
            links.iter().any(|l| l.target_mnemonic == "q"),
            "link should survive upsert"
        );

        Ok(())
    }

    #[test]
    fn test_link_idempotent() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize("m1", "first", &[], &emb1)?;
        store.memorize("m2", "second", &[], &emb2)?;

        store.link("m1", "m2", "related")?;
        store.link("m1", "m2", "related")?; // should not error

        let links = store.get_links("m1")?;
        assert_eq!(links.len(), 1);

        Ok(())
    }

    #[test]
    fn test_link_missing_mnemonic() {
        let store = MemoryStore::in_memory().unwrap();
        let emb: Vec<f32> = vec![0.1; 384];
        store.memorize("exists", "content", &[], &emb).unwrap();

        let result = store.link("exists", "does_not_exist", "related");
        assert!(result.is_err());

        let result = store.link("does_not_exist", "exists", "related");
        assert!(result.is_err());
    }

    #[test]
    fn test_recall_includes_links() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize("r1", "recall target", &[], &emb1)?;
        store.memorize("r2", "other memory", &[], &emb2)?;
        store.link("r1", "r2", "supersedes")?;

        let results = store.recall(&emb1, 5, None, None, None)?;
        let r1 = results.iter().find(|m| m.mnemonic == "r1").unwrap();
        assert!(!r1.links.is_empty(), "recalled memory should include links");

        Ok(())
    }

    #[test]
    fn test_score_field_populated() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        store.memorize("scored", "content", &[], &emb)?;

        let results = store.recall(&emb, 5, None, None, None)?;
        assert_eq!(results.len(), 1);
        assert!(results[0].score > 0.0, "score should be positive for close match");
        Ok(())
    }

    #[test]
    fn test_frequency_boosts_score() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.01).collect();

        store.memorize("freq::a", "frequently recalled", &[], &emb1)?;
        store.memorize("freq::b", "rarely recalled", &[], &emb2)?;

        // Recall several times to boost freq::a's recall_count
        for _ in 0..5 {
            store.recall(&emb1, 1, None, None, None)?;
        }

        // Query equidistant — freq::a should score higher due to frequency
        let mid: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.005).collect();
        let results = store.recall(&mid, 2, None, None, None)?;
        assert_eq!(results.len(), 2);

        let a = results.iter().find(|m| m.mnemonic == "freq::a").unwrap();
        let b = results.iter().find(|m| m.mnemonic == "freq::b").unwrap();
        assert!(a.score > b.score, "higher recall_count should boost score");
        Ok(())
    }

    #[test]
    fn test_recency_boosts_score() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.01).collect();

        store.memorize("recent::a", "recently recalled", &[], &emb1)?;
        store.memorize("recent::b", "never recalled", &[], &emb2)?;

        // Recall a once to give it a recent last_recalled_at
        store.recall(&emb1, 1, None, None, None)?;

        // Query equidistant
        let mid: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.005).collect();
        let results = store.recall(&mid, 2, None, None, None)?;
        let a = results.iter().find(|m| m.mnemonic == "recent::a").unwrap();
        let b = results.iter().find(|m| m.mnemonic == "recent::b").unwrap();
        // a has recency + frequency boost, b has neither
        assert!(a.score > b.score, "recently recalled memory should score higher");
        Ok(())
    }

    #[test]
    fn test_link_boost_score() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        // a and c equidistant from query, b nearby; a is linked to b
        let base: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb_a: Vec<f32> = base.iter().map(|x| x - 0.01).collect();
        let emb_b: Vec<f32> = base.clone();
        let emb_c: Vec<f32> = base.iter().map(|x| x + 0.01).collect();

        store.memorize("linked::a", "content a", &[], &emb_a)?;
        store.memorize("linked::b", "content b", &[], &emb_b)?;
        store.memorize("linked::c", "content c", &[], &emb_c)?;

        // Link a and b — both are candidates, so a gets link_boost from b's similarity
        store.link("linked::a", "linked::b", "related")?;

        let results = store.recall(&base, 3, None, None, None)?;
        let a = results.iter().find(|m| m.mnemonic == "linked::a").unwrap();
        let c = results.iter().find(|m| m.mnemonic == "linked::c").unwrap();
        // a and c have symmetric distances from query, but a has link boost
        assert!(a.score > c.score, "linked memory should score higher than equidistant unlinked");
        Ok(())
    }

    #[test]
    fn test_auto_merge_very_close_embeddings() -> Result<()> {
        let store = MemoryStore::in_memory()?;

        // Two embeddings within AUTO_MERGE_THRESHOLD (0.15)
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.0001).collect();

        store.memorize("merge::old", "old content", &["tag_a".into()], &emb1)?;
        store.memorize("merge::new", "new content", &["tag_b".into()], &emb2)?;

        // Old should be merged into new
        let results = store.recall(&emb1, 10, None, None, None)?;
        let mnemonics: Vec<&str> = results.iter().map(|m| m.mnemonic.as_str()).collect();
        assert!(
            !mnemonics.contains(&"merge::old"),
            "old memory should be deleted after auto-merge"
        );
        let new = results.iter().find(|m| m.mnemonic == "merge::new").unwrap();
        assert!(
            new.content.contains("new content") && new.content.contains("old content"),
            "merged memory should contain both contents"
        );
        // Tags should be unioned
        assert!(new.tags.contains(&"tag_a".to_string()));
        assert!(new.tags.contains(&"tag_b".to_string()));

        Ok(())
    }

    #[test]
    fn test_rate_useful() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        store.memorize("rated", "some content", &[], &emb)?;

        store.rate("rated", true)?;
        store.rate("rated", true)?;
        store.rate("rated", false)?;

        let mem = store.get_memory_by_mnemonic("rated")?.unwrap();
        assert_eq!(mem.useful_count, 2);
        assert_eq!(mem.not_useful_count, 1);
        Ok(())
    }

    #[test]
    fn test_rate_missing_mnemonic() {
        let store = MemoryStore::in_memory().unwrap();
        let result = store.rate("nonexistent", true);
        assert!(result.is_err());
    }

    #[test]
    fn test_rating_affects_score() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.01).collect();

        store.memorize("good", "well-rated memory", &[], &emb1)?;
        store.memorize("bad", "poorly-rated memory", &[], &emb2)?;

        // Rate good up, bad down
        for _ in 0..5 {
            store.rate("good", true)?;
            store.rate("bad", false)?;
        }

        let mid: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.005).collect();
        let results = store.recall(&mid, 2, None, None, None)?;
        let good = results.iter().find(|m| m.mnemonic == "good").unwrap();
        let bad = results.iter().find(|m| m.mnemonic == "bad").unwrap();
        assert!(good.score > bad.score, "well-rated memory should score higher");
        Ok(())
    }

    #[test]
    fn test_manual_merge_preserves_content_and_links() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];
        let emb3: Vec<f32> = vec![0.9; 384];

        store.memorize("keep", "keep content", &["a".into()], &emb1)?;
        store.memorize("discard", "discard content", &["b".into()], &emb2)?;
        store.memorize("other", "other content", &[], &emb3)?;

        // Link discard to other
        store.link("discard", "other", "related")?;

        store.merge("keep", "discard", &emb1)?;

        // Discard should be gone
        let results = store.recall(&emb2, 10, None, None, None)?;
        assert!(
            !results.iter().any(|m| m.mnemonic == "discard"),
            "discard memory should be deleted"
        );

        // Keep should have merged content
        let results = store.recall(&emb1, 10, None, None, None)?;
        let kept = results.iter().find(|m| m.mnemonic == "keep").unwrap();
        assert!(kept.content.contains("keep content"));
        assert!(kept.content.contains("discard content"));
        assert!(kept.tags.contains(&"a".to_string()));
        assert!(kept.tags.contains(&"b".to_string()));

        // Link from discard should have transferred to keep
        let links = store.get_links("keep")?;
        assert!(
            links.iter().any(|l| l.target_mnemonic == "other" || l.source_mnemonic == "other"),
            "links should transfer from discard to keep"
        );

        Ok(())
    }

    // --- Multiple mnemonics tests ---

    #[test]
    fn test_add_and_remove_mnemonic() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        let alias_emb: Vec<f32> = vec![0.2; 384];

        store.memorize("primary", "some content", &[], &emb)?;
        store.add_mnemonic("primary", "alias1", &alias_emb)?;

        // Memory should now have 2 mnemonics
        let mem = store.get_memory_by_mnemonic("primary")?.unwrap();
        assert_eq!(mem.mnemonics.len(), 2);
        assert!(mem.mnemonics.contains(&"primary".to_string()));
        assert!(mem.mnemonics.contains(&"alias1".to_string()));

        // Remove alias
        store.remove_mnemonic("primary", "alias1")?;
        let mem = store.get_memory_by_mnemonic("primary")?.unwrap();
        assert_eq!(mem.mnemonics.len(), 1);
        assert!(mem.mnemonics.contains(&"primary".to_string()));

        Ok(())
    }

    #[test]
    fn test_cannot_remove_last_mnemonic() {
        let store = MemoryStore::in_memory().unwrap();
        let emb: Vec<f32> = vec![0.1; 384];
        store.memorize("only", "content", &[], &emb).unwrap();

        let result = store.remove_mnemonic("only", "only");
        assert!(result.is_err(), "should not be able to remove last mnemonic");
    }

    #[test]
    fn test_recall_finds_memory_by_alias() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        let alias_emb: Vec<f32> = vec![-0.3; 384];

        store.memorize("original-name", "some content", &[], &emb)?;
        store.add_mnemonic("original-name", "alias-name", &alias_emb)?;

        // Recall by alias embedding should find the memory
        let results = store.recall(&alias_emb, 5, None, None, None)?;
        assert!(!results.is_empty());
        assert_eq!(results[0].mnemonic, "original-name");
        // Should have both mnemonics
        assert!(results[0].mnemonics.len() >= 2);

        Ok(())
    }

    #[test]
    fn test_recall_dedup_by_memory() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        // Create a memory with 3 similar mnemonics
        let emb1: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let emb2: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.001).collect();
        let emb3: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 - 0.001).collect();

        store.memorize("multi-mn", "content", &[], &emb1)?;
        store.add_mnemonic("multi-mn", "alias-a", &emb2)?;
        store.add_mnemonic("multi-mn", "alias-b", &emb3)?;

        // Recall should return only 1 result (deduped by memory_id)
        let query: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let results = store.recall(&query, 5, None, None, None)?;
        let count = results.iter().filter(|m| m.mnemonic == "multi-mn").count();
        assert_eq!(count, 1, "same memory should appear only once in results");

        Ok(())
    }

    #[test]
    fn test_auto_merge_ignores_same_memory_mnemonics() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        // Create a memory, then add a very close alias
        let emb: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0).collect();
        let close_emb: Vec<f32> = (0..384).map(|i| (i as f32) / 384.0 + 0.00001).collect();

        store.memorize("base-memory", "content", &[], &emb)?;
        // Adding a close alias should NOT trigger auto-merge on the same memory
        store.add_mnemonic("base-memory", "close-alias", &close_emb)?;

        // Memory should still exist with both mnemonics
        let mem = store.get_memory_by_mnemonic("base-memory")?.unwrap();
        assert_eq!(mem.mnemonics.len(), 2);
        assert!(mem.content == "content", "content should not be merged with itself");

        Ok(())
    }

    #[test]
    fn test_merge_transfers_mnemonics() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];
        let alias_emb: Vec<f32> = vec![0.3; 384];

        store.memorize("keeper", "keep content", &[], &emb1)?;
        store.memorize("goner", "gone content", &[], &emb2)?;
        store.add_mnemonic("goner", "goner-alias", &alias_emb)?;

        store.merge("keeper", "goner", &emb1)?;

        // keeper should now have goner's mnemonics
        let mem = store.get_memory_by_mnemonic("keeper")?.unwrap();
        assert!(mem.mnemonics.contains(&"goner".to_string()) || mem.mnemonics.contains(&"goner-alias".to_string()),
            "merged memory should inherit mnemonics from discard");

        Ok(())
    }

    #[test]
    fn test_delete_cleans_up_mnemonic_vectors() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        let alias_emb: Vec<f32> = vec![0.2; 384];

        store.memorize("deleteme", "content", &[], &emb)?;
        store.add_mnemonic("deleteme", "deleteme-alias", &alias_emb)?;

        // Count mnemonic_vectors before delete
        let before: i64 = store.conn().query_row(
            "SELECT COUNT(*) FROM mnemonic_vectors", [], |row| row.get(0),
        )?;
        assert!(before >= 2);

        store.delete_memory("deleteme")?;

        // All mnemonic_vectors should be cleaned up
        let after: i64 = store.conn().query_row(
            "SELECT COUNT(*) FROM mnemonic_vectors", [], |row| row.get(0),
        )?;
        assert_eq!(after, 0, "mnemonic_vectors should be cleaned up after delete");

        Ok(())
    }

    #[test]
    fn test_migration_idempotent() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        store.memorize("idempotent", "content", &[], &emb)?;

        // Run migrate again — should not error
        store.migrate()?;
        store.migrate()?;

        // Data should still be intact
        let mem = store.get_memory_by_mnemonic("idempotent")?.unwrap();
        assert_eq!(mem.content, "content");
        assert!(!mem.mnemonics.is_empty());

        Ok(())
    }

    #[test]
    fn test_edit_memory_add_remove_mnemonics() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        let alias1_emb: Vec<f32> = vec![0.2; 384];
        let alias2_emb: Vec<f32> = vec![0.3; 384];

        store.memorize("editable", "content", &["tag".into()], &emb)?;

        let result = store.edit_memory(
            "editable",
            None,      // no rename
            &[],       // no add tags
            &[],       // no remove tags
            None,      // no re-embed
            &["alias1".into(), "alias2".into()],
            &[],
            &[alias1_emb.clone(), alias2_emb.clone()],
        )?;

        assert_eq!(result.mnemonics.len(), 3); // editable, alias1, alias2
        assert!(result.mnemonics.contains(&"alias1".to_string()));
        assert!(result.mnemonics.contains(&"alias2".to_string()));

        // Now remove one
        let result = store.edit_memory(
            "editable",
            None, &[], &[], None,
            &[],
            &["alias1".into()],
            &[],
        )?;

        assert_eq!(result.mnemonics.len(), 2);
        assert!(!result.mnemonics.contains(&"alias1".to_string()));
        assert!(result.mnemonics.contains(&"alias2".to_string()));

        Ok(())
    }

    #[test]
    fn test_memorize_populates_mnemonics() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        store.memorize("single", "content", &[], &emb)?;

        // get_memory_by_mnemonic should populate mnemonics
        let mem = store.get_memory_by_mnemonic("single")?.unwrap();
        assert_eq!(mem.mnemonics, vec!["single"]);

        // recall should also populate mnemonics
        let results = store.recall(&emb, 5, None, None, None)?;
        assert_eq!(results[0].mnemonics, vec!["single"]);

        Ok(())
    }

    #[test]
    fn test_list_all_summaries_has_mnemonics() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        let alias_emb: Vec<f32> = vec![0.2; 384];

        store.memorize("summary-test", "content", &[], &emb)?;
        store.add_mnemonic("summary-test", "summary-alias", &alias_emb)?;

        let summaries = store.list_all_summaries()?;
        let s = summaries.iter().find(|s| s.mnemonic == "summary-test").unwrap();
        assert_eq!(s.mnemonics.len(), 2);

        Ok(())
    }

    /// Unit vector along axis `i`: distinct axes are far apart (distance √2).
    fn axis(i: usize) -> Vec<f32> {
        let mut v = vec![0.0; 384];
        v[i] = 1.0;
        v
    }

    #[test]
    fn short_ids_are_assigned_and_resolve() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let r = store.memorize("alpha", "a", &[], &axis(0))?;
        assert!(r.id.len() >= 6);
        let by_id = store.get_memory_by_mnemonic(&format!("#{}", r.id))?.unwrap();
        assert_eq!(by_id.mnemonic, "alpha");
        assert_eq!(store.get_memory_by_mnemonic(&r.id)?.unwrap().id, r.id);
        Ok(())
    }

    #[test]
    fn migration_backfills_short_ids() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("old row", "x", &[], &axis(0))?;
        store.conn().execute_batch("DROP INDEX idx_memories_sid; UPDATE memories SET sid = NULL;")?;
        store.migrate()?;
        let m = store.get_memory_by_mnemonic("old row")?.unwrap();
        assert_eq!(m.id.len(), 6);
        assert_eq!(m.status, Status::Active);
        Ok(())
    }

    #[test]
    fn retire_hides_from_recall_and_leaves_a_stub() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("old fact", "wrong", &[], &axis(0))?;
        store.memorize("new fact", "right", &[], &axis(1))?;
        store.memorize("orphan", "nobody replaced me", &[], &axis(2))?;
        // Close to "old fact", so it outranks "new fact" for that query.
        let mut near = axis(0);
        near[0] = 0.97;
        near[3] = 0.2425;
        store.memorize("near", "neighbour", &[], &near)?;
        store.retire("old fact", Some("new fact"))?;
        store.retire("orphan", None)?;

        let opts = RecallOptions { limit: 1, ..Default::default() };
        let r = store.recall_with(&axis(0), &opts)?;
        assert!(r.memories.iter().all(|m| m.mnemonic != "old fact"));
        assert_eq!(r.superseded.len(), 1);
        assert_eq!(r.superseded[0].successor, "new fact");

        let r = store.recall_with(&axis(2), &opts)?;
        assert!(r.memories.iter().all(|m| m.mnemonic != "orphan"));
        assert!(r.superseded.is_empty(), "no stub without a successor");

        let opts = RecallOptions { limit: 1, include_retired: true, ..Default::default() };
        let r = store.recall_with(&axis(0), &opts)?;
        assert_eq!(r.memories[0].mnemonic, "old fact");
        assert_eq!(r.memories[0].status, Status::Retired);
        assert_eq!(r.memories[0].superseded_by.as_deref(), Some("new fact"));
        Ok(())
    }

    #[test]
    fn get_forwards_retired_to_successor() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("v1", "one", &[], &axis(0))?;
        store.memorize("v2", "two", &[], &axis(1))?;
        store.memorize("v3", "three", &[], &axis(2))?;
        store.retire("v1", Some("v2"))?;
        store.retire("v2", Some("v3"))?;

        let got = store.get(&["v1".into()], false)?;
        assert_eq!(got[0].memory.as_ref().unwrap().mnemonic, "v3");
        assert_eq!(got[0].forwarded_from.as_deref(), Some("v1"));

        let got = store.get(&["v1".into()], true)?;
        assert_eq!(got[0].memory.as_ref().unwrap().mnemonic, "v1");
        assert!(store.get(&["missing".into()], false)?[0].memory.is_none());
        Ok(())
    }

    #[test]
    fn merge_retires_discard_and_keeps_supersedes_link() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("keep", "k", &[], &axis(0))?;
        store.memorize("discard", "d", &[], &axis(1))?;
        store.merge("keep", "discard", &axis(0))?;

        let discard = store.get(&["discard".into()], true)?.remove(0).memory.unwrap();
        assert_eq!(discard.status, Status::Retired);
        assert_eq!(discard.content, "d", "retired memory keeps its own content");
        assert!(discard.links.iter().any(|l| l.link_type == "supersedes" && l.source_mnemonic == "keep"));
        // The discard's title is now an alias of keep, so lookups reach keep.
        assert_eq!(store.get(&["discard".into()], false)?[0].memory.as_ref().unwrap().mnemonic, "keep");

        // Restore takes the title mnemonic back.
        store.restore(&discard.id, &axis(1))?;
        let restored = store.get_memory_by_mnemonic("discard")?.unwrap();
        assert_eq!(restored.status, Status::Active);
        assert!(restored.mnemonics.contains(&"discard".to_string()));
        Ok(())
    }

    #[test]
    fn memorize_on_retired_restores_it() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("note", "first", &[], &axis(0))?;
        store.retire("note", None)?;
        let r = store.memorize("note", "second", &[], &axis(0))?;
        assert!(r.restored);
        let m = store.get_memory_by_mnemonic("note")?.unwrap();
        assert_eq!((m.status, m.content.as_str()), (Status::Active, "second"));
        Ok(())
    }

    #[test]
    fn apply_is_all_or_nothing() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("a", "a", &[], &axis(0))?;
        let err = store.apply(&[
            Op::Append { target: "a".into(), text: "more".into() },
            Op::Retire { target: "missing".into(), superseded_by: None },
        ]);
        assert!(err.is_err());
        assert_eq!(store.get_memory_by_mnemonic("a")?.unwrap().content, "a");
        Ok(())
    }

    #[test]
    fn gc_purges_only_unreferenced_retired() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("orphan", "x", &[], &axis(0))?;
        store.memorize("old", "x", &[], &axis(1))?;
        store.memorize("new", "x", &[], &axis(2))?;
        store.retire("orphan", None)?;
        store.retire("old", Some("new"))?;
        let purged = store.gc(0)?;
        assert_eq!(purged, vec!["orphan".to_string()]);
        assert!(store.get_memory_by_mnemonic("orphan")?.is_none());
        assert!(store.get_memory_by_mnemonic("old")?.is_some());
        Ok(())
    }

    #[test]
    fn list_groups_then_pages() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let tags = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        store.memorize("r1", "x", &tags(&["research/a"]), &axis(0))?;
        store.memorize("r2", "xx", &tags(&["research/a", "research/b"]), &axis(1))?;
        store.memorize("r3", "x", &tags(&["research"]), &axis(2))?;
        store.memorize("p1", "x", &tags(&["project:trivia"]), &axis(3))?;
        store.memorize("loose", "x", &[], &axis(4))?;
        store.memorize("gone", "x", &tags(&["research/a"]), &axis(5))?;
        store.retire("gone", None)?;
        let all = |_: &[String]| true;

        let top = store.list(&ListOptions { limit: 10, ..Default::default() }, &all)?;
        assert!(top.items.is_empty());
        assert_eq!(top.untagged, 1);
        let research = top.groups.iter().find(|g| g.tag == "research").unwrap();
        assert_eq!((research.memories, research.subtags), (3, 2));
        assert!(top.groups.iter().any(|g| g.tag == "project"));

        let page = store.list(&ListOptions { tag: Some("research"), limit: 2, ..Default::default() }, &all)?;
        assert_eq!(page.total, 3);
        assert_eq!(page.items.iter().map(|h| h.mnemonic.as_str()).collect::<Vec<_>>(), ["r1", "r2"]);
        assert_eq!(page.groups.iter().map(|g| g.tag.as_str()).collect::<Vec<_>>(), ["research/a", "research/b"]);
        let next = page.next.clone().unwrap();
        let page2 = store.list(&ListOptions { tag: Some("research"), limit: 2, after: Some(&next), ..Default::default() }, &all)?;
        assert_eq!(page2.items.iter().map(|h| h.mnemonic.as_str()).collect::<Vec<_>>(), ["r3"]);
        assert!(page2.next.is_none());

        // `research` must not match `researchers`.
        store.memorize("other", "x", &tags(&["researchers"]), &axis(6))?;
        let page = store.list(&ListOptions { tag: Some("research"), limit: 10, ..Default::default() }, &all)?;
        assert_eq!(page.total, 3);

        let everything = store.list(&ListOptions { tag: Some("*"), limit: 100, ..Default::default() }, &all)?;
        assert_eq!(everything.total, 6);
        let with_retired = store.list(&ListOptions { tag: Some("*"), limit: 100, include_retired: true, ..Default::default() }, &all)?;
        assert_eq!(with_retired.total, 7);
        Ok(())
    }

    #[test]
    fn tag_filter_matches_tags_below_it() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("inputs", "a", &["spelunk/x/inputs".into()], &axis(0))?;
        store.memorize("project", "b", &["proj:x".into()], &axis(1))?;
        store.memorize("sibling", "c", &["spelunk/xy".into()], &axis(2))?;

        let titles = |tags: &[String], exclude: Option<&[String]>| -> Result<Vec<String>> {
            let opts = RecallOptions { limit: 10, tags: Some(tags), exclude_tags: exclude, ..Default::default() };
            let mut t: Vec<String> = store.rank(&axis(0), &opts)?.memories.into_iter().map(|m| m.mnemonic).collect();
            t.sort();
            Ok(t)
        };
        assert_eq!(titles(&["spelunk/x".into()], None)?, ["inputs"]);
        assert_eq!(titles(&["spelunk".into()], None)?, ["inputs", "sibling"]);
        assert_eq!(titles(&["proj".into()], None)?, ["project"]);
        assert_eq!(titles(&["spelunk".into()], Some(&["spelunk/x".into()]))?, ["sibling"]);
        Ok(())
    }

    #[test]
    fn near_duplicate_tags_flags_typos_case_and_bare_segments() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("one", "a", &["project:frobnicator".into()], &axis(0))?;
        store.memorize("two", "b", &["spelunk/x/inputs".into()], &axis(1))?;
        store.memorize("three", "c", &["rust".into()], &axis(2))?;

        let near = |t: &str| -> Result<Vec<String>> {
            Ok(store
                .near_duplicate_tags(&[t.into()])?
                .into_iter()
                .flat_map(|n| n.similar.into_iter().map(|tc| tc.tag))
                .collect())
        };
        assert_eq!(near("projct:frobnicator")?, ["project:frobnicator"]);
        assert_eq!(near("Project:Frobnicator")?, ["project:frobnicator"]);
        assert_eq!(near("frobnicator")?, ["project:frobnicator"]);
        assert_eq!(near("lang:rust")?, ["rust"]);
        assert!(near("spelunk/x/outputs")?.is_empty(), "a sibling is not a duplicate");
        assert!(near("project:frobnicator")?.is_empty(), "a tag in use is not new");
        assert_eq!(near("Rust")?, ["rust"]);
        assert!(near("rest")?.is_empty(), "tags under 5 characters must match but for case");
        Ok(())
    }

    #[test]
    fn explain_empty_reports_reach_similar_tags_and_unfiltered_count() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.memorize("one", "a", &["frobnicator".into()], &axis(0))?;
        store.memorize("two", "b", &["frobnicator".into()], &axis(1))?;
        store.memorize("three", "c", &["spelunk/frobnicator-inputs".into()], &axis(2))?;
        store.memorize("four", "d", &["unrelated".into()], &axis(3))?;

        let tags = ["project:frobnicator".to_string(), "unrelated".to_string()];
        let opts = RecallOptions { limit: 5, tags: Some(&tags), ..Default::default() };
        let why = store.explain_empty(&axis(0), &opts, f64::MIN, &|_| true)?;
        assert_eq!(why.filters[0].memories, 0);
        let similar: Vec<&str> = why.filters[0].similar.iter().map(|t| t.tag.as_str()).collect();
        assert_eq!(similar, ["frobnicator", "spelunk/frobnicator-inputs"]);
        assert_eq!(why.filters[1].memories, 1);
        assert!(why.filters[1].similar.is_empty());
        assert_eq!(why.unfiltered, 4);

        let shown = why.to_string();
        assert!(shown.contains("Tag `project:frobnicator` matches no memories. Similar tags: `frobnicator` (2)"), "{shown}");
        assert!(shown.contains("Tag `unrelated` matches 1 memory"), "{shown}");
        assert!(shown.ends_with("Without the tag filter: 4 results."), "{shown}");

        // A misspelt tag finds its neighbour; unreadable memories count nowhere.
        let hide = |t: &[String]| !t.contains(&"spelunk/frobnicator-inputs".to_string());
        let tags = ["project:frobnicatr".to_string()];
        let opts = RecallOptions { limit: 5, tags: Some(&tags), ..Default::default() };
        let why = store.explain_empty(&axis(0), &opts, f64::MIN, &hide)?;
        let similar: Vec<&str> = why.filters[0].similar.iter().map(|t| t.tag.as_str()).collect();
        assert_eq!(similar, ["frobnicator"]);
        assert_eq!(why.unfiltered, 3);

        // Explaining does not count as recalling.
        assert!(store.get(&["one".into()], false)?[0].memory.as_ref().unwrap().recall_count == 0);
        Ok(())
    }
}
