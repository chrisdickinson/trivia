//! The single write path: every change to memories, mnemonics and links is an
//! [`Op`], and [`MemoryStore::apply`] runs a list of them in one transaction.

use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;
use zerocopy::IntoBytes;

use crate::store::{
    AUTO_LINK_MAX_NEIGHBORS, AUTO_LINK_THRESHOLD, AUTO_MERGE_THRESHOLD, MemorizeNeighbor,
    MemorizeResult, MemoryStore, tag_within,
};

/// One write. Targets name a memory by title, alias or short id.
#[derive(Debug, Clone)]
pub enum Op {
    /// Create, or replace the content and tags of, the memory owning `mnemonic`.
    /// With `auto_merge`, a near-duplicate neighbour is merged into it and nearby
    /// memories are reported; without, they are only linked.
    Memorize {
        mnemonic: String,
        content: String,
        tags: Vec<String>,
        embedding: Vec<f32>,
        auto_merge: bool,
    },
    /// Insert a memory under `uuid` with no merging or neighbour links, as
    /// import does. `title` must be free; `embedding` is of it.
    Create { uuid: String, title: String, content: String, tags: Vec<String>, embedding: Vec<f32> },
    SetContent { target: String, content: String },
    Append { target: String, text: String },
    SetTags { target: String, tags: Vec<String> },
    Tags { target: String, add: Vec<String>, remove: Vec<String> },
    /// Change the title; `embedding` is of `new_title`.
    Rename { target: String, new_title: String, embedding: Vec<f32> },
    AddAlias { target: String, text: String, embedding: Vec<f32> },
    RemoveAlias { target: String, text: String },
    /// `created_at` (SQLite TEXT) defaults to now; an existing link keeps its own.
    Link { source: String, target: String, link_type: String, created_at: Option<String> },
    Unlink { source: String, target: String, link_type: String },
    /// `keep` absorbs `discard`'s content, tags, aliases and links; `discard` is
    /// retired as superseded by `keep`. `embedding` is of `keep`'s title.
    Merge { keep: String, discard: String, embedding: Vec<f32> },
    /// Hide from recall and list. Links and aliases stay.
    Retire { target: String, superseded_by: Option<String> },
    /// Undo `Retire`. `embedding` is of the title, in case its mnemonic was
    /// absorbed by a merge.
    Restore { target: String, embedding: Vec<f32> },
    /// Make `target` the root of `tag`, taking it from any previous root, or
    /// with `None` stop it being one. Every active memory carrying the tag, or
    /// a tag below it, is linked `derived_from` the root, now and whenever its
    /// tags are written.
    SetRoot { target: String, tag: Option<String> },
    /// Rename tag `from`, and every tag below it, to `to` on all memories,
    /// retired ones included; a root of `from` (or below) moves with it.
    RenameTag { from: String, to: String },
    /// Record that transcript entries of `session_id` up to `until` are ingested.
    SetWatermark { session_id: String, until: String },
    /// Overwrite recall and rating stats and timestamps.
    SetStats { target: String, stats: Stats },
}

/// A memory's usage stats. Timestamps are SQLite TEXT; `created_at: None`
/// keeps the current value, `updated_at: None` sets now.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub recall_count: i64,
    pub last_recalled_at: Option<String>,
    pub useful_count: i64,
    pub not_useful_count: i64,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Memorized(MemorizeResult),
    /// Memories changed by `RenameTag`.
    Retagged(usize),
    /// Short id of the memory `Create` inserted.
    Created(String),
    Done,
}

impl MemoryStore {
    /// Apply `ops` in order, all or nothing.
    pub fn apply(&self, ops: &[Op]) -> Result<Vec<Outcome>> {
        let tx = self.conn().unchecked_transaction()?;
        let out = apply_in(&tx, ops)?;
        tx.commit()?;
        Ok(out)
    }
}

/// Apply `ops` on a connection that is already inside a transaction.
pub(crate) fn apply_in(conn: &Connection, ops: &[Op]) -> Result<Vec<Outcome>> {
    ops.iter().map(|op| apply_op(conn, op)).collect()
}

fn apply_op(conn: &Connection, op: &Op) -> Result<Outcome> {
    match op {
        Op::Memorize { mnemonic, content, tags, embedding, auto_merge } => {
            memorize(conn, mnemonic, content, tags, embedding, *auto_merge).map(Outcome::Memorized)
        }
        Op::Create { uuid, title, content, tags, embedding } => {
            let id = insert_memory(conn, uuid, title, content, tags)?;
            let mn_id = claim_mnemonic(conn, id, title, false)?;
            set_mnemonic_vector(conn, mn_id, embedding)?;
            set_legacy_vector(conn, id, embedding)?;
            link_roots(conn, id)?;
            let sid = conn.query_row("SELECT sid FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
            Ok(Outcome::Created(sid))
        }
        Op::SetContent { target, content } => {
            let id = resolve(conn, target)?;
            conn.execute(
                "UPDATE memories SET content = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![content, id],
            )?;
            Ok(Outcome::Done)
        }
        Op::Append { target, text } => {
            let id = resolve(conn, target)?;
            conn.execute(
                "UPDATE memories SET content = content || char(10) || char(10) || ?1,
                    updated_at = datetime('now') WHERE id = ?2",
                params![text, id],
            )?;
            Ok(Outcome::Done)
        }
        Op::SetTags { target, tags } => {
            let id = resolve(conn, target)?;
            write_tags(conn, id, tags)?;
            link_roots(conn, id)?;
            Ok(Outcome::Done)
        }
        Op::Tags { target, add, remove } => {
            let id = resolve(conn, target)?;
            let mut tags = read_tags(conn, id)?;
            for t in add {
                if !tags.contains(t) {
                    tags.push(t.clone());
                }
            }
            tags.retain(|t| !remove.contains(t));
            write_tags(conn, id, &tags)?;
            link_roots(conn, id)?;
            Ok(Outcome::Done)
        }
        Op::Rename { target, new_title, embedding } => {
            let id = resolve(conn, target)?;
            rename(conn, id, new_title, embedding)?;
            Ok(Outcome::Done)
        }
        Op::AddAlias { target, text, embedding } => {
            let id = resolve(conn, target)?;
            let mn_id = claim_mnemonic(conn, id, text, false)?;
            set_mnemonic_vector(conn, mn_id, embedding)?;
            Ok(Outcome::Done)
        }
        Op::RemoveAlias { target, text } => {
            let id = resolve(conn, target)?;
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM mnemonics WHERE memory_id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            if count <= 1 {
                return Err(anyhow!("cannot remove the last mnemonic"));
            }
            let mn_id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM mnemonics WHERE memory_id = ?1 AND text = ?2",
                    params![id, text],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(mn_id) = mn_id {
                // vec0 has no FK cascade
                conn.execute("DELETE FROM mnemonic_vectors WHERE mnemonic_id = ?1", params![mn_id])?;
                conn.execute("DELETE FROM mnemonics WHERE id = ?1", params![mn_id])?;
            }
            Ok(Outcome::Done)
        }
        Op::Link { source, target, link_type, created_at } => {
            let s = resolve(conn, source).map_err(|_| anyhow!("source not found: {source}"))?;
            let t = resolve(conn, target).map_err(|_| anyhow!("target not found: {target}"))?;
            conn.execute(
                "INSERT OR IGNORE INTO memory_links (source_id, target_id, link_type, created_at)
                 VALUES (?1, ?2, ?3, COALESCE(?4, datetime('now')))",
                params![s, t, link_type, created_at],
            )?;
            Ok(Outcome::Done)
        }
        Op::Unlink { source, target, link_type } => {
            let s = resolve(conn, source).map_err(|_| anyhow!("source not found: {source}"))?;
            let t = resolve(conn, target).map_err(|_| anyhow!("target not found: {target}"))?;
            conn.execute(
                "DELETE FROM memory_links WHERE source_id = ?1 AND target_id = ?2 AND link_type = ?3",
                params![s, t, link_type],
            )?;
            Ok(Outcome::Done)
        }
        Op::Merge { keep, discard, embedding } => {
            let keep_id = resolve(conn, keep)?;
            let discard_id = resolve(conn, discard)?;
            if keep_id == discard_id {
                return Err(anyhow!("cannot merge a memory into itself"));
            }
            merge(conn, keep_id, discard_id)?;
            let title: String =
                conn.query_row("SELECT title FROM memories WHERE id = ?1", params![keep_id], |r| r.get(0))?;
            let mn_id = claim_mnemonic(conn, keep_id, &title, false)?;
            set_mnemonic_vector(conn, mn_id, embedding)?;
            set_legacy_vector(conn, keep_id, embedding)?;
            Ok(Outcome::Done)
        }
        Op::Retire { target, superseded_by } => {
            let id = resolve(conn, target)?;
            let successor = superseded_by
                .as_deref()
                .map(|s| resolve(conn, s).map_err(|_| anyhow!("successor not found: {s}")))
                .transpose()?;
            if successor == Some(id) {
                return Err(anyhow!("a memory cannot supersede itself"));
            }
            retire(conn, id, successor)?;
            Ok(Outcome::Done)
        }
        Op::Restore { target, embedding } => {
            let id = resolve(conn, target)?;
            conn.execute(
                "UPDATE memories SET status = 'active', retired_at = NULL WHERE id = ?1",
                params![id],
            )?;
            let title: String =
                conn.query_row("SELECT title FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
            // A merge moves the title mnemonic to the survivor; take it back.
            let mn_id = claim_mnemonic(conn, id, &title, true)?;
            set_mnemonic_vector(conn, mn_id, embedding)?;
            Ok(Outcome::Done)
        }
        Op::SetRoot { target, tag } => {
            let id = resolve(conn, target)?;
            if let Some(tag) = tag {
                conn.execute("UPDATE memories SET root_of = NULL WHERE root_of = ?1", params![tag])?;
            }
            conn.execute("UPDATE memories SET root_of = ?1 WHERE id = ?2", params![tag, id])?;
            if tag.is_some() {
                link_to_root(conn, id)?;
            }
            Ok(Outcome::Done)
        }
        Op::RenameTag { from, to } => rename_tag(conn, from, to).map(Outcome::Retagged),
        Op::SetWatermark { session_id, until } => {
            conn.execute(
                "INSERT INTO ingest_watermarks (session_id, until_ts) VALUES (?1, ?2)
                 ON CONFLICT(session_id) DO UPDATE SET until_ts = ?2, updated_at = datetime('now')",
                params![session_id, until],
            )?;
            Ok(Outcome::Done)
        }
        Op::SetStats { target, stats } => {
            let id = resolve(conn, target)?;
            conn.execute(
                "UPDATE memories SET
                    created_at = COALESCE(?1, created_at), updated_at = COALESCE(?2, datetime('now')),
                    recall_count = ?3, last_recalled_at = ?4, useful_count = ?5, not_useful_count = ?6
                 WHERE id = ?7",
                params![
                    stats.created_at, stats.updated_at, stats.recall_count, stats.last_recalled_at,
                    stats.useful_count, stats.not_useful_count, id
                ],
            )?;
            Ok(Outcome::Done)
        }
    }
}

fn rename_tag(conn: &Connection, from: &str, to: &str) -> Result<usize> {
    if from.is_empty() || to.is_empty() {
        return Err(anyhow!("tag names must not be empty"));
    }
    if from == to {
        return Ok(0);
    }
    let moved = |tag: &str| tag_within(tag, from).then(|| format!("{to}{}", &tag[from.len()..]));

    let roots: Vec<(i64, String)> = conn
        .prepare("SELECT id, root_of FROM memories WHERE root_of IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let root_moves: Vec<(i64, String)> =
        roots.iter().filter_map(|(id, tag)| moved(tag).map(|t| (*id, t))).collect();
    for (_, tag) in &root_moves {
        if roots.iter().any(|(other, t)| t == tag && !root_moves.iter().any(|(m, _)| m == other)) {
            return Err(anyhow!("{tag} already has a root; unset one with edit's root_of first"));
        }
    }
    // Clear first so the unique index never sees two roots of one tag mid-update.
    for (id, _) in &root_moves {
        conn.execute("UPDATE memories SET root_of = NULL WHERE id = ?1", params![id])?;
    }
    for (id, tag) in &root_moves {
        conn.execute("UPDATE memories SET root_of = ?1 WHERE id = ?2", params![tag, id])?;
    }

    let rows: Vec<(i64, String, String)> = conn
        .prepare("SELECT id, tags, status FROM memories")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut count = 0;
    for (id, json, status) in rows {
        let tags: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
        if !tags.iter().any(|t| tag_within(t, from)) {
            continue;
        }
        let mut renamed: Vec<String> = Vec::with_capacity(tags.len());
        for t in tags {
            let t = moved(&t).unwrap_or(t);
            if !renamed.contains(&t) {
                renamed.push(t);
            }
        }
        write_tags(conn, id, &renamed)?;
        if status == "active" {
            link_roots(conn, id)?;
        }
        count += 1;
    }
    // A moved root now covers memories that already carried its new tag.
    for (id, _) in &root_moves {
        link_to_root(conn, *id)?;
    }
    Ok(count)
}

/// Link every active memory under root `root`'s tag `derived_from` it.
fn link_to_root(conn: &Connection, root: i64) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO memory_links (source_id, target_id, link_type)
             SELECT DISTINCT m.id, r.id, 'derived_from' FROM memories r, memories m, json_each(m.tags) t
             WHERE r.id = ?1 AND m.id != r.id AND m.status = 'active' AND {UNDER_ROOT}"
        ),
        params![root],
    )?;
    Ok(())
}

/// `t.value` is root `r`'s tag or a tag below it.
const UNDER_ROOT: &str = "(t.value = r.root_of
    OR substr(t.value, 1, length(r.root_of) + 1) IN (r.root_of || '/', r.root_of || ':'))";

/// Link memory `id` `derived_from` the root of each of its tags; returns the
/// roots' titles.
fn link_roots(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let roots: Vec<(i64, String)> = conn
        .prepare(&format!(
            "SELECT DISTINCT r.id, r.title FROM memories m, json_each(m.tags) t, memories r
             WHERE m.id = ?1 AND r.root_of IS NOT NULL AND r.id != m.id AND r.status = 'active'
               AND {UNDER_ROOT}
             ORDER BY r.title"
        ))?
        .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    for (root, _) in &roots {
        conn.execute(
            "INSERT OR IGNORE INTO memory_links (source_id, target_id, link_type) VALUES (?1, ?2, 'derived_from')",
            params![id, root],
        )?;
    }
    Ok(roots.into_iter().map(|(_, title)| title).collect())
}

/// Memory id for a title, alias or short id (with or without a leading `#`).
pub(crate) fn resolve(conn: &Connection, key: &str) -> Result<i64> {
    let by = |sql: &str, k: &str| -> Result<Option<i64>> {
        Ok(conn.query_row(sql, params![k], |r| r.get(0)).optional()?)
    };
    by("SELECT id FROM memories WHERE title = ?1", key)?
        .or(by("SELECT memory_id FROM mnemonics WHERE text = ?1", key)?)
        .or(by("SELECT id FROM memories WHERE sid = ?1", key.trim_start_matches('#'))?)
        .ok_or_else(|| anyhow!("memory not found: {key}"))
}

fn read_tags(conn: &Connection, id: i64) -> Result<Vec<String>> {
    let json: String = conn.query_row("SELECT tags FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
    Ok(serde_json::from_str(&json).unwrap_or_default())
}

fn write_tags(conn: &Connection, id: i64, tags: &[String]) -> Result<()> {
    conn.execute(
        "UPDATE memories SET tags = ?1, updated_at = datetime('now') WHERE id = ?2",
        params![serde_json::to_string(tags)?, id],
    )?;
    Ok(())
}

pub(crate) fn set_mnemonic_vector(conn: &Connection, mn_id: i64, embedding: &[f32]) -> Result<()> {
    conn.execute("DELETE FROM mnemonic_vectors WHERE mnemonic_id = ?1", params![mn_id])?;
    conn.execute(
        "INSERT INTO mnemonic_vectors (mnemonic_id, embedding) VALUES (?1, ?2)",
        params![mn_id, embedding.as_bytes()],
    )?;
    Ok(())
}

/// `memory_vectors` predates aliases; kept current so older binaries still read it.
pub(crate) fn set_legacy_vector(conn: &Connection, id: i64, embedding: &[f32]) -> Result<()> {
    conn.execute("DELETE FROM memory_vectors WHERE memory_id = ?1", params![id])?;
    conn.execute(
        "INSERT INTO memory_vectors (memory_id, embedding) VALUES (?1, ?2)",
        params![id, embedding.as_bytes()],
    )?;
    Ok(())
}

/// Attach mnemonic `text` to memory `id`, returning its row id. A mnemonic owned
/// by another memory is an error unless `steal`.
pub(crate) fn claim_mnemonic(conn: &Connection, id: i64, text: &str, steal: bool) -> Result<i64> {
    let existing: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, memory_id FROM mnemonics WHERE text = ?1",
            params![text],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((mn_id, owner)) if owner == id => Ok(mn_id),
        Some((mn_id, _)) if steal => {
            conn.execute("UPDATE mnemonics SET memory_id = ?1 WHERE id = ?2", params![id, mn_id])?;
            Ok(mn_id)
        }
        Some(_) => Err(anyhow!("mnemonic already belongs to another memory: {text}")),
        None => {
            conn.execute("INSERT INTO mnemonics (memory_id, text) VALUES (?1, ?2)", params![id, text])?;
            Ok(conn.last_insert_rowid())
        }
    }
}

/// Give memory `id` the shortest unused prefix (6+ hex digits) of its uuid.
pub(crate) fn assign_sid(conn: &Connection, id: i64) -> Result<()> {
    let uuid: String = conn.query_row("SELECT uuid FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
    let hex: String = uuid.chars().filter(|c| c.is_ascii_hexdigit()).collect::<String>().to_lowercase();
    for len in 6..=hex.len() {
        let sid = &hex[..len];
        let taken: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE sid = ?1 AND id != ?2)",
            params![sid, id],
            |r| r.get(0),
        )?;
        if !taken {
            conn.execute("UPDATE memories SET sid = ?1 WHERE id = ?2", params![sid, id])?;
            return Ok(());
        }
    }
    Err(anyhow!("no free short id for uuid {uuid}"))
}

/// Insert a memory row and give it a short id; returns its id.
fn insert_memory(conn: &Connection, uuid: &str, title: &str, content: &str, tags: &[String]) -> Result<i64> {
    conn.execute(
        "INSERT INTO memories (mnemonic, title, content, tags, uuid) VALUES (?1, ?1, ?2, ?3, ?4)",
        params![title, content, serde_json::to_string(tags)?, uuid],
    )?;
    let id = conn.last_insert_rowid();
    assign_sid(conn, id)?;
    Ok(id)
}

fn retire(conn: &Connection, id: i64, successor: Option<i64>) -> Result<()> {
    conn.execute(
        "UPDATE memories SET status = 'retired', retired_at = COALESCE(retired_at, datetime('now'))
         WHERE id = ?1",
        params![id],
    )?;
    if let Some(s) = successor {
        conn.execute(
            "INSERT OR IGNORE INTO memory_links (source_id, target_id, link_type) VALUES (?1, ?2, 'supersedes')",
            params![s, id],
        )?;
    }
    Ok(())
}

fn rename(conn: &Connection, id: i64, new_title: &str, embedding: &[f32]) -> Result<()> {
    let old_title: String = conn.query_row("SELECT title FROM memories WHERE id = ?1", params![id], |r| r.get(0))?;
    if old_title == new_title {
        return Ok(());
    }
    let conflict: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memories WHERE (title = ?1 OR mnemonic = ?1) AND id != ?2)",
        params![new_title, id],
        |r| r.get(0),
    )?;
    if conflict {
        return Err(anyhow!("title already exists: {new_title}"));
    }
    conn.execute(
        "UPDATE memories SET title = ?1, mnemonic = ?1, updated_at = datetime('now') WHERE id = ?2",
        params![new_title, id],
    )?;
    // The old title's mnemonic row becomes the new title's.
    conn.execute(
        "UPDATE mnemonics SET text = ?1 WHERE memory_id = ?2 AND text = ?3",
        params![new_title, id, old_title],
    )?;
    let mn_id = claim_mnemonic(conn, id, new_title, false)?;
    set_mnemonic_vector(conn, mn_id, embedding)?;
    set_legacy_vector(conn, id, embedding)?;
    Ok(())
}

/// `keep` absorbs `discard`; `discard` is retired, superseded by `keep`.
fn merge(conn: &Connection, keep: i64, discard: i64) -> Result<()> {
    let row = |id: i64| -> Result<(String, Vec<String>)> {
        let (content, tags): (String, String) = conn.query_row(
            "SELECT content, tags FROM memories WHERE id = ?1",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((content, serde_json::from_str(&tags).unwrap_or_default()))
    };
    let (keep_content, mut tags) = row(keep)?;
    let (discard_content, discard_tags) = row(discard)?;
    let content = format!("{keep_content}\n\n{discard_content}");
    for t in discard_tags {
        if !tags.contains(&t) {
            tags.push(t);
        }
    }
    conn.execute(
        "UPDATE memories SET content = ?1, tags = ?2, updated_at = datetime('now') WHERE id = ?3",
        params![content, serde_json::to_string(&tags)?, keep],
    )?;
    // Aliases (vectors are keyed by mnemonic row, so they move with it).
    conn.execute("UPDATE mnemonics SET memory_id = ?1 WHERE memory_id = ?2", params![keep, discard])?;
    // Links, dropping any that would duplicate or point at itself.
    conn.execute("UPDATE OR IGNORE memory_links SET source_id = ?1 WHERE source_id = ?2", params![keep, discard])?;
    conn.execute("UPDATE OR IGNORE memory_links SET target_id = ?1 WHERE target_id = ?2", params![keep, discard])?;
    conn.execute(
        "DELETE FROM memory_links WHERE source_id = target_id OR source_id = ?1 OR target_id = ?1",
        params![discard],
    )?;
    conn.execute("DELETE FROM memory_vectors WHERE memory_id = ?1", params![discard])?;
    retire(conn, discard, Some(keep))
}

fn memorize(
    conn: &Connection,
    mnemonic: &str,
    content: &str,
    tags: &[String],
    embedding: &[f32],
    auto_merge: bool,
) -> Result<MemorizeResult> {
    let tags_json = serde_json::to_string(tags)?;
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT m.id, m.status FROM mnemonics mn JOIN memories m ON m.id = mn.memory_id
             WHERE mn.text = ?1
             UNION ALL
             SELECT id, status FROM memories WHERE mnemonic = ?1 OR title = ?1
             LIMIT 1",
            params![mnemonic],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let (memory_id, restored) = match existing {
        Some((id, status)) => {
            // Writing to a retired memory brings it back.
            conn.execute(
                "UPDATE memories SET content = ?1, tags = ?2, status = 'active', retired_at = NULL,
                    updated_at = datetime('now') WHERE id = ?3",
                params![content, tags_json, id],
            )?;
            (id, status == "retired")
        }
        None => (insert_memory(conn, &Uuid::new_v4().to_string(), mnemonic, content, tags)?, false),
    };
    let mn_id = claim_mnemonic(conn, memory_id, mnemonic, false)?;
    set_mnemonic_vector(conn, mn_id, embedding)?;
    set_legacy_vector(conn, memory_id, embedding)?;

    // Nearest active memories by any mnemonic, best distance per memory.
    let neighbors: Vec<(i64, f64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT mn.memory_id, v.distance, m.title, m.tags
             FROM mnemonic_vectors v
             JOIN mnemonics mn ON mn.id = v.mnemonic_id
             JOIN memories m ON m.id = mn.memory_id
             WHERE v.embedding MATCH ?1 AND v.k = ?2 AND m.status = 'active'
             ORDER BY v.distance",
        )?;
        let mut seen = std::collections::HashSet::new();
        stmt.query_map(params![embedding.as_bytes(), (AUTO_LINK_MAX_NEIGHBORS + 1) * 3], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(mid, ..)| *mid != memory_id && seen.insert(*mid))
        .collect()
    };

    let close: Vec<_> = neighbors.iter().filter(|(_, d, ..)| *d < AUTO_LINK_THRESHOLD).collect();
    let reported = if auto_merge {
        close
            .iter()
            .map(|(_, d, title, tags)| MemorizeNeighbor {
                mnemonic: title.clone(),
                distance: *d,
                tags: serde_json::from_str(tags).unwrap_or_default(),
            })
            .collect()
    } else {
        Vec::new()
    };

    let merge_with = close.iter().find(|(_, d, ..)| auto_merge && *d < AUTO_MERGE_THRESHOLD);
    let merged_with = match merge_with {
        Some((old_id, _, old_title, _)) => {
            merge(conn, memory_id, *old_id)?;
            Some(old_title.clone())
        }
        None => {
            for (neighbor, ..) in &close {
                conn.execute(
                    "INSERT OR IGNORE INTO memory_links (source_id, target_id, link_type) VALUES (?1, ?2, 'related')",
                    params![memory_id, neighbor],
                )?;
            }
            None
        }
    };

    let roots = link_roots(conn, memory_id)?;
    let id: String = conn.query_row("SELECT sid FROM memories WHERE id = ?1", params![memory_id], |r| r.get(0))?;
    Ok(MemorizeResult { id, merged_with, neighbors: reported, restored, roots })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unit vector along axis `i`: every pair is far apart, so nothing auto-links.
    fn axis(i: usize) -> Vec<f32> {
        let mut v = vec![0.0; 384];
        v[i] = 1.0;
        v
    }

    fn memorize(mnemonic: &str, tags: &[&str], i: usize) -> Op {
        Op::Memorize {
            mnemonic: mnemonic.into(),
            content: mnemonic.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            embedding: axis(i),
            auto_merge: true,
        }
    }

    fn derived_from(store: &MemoryStore, key: &str) -> Result<Vec<String>> {
        Ok(store
            .get_links(key)?
            .into_iter()
            .filter(|l| l.link_type == "derived_from" && l.source_mnemonic == key)
            .map(|l| l.target_mnemonic)
            .collect())
    }

    #[test]
    fn tag_root_links_tagged_memories() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.apply(&[memorize("before", &["inv/a"], 0), memorize("root", &["inv"], 1)])?;
        store.set_root("root", Some("inv"))?;
        assert_eq!(derived_from(&store, "before")?, ["root"], "declaring a root links existing memories");
        assert!(derived_from(&store, "root")?.is_empty(), "a root does not link to itself");

        let out = store.apply(&[
            memorize("below", &["inv:b"], 2),
            memorize("sibling", &["invx"], 3),
            Op::Tags { target: "sibling".into(), add: vec![], remove: vec![] },
        ])?;
        let Outcome::Memorized(r) = &out[0] else { panic!() };
        assert_eq!(r.roots, ["root"]);
        assert!(derived_from(&store, "sibling")?.is_empty(), "invx is not below inv");

        store.apply(&[Op::Tags { target: "sibling".into(), add: vec!["inv".into()], remove: vec![] }])?;
        assert_eq!(derived_from(&store, "sibling")?, ["root"], "adding the tag links");

        // A new root takes the tag; existing edges stay.
        store.apply(&[memorize("root2", &[], 4)])?;
        store.set_root("root2", Some("inv"))?;
        store.apply(&[memorize("late", &["inv"], 5)])?;
        assert_eq!(derived_from(&store, "late")?, ["root2"]);
        assert_eq!(derived_from(&store, "below")?, ["root", "root2"]);

        store.set_root("root2", None)?;
        store.apply(&[memorize("orphan", &["inv"], 6)])?;
        assert!(derived_from(&store, "orphan")?.is_empty());
        Ok(())
    }

    #[test]
    fn rename_tag_moves_tags_below_it_and_its_root() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.apply(&[
            memorize("a", &["inv", "inv/x"], 0),
            memorize("b", &["inv:y", "other"], 1),
            memorize("c", &["invx"], 2),
            memorize("d", &["project:inv"], 3),
            memorize("root", &[], 4),
        ])?;
        store.set_root("root", Some("inv"))?;
        store.apply(&[Op::Retire { target: "b".into(), superseded_by: None }])?;

        assert_eq!(store.rename_tag("inv", "project:inv")?, 2);
        let tags = |k: &str| -> Result<Vec<String>> { Ok(store.get_memory_by_mnemonic(k)?.unwrap().tags) };
        assert_eq!(tags("a")?, ["project:inv", "project:inv/x"]);
        assert_eq!(tags("b")?, ["project:inv:y", "other"], "retired memories are renamed too");
        assert_eq!(tags("c")?, ["invx"], "invx is not below inv");

        let root_of: Option<String> =
            store.conn().query_row("SELECT root_of FROM memories WHERE title = 'root'", [], |r| r.get(0))?;
        assert_eq!(root_of.as_deref(), Some("project:inv"));
        assert_eq!(derived_from(&store, "d")?, ["root"], "the moved root covers memories already on the new tag");
        Ok(())
    }

    #[test]
    fn rename_tag_refuses_to_merge_two_roots() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.apply(&[memorize("r1", &[], 0), memorize("r2", &[], 1), memorize("m", &["a"], 2)])?;
        store.set_root("r1", Some("a"))?;
        store.set_root("r2", Some("b"))?;
        assert!(store.rename_tag("a", "b").is_err());
        assert_eq!(store.get_memory_by_mnemonic("m")?.unwrap().tags, ["a"], "nothing changed");
        Ok(())
    }

    #[test]
    fn watermark_commits_with_its_memories() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let mark = |until: &str| Op::SetWatermark { session_id: "s".into(), until: until.into() };
        assert_eq!(store.ingest_watermark("s")?, None);
        store.apply(&[memorize("a", &[], 0), mark("t1")])?;
        assert_eq!(store.ingest_watermark("s")?.as_deref(), Some("t1"));

        let bad = Op::Link { source: "a".into(), target: "missing".into(), link_type: "related".into(), created_at: None };
        assert!(store.apply(&[memorize("b", &[], 1), bad, mark("t2")]).is_err());
        assert_eq!(store.ingest_watermark("s")?.as_deref(), Some("t1"), "a failed write keeps the watermark");
        Ok(())
    }

    #[test]
    fn memorize_with_links_is_atomic() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        store.apply(&[memorize("target", &[], 0)])?;
        let link = |source: &str, target: &str| Op::Link {
            source: source.into(),
            target: target.into(),
            link_type: "derived_from".into(),
            created_at: None,
        };

        store.apply(&[memorize("a", &[], 1), link("a", "target"), memorize("b", &[], 2), link("b", "a")])?;
        assert_eq!(derived_from(&store, "a")?, ["target"]);
        assert_eq!(derived_from(&store, "b")?, ["a"]);

        let err = store.apply(&[memorize("c", &[], 3), link("c", "no such memory")]).unwrap_err();
        assert!(err.to_string().contains("target not found: no such memory"));
        assert!(store.get_memory_by_mnemonic("c")?.is_none(), "a failed link rolls back the memorize");
        Ok(())
    }
}
