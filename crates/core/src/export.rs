use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::embedder::Embedder;
use crate::changeset::{Op, Outcome, Stats, apply_in, resolve};
use crate::store::MemoryStore;

fn is_zero(n: &i64) -> bool {
    *n == 0
}

#[derive(Debug, Serialize, Deserialize)]
struct Frontmatter {
    uuid: String,
    mnemonic: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mnemonics: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    /// `retired`, or absent for active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    /// Tag this memory is the root of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root_of: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    links: Vec<ExportLink>,
    // Stats — all serde-defaulted so exports written before this field set
    // still import cleanly. Timestamps are the raw SQLite TEXT values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    recall_count: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_recalled_at: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    useful_count: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    not_useful_count: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ExportLink {
    target: String, // UUID of target
    #[serde(rename = "type")]
    link_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<String>,
}

#[derive(Debug, Default)]
pub struct ImportResult {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// `.md` files without trivia frontmatter, left alone.
    pub skipped: Vec<std::path::PathBuf>,
    /// Titles retired by `prune`.
    pub retired: Vec<String>,
    /// One line per memory created, updated or retired.
    pub plan: Vec<String>,
}

#[derive(Debug, Default)]
pub struct ImportOptions {
    /// Retire in-scope active memories that have no file.
    pub prune: bool,
    /// Scope for `prune`: memories carrying any of these tags. Empty means all.
    pub tags: Vec<String>,
    /// Compute the result without committing.
    pub dry_run: bool,
}

fn slugify(s: &str) -> String {
    let slug: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // Collapse consecutive hyphens and trim
    let mut result = String::new();
    let mut prev_hyphen = true; // trim leading
    for c in slug.chars() {
        if c == '-' {
            if !prev_hyphen {
                result.push('-');
            }
            prev_hyphen = true;
        } else {
            result.push(c);
            prev_hyphen = false;
        }
    }
    // Trim trailing
    while result.ends_with('-') {
        result.pop();
    }
    result
}

struct ExportRow {
    memory_id: i64,
    uuid: String,
    title: String,
    content: String,
    tags_json: String,
    created_at: String,
    updated_at: String,
    recall_count: i64,
    last_recalled_at: Option<String>,
    useful_count: i64,
    not_useful_count: i64,
    status: String,
    root_of: Option<String>,
}

struct ExportLinkRow {
    source_uuid: String,
    target_uuid: String,
    link_type: String,
    created_at: String,
}

/// Columns selected for every export row. Uses the `m` alias so the same
/// list works for both the tag-filtered (`json_each`) and full-table queries.
const EXPORT_COLS: &str = "m.id, m.uuid, m.title, m.content, m.tags, \
    m.created_at, m.updated_at, m.recall_count, m.last_recalled_at, \
    m.useful_count, m.not_useful_count, m.status, m.root_of";

fn map_export_row(row: &rusqlite::Row) -> rusqlite::Result<ExportRow> {
    Ok(ExportRow {
        memory_id: row.get(0)?,
        uuid: row.get(1)?,
        title: row.get(2)?,
        content: row.get(3)?,
        tags_json: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        recall_count: row.get(7)?,
        last_recalled_at: row.get(8)?,
        useful_count: row.get(9)?,
        not_useful_count: row.get(10)?,
        status: row.get(11)?,
        root_of: row.get(12)?,
    })
}

fn map_export_link_row(row: &rusqlite::Row) -> rusqlite::Result<ExportLinkRow> {
    Ok(ExportLinkRow {
        source_uuid: row.get(0)?,
        target_uuid: row.get(1)?,
        link_type: row.get(2)?,
        created_at: row.get(3)?,
    })
}

impl MemoryStore {
    /// Fetch export rows, optionally pre-filtered to memories carrying any of `tags`.
    fn query_export_rows(&self, tags: Option<&[String]>) -> Result<Vec<ExportRow>> {
        let rows = match tags {
            Some(filter_tags) if !filter_tags.is_empty() => {
                let placeholders: Vec<String> =
                    (1..=filter_tags.len()).map(|i| format!("?{i}")).collect();
                let sql = format!(
                    "SELECT DISTINCT {EXPORT_COLS}
                     FROM memories m, json_each(m.tags) je
                     WHERE je.value IN ({})
                     ORDER BY m.title",
                    placeholders.join(", ")
                );
                let mut stmt = self.conn().prepare(&sql)?;
                let params: Vec<&dyn rusqlite::types::ToSql> = filter_tags
                    .iter()
                    .map(|t| t as &dyn rusqlite::types::ToSql)
                    .collect();
                stmt.query_map(params.as_slice(), map_export_row)?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
            _ => {
                let sql = format!("SELECT {EXPORT_COLS} FROM memories m ORDER BY m.title");
                let mut stmt = self.conn().prepare(&sql)?;
                stmt.query_map([], map_export_row)?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            }
        };
        Ok(rows)
    }

    /// Fetch all links whose source and target are both in the exported set.
    fn query_export_links(
        &self,
        exported_uuids: &std::collections::HashSet<&str>,
    ) -> Result<Vec<ExportLinkRow>> {
        let mut stmt = self.conn().prepare(
            "SELECT s_mem.uuid, t_mem.uuid, ml.link_type, ml.created_at
             FROM memory_links ml
             JOIN memories s_mem ON s_mem.id = ml.source_id
             JOIN memories t_mem ON t_mem.id = ml.target_id",
        )?;
        let rows = stmt
            .query_map([], map_export_link_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|l| {
                exported_uuids.contains(l.source_uuid.as_str())
                    && exported_uuids.contains(l.target_uuid.as_str())
            })
            .collect();
        Ok(rows)
    }

    /// Write one Markdown file per memory row, embedding its links as frontmatter.
    fn write_memory_files(
        &self,
        dir: &Path,
        rows: &[ExportRow],
        link_rows: &[ExportLinkRow],
    ) -> Result<()> {
        for row in rows {
            let tags: Vec<String> = serde_json::from_str(&row.tags_json).unwrap_or_default();

            // Additional mnemonics (excluding the title itself)
            let mnemonics: Vec<String> =
                MemoryStore::get_mnemonics_for_memory(self.conn(), row.memory_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| m != &row.title)
                    .collect();

            // Links where this memory is the source
            let links: Vec<ExportLink> = link_rows
                .iter()
                .filter(|l| l.source_uuid == row.uuid)
                .map(|l| ExportLink {
                    target: l.target_uuid.clone(),
                    link_type: l.link_type.clone(),
                    created_at: Some(l.created_at.clone()),
                })
                .collect();

            let fm = Frontmatter {
                uuid: row.uuid.clone(),
                mnemonic: row.title.clone(),
                mnemonics,
                tags,
                status: (row.status != "active").then(|| row.status.clone()),
                root_of: row.root_of.clone(),
                links,
                created_at: Some(row.created_at.clone()),
                updated_at: Some(row.updated_at.clone()),
                recall_count: row.recall_count,
                last_recalled_at: row.last_recalled_at.clone(),
                useful_count: row.useful_count,
                not_useful_count: row.not_useful_count,
            };

            let yaml = serde_norway::to_string(&fm)?;
            let file_content = format!("---\n{yaml}---\n\n{}", row.content);
            let filename = format!("{}.md", slugify(&row.title));
            std::fs::write(dir.join(&filename), file_content)?;
        }
        Ok(())
    }

    pub fn export(&self, dir: &Path, tags: Option<&[String]>) -> Result<()> {
        std::fs::create_dir_all(dir)?;

        let rows = self.query_export_rows(tags)?;
        let exported_uuids: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.uuid.as_str()).collect();
        let link_rows = self.query_export_links(&exported_uuids)?;

        self.write_memory_files(dir, &rows, &link_rows)
    }

    /// Like `export`, but applies an additional filter predicate on each memory's tags.
    /// Only memories for which `filter(&tags)` returns true are exported.
    pub fn export_filtered(
        &self,
        dir: &Path,
        tags: Option<&[String]>,
        filter: impl Fn(&[String]) -> bool,
    ) -> Result<()> {
        std::fs::create_dir_all(dir)?;

        let rows: Vec<ExportRow> = self
            .query_export_rows(tags)?
            .into_iter()
            .filter(|row| {
                let mem_tags: Vec<String> =
                    serde_json::from_str(&row.tags_json).unwrap_or_default();
                filter(&mem_tags)
            })
            .collect();

        let exported_uuids: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.uuid.as_str()).collect();
        let link_rows = self.query_export_links(&exported_uuids)?;

        self.write_memory_files(dir, &rows, &link_rows)
    }

    pub fn import(&self, dir: &Path, embedder: &mut Embedder) -> Result<ImportResult> {
        self.import_with(dir, embedder, &ImportOptions::default())
    }

    /// Reconcile the store with a directory of memory files, in one transaction.
    /// Files are matched to memories by uuid; titles, content, tags, aliases,
    /// status and links between imported memories are brought in line.
    pub fn import_with(&self, dir: &Path, embedder: &mut Embedder, opts: &ImportOptions) -> Result<ImportResult> {
        if !dir.is_dir() {
            return Err(anyhow!("not a directory: {}", dir.display()));
        }

        let mut result = ImportResult::default();

        let mut paths: Vec<_> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();

        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let raw = std::fs::read_to_string(&path)?;
            match parse_frontmatter(&raw) {
                Parsed::Memory(fm, content) => files.push((fm, content)),
                Parsed::NotMemory => result.skipped.push(path),
                Parsed::Malformed(e) => {
                    return Err(anyhow!("invalid frontmatter in {}: {e}", path.display()));
                }
            }
        }

        // All-or-nothing: an error part-way leaves the database untouched.
        let tx = self.conn().unchecked_transaction()?;
        let conn: &rusqlite::Connection = &tx;
        let by_uuid = |uuid: &str| -> Result<Option<i64>> {
            Ok(conn.query_row("SELECT id FROM memories WHERE uuid = ?1", params![uuid], |r| r.get(0)).optional()?)
        };

        // Per file: memory id, and what changed (None = created).
        let mut changes: Vec<(i64, Option<Vec<&str>>)> = Vec::with_capacity(files.len());
        for (fm, content) in &files {
            let status = fm.status.as_deref().unwrap_or("active");
            let Some(id) = by_uuid(&fm.uuid)? else {
                let create = Op::Create {
                    uuid: fm.uuid.clone(),
                    title: fm.mnemonic.clone(),
                    content: content.clone(),
                    tags: fm.tags.clone(),
                    embedding: embedder.embed(&fm.mnemonic)?,
                };
                let [Outcome::Created(sid)] = &apply_in(conn, &[create])?[..] else {
                    unreachable!("Create yields Created")
                };
                let key = format!("#{sid}");
                let mut ops = Vec::new();
                if fm.root_of.is_some() {
                    ops.push(Op::SetRoot { target: key.clone(), tag: fm.root_of.clone() });
                }
                for alias in &fm.mnemonics {
                    // An alias another memory already owns stays with it.
                    let taken: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM mnemonics WHERE text = ?1)",
                        params![alias],
                        |r| r.get(0),
                    )?;
                    if !taken {
                        ops.push(Op::AddAlias { target: key.clone(), text: alias.clone(), embedding: embedder.embed(alias)? });
                    }
                }
                if status == "retired" {
                    ops.push(Op::Retire { target: key.clone(), superseded_by: None });
                }
                apply_in(conn, &ops)?;
                changes.push((resolve(conn, &key)?, None));
                continue;
            };

            let key = format!("#{}", sid_of(conn, id)?);
            let (title, old_content, tags_json, old_status, old_root): (String, String, String, String, Option<String>) = conn.query_row(
                "SELECT title, content, tags, status, root_of FROM memories WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            let old_tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            let old_aliases: Vec<String> = MemoryStore::get_mnemonics_for_memory(conn, id)?
                .into_iter()
                .filter(|m| *m != title)
                .collect();

            let mut ops = Vec::new();
            let mut what = Vec::new();
            if title != fm.mnemonic {
                what.push("mnemonic");
                ops.push(Op::Rename { target: key.clone(), new_title: fm.mnemonic.clone(), embedding: embedder.embed(&fm.mnemonic)? });
            }
            if &old_content != content {
                what.push("content");
                ops.push(Op::SetContent { target: key.clone(), content: content.clone() });
            }
            if old_tags != fm.tags {
                what.push("tags");
                ops.push(Op::SetTags { target: key.clone(), tags: fm.tags.clone() });
            }
            let added: Vec<&String> = fm.mnemonics.iter().filter(|a| !old_aliases.contains(a)).collect();
            let removed: Vec<&String> = old_aliases.iter().filter(|a| !fm.mnemonics.contains(a)).collect();
            if !added.is_empty() || !removed.is_empty() {
                what.push("aliases");
            }
            for a in added {
                ops.push(Op::AddAlias { target: key.clone(), text: a.clone(), embedding: embedder.embed(a)? });
            }
            for a in removed {
                ops.push(Op::RemoveAlias { target: key.clone(), text: a.clone() });
            }
            if old_status != status {
                what.push("status");
                ops.push(match status {
                    "retired" => Op::Retire { target: key.clone(), superseded_by: None },
                    _ => Op::Restore { target: key.clone(), embedding: embedder.embed(&fm.mnemonic)? },
                });
            }
            if old_root != fm.root_of {
                what.push("root");
                ops.push(Op::SetRoot { target: key.clone(), tag: fm.root_of.clone() });
            }
            apply_in(conn, &ops)?;
            changes.push((id, Some(what)));
        }

        // Links: an imported memory's links to other imported memories match its file.
        let imported: std::collections::HashMap<&str, i64> =
            files.iter().zip(&changes).map(|((fm, _), (id, _))| (fm.uuid.as_str(), *id)).collect();
        let keys: std::collections::HashMap<i64, String> = changes
            .iter()
            .map(|(id, _)| Ok((*id, format!("#{}", sid_of(conn, *id)?))))
            .collect::<Result<_>>()?;
        let mut ops = Vec::new();
        for ((fm, _), (source, what)) in files.iter().zip(changes.iter_mut()) {
            let source = *source;
            let want: Vec<(i64, &str, Option<&str>)> = fm
                .links
                .iter()
                .filter_map(|l| imported.get(l.target.as_str()).map(|t| (*t, l.link_type.as_str(), l.created_at.as_deref())))
                .collect();
            let have: Vec<(i64, String)> = conn
                .prepare("SELECT target_id, link_type FROM memory_links WHERE source_id = ?1")?
                .query_map(params![source], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            let before = ops.len();
            for (target, link_type) in &have {
                let in_scope = keys.contains_key(target);
                if in_scope && !want.iter().any(|(t, ty, _)| t == target && ty == link_type) {
                    ops.push(Op::Unlink { source: keys[&source].clone(), target: keys[target].clone(), link_type: link_type.clone() });
                }
            }
            for (target, link_type, created_at) in want {
                if !have.iter().any(|(t, ty)| *t == target && ty == link_type) {
                    ops.push(Op::Link {
                        source: keys[&source].clone(),
                        target: keys[&target].clone(),
                        link_type: link_type.into(),
                        created_at: created_at.map(Into::into),
                    });
                }
            }
            if let (true, Some(what)) = (ops.len() > before, what.as_mut()) {
                what.push("links");
            }
        }

        // Stats follow the file for created memories, and whenever anything
        // else about the memory changed.
        for ((fm, _), (id, what)) in files.iter().zip(&changes) {
            match what {
                None => {
                    result.created += 1;
                    result.plan.push(format!("create {}", fm.mnemonic));
                }
                Some(what) if what.is_empty() => {
                    result.unchanged += 1;
                    continue;
                }
                Some(what) => {
                    result.updated += 1;
                    result.plan.push(format!("update {}: {}", fm.mnemonic, what.join(", ")));
                }
            }
            ops.push(Op::SetStats {
                target: keys[id].clone(),
                stats: Stats {
                    created_at: fm.created_at.clone(),
                    updated_at: fm.updated_at.clone(),
                    recall_count: fm.recall_count,
                    last_recalled_at: fm.last_recalled_at.clone(),
                    useful_count: fm.useful_count,
                    not_useful_count: fm.not_useful_count,
                },
            });
        }
        apply_in(conn, &ops)?;

        if opts.prune {
            let mut stmt = conn.prepare("SELECT id, title, uuid, tags FROM memories WHERE status = 'active'")?;
            let rows: Vec<(i64, String, String, String)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<std::result::Result<_, _>>()?;
            for (id, title, uuid, tags_json) in rows {
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                let in_scope = opts.tags.is_empty() || opts.tags.iter().any(|t| tags.contains(t));
                if in_scope && !imported.contains_key(uuid.as_str()) {
                    apply_in(conn, &[Op::Retire { target: format!("#{}", sid_of(conn, id)?), superseded_by: None }])?;
                    result.plan.push(format!("retire {title} (no file)"));
                    result.retired.push(title);
                }
            }
        }

        if !opts.dry_run {
            tx.commit()?;
        }
        Ok(result)
    }
}

fn sid_of(conn: &rusqlite::Connection, id: i64) -> Result<String> {
    Ok(conn.query_row("SELECT sid FROM memories WHERE id = ?1", params![id], |r| r.get(0))?)
}

enum Parsed {
    Memory(Box<Frontmatter>, String),
    /// No frontmatter, or frontmatter without a `uuid`: not a trivia memory.
    NotMemory,
    /// Has a `uuid` but does not parse: a damaged memory.
    Malformed(String),
}

fn parse_frontmatter(raw: &str) -> Parsed {
    let Some((yaml_part, body)) = raw
        .strip_prefix("---\n")
        .and_then(|rest| rest.find("---\n").map(|end| (&rest[..end], &rest[end + 4..])))
    else {
        return Parsed::NotMemory;
    };
    let has_uuid = serde_norway::from_str::<serde_norway::Value>(yaml_part)
        .is_ok_and(|v| v.get("uuid").is_some());
    if !has_uuid {
        return Parsed::NotMemory;
    }
    match serde_norway::from_str::<Frontmatter>(yaml_part) {
        Ok(fm) => Parsed::Memory(Box::new(fm), body.trim_start_matches('\n').to_string()),
        Err(e) => Parsed::Malformed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;
    use tempfile::TempDir;

    fn make_store_with_data() -> Result<MemoryStore> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize(
            "project design",
            "layered architecture",
            &["arch".into()],
            &emb1,
        )?;
        store.memorize(
            "api endpoints",
            "REST API at /api/v1",
            &["api".into()],
            &emb2,
        )?;
        store.link("project design", "api endpoints", "related")?;

        Ok(store)
    }

    #[test]
    fn test_slugify() {
        assert_eq!(slugify("project design"), "project-design");
        assert_eq!(slugify("src/foo/bar.rs"), "src-foo-bar-rs");
        assert_eq!(slugify("Hello World!!"), "hello-world");
        assert_eq!(slugify("--leading--trailing--"), "leading-trailing");
    }

    #[test]
    fn test_export_creates_files() -> Result<()> {
        let store = make_store_with_data()?;
        let dir = TempDir::new()?;

        store.export(dir.path(), None)?;

        let files: Vec<_> = std::fs::read_dir(dir.path())?
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(files.len(), 2);

        // Check one file has frontmatter
        let content = std::fs::read_to_string(dir.path().join("project-design.md"))?;
        assert!(content.starts_with("---\n"));
        assert!(content.contains("mnemonic: project design"));
        assert!(content.contains("layered architecture"));

        Ok(())
    }

    #[test]
    fn test_export_import_roundtrip() -> Result<()> {
        let store = make_store_with_data()?;
        store.set_root("api endpoints", Some("arch"))?;
        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;

        // Import into a fresh store
        let store2 = MemoryStore::in_memory()?;
        let mut embedder = Embedder::new()?;
        let result = store2.import(dir.path(), &mut embedder)?;

        assert_eq!(result.created, 2);
        assert_eq!(result.updated, 0);
        assert_eq!(result.unchanged, 0);

        // Verify links were recreated
        let links = store2.get_links("project design")?;
        assert!(!links.is_empty(), "links should be recreated on import");

        // A tag root survives the roundtrip.
        let again = TempDir::new()?;
        store2.export(again.path(), None)?;
        assert!(std::fs::read_to_string(again.path().join("api-endpoints.md"))?.contains("root_of: arch"));

        Ok(())
    }

    #[test]
    fn test_roundtrip_preserves_all_attributes() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb1: Vec<f32> = vec![0.1; 384];
        let emb2: Vec<f32> = vec![-0.5; 384];

        store.memorize("alpha", "content A", &["t1".into()], &emb1)?;
        store.memorize("beta", "content B", &["t2".into()], &emb2)?;
        store.add_mnemonic("alpha", "alpha-alias", &emb1)?;
        store.rate("alpha", true)?;
        store.rate("alpha", true)?;
        store.rate("alpha", false)?;
        store.link("alpha", "beta", "related")?;
        store.recall(&emb1, 5, None, None, None)?; // bumps recall_count + last_recalled_at

        let before = store.get_memory_by_mnemonic("alpha")?.unwrap();
        assert!(before.recall_count > 0 && before.last_recalled_at.is_some());
        assert_eq!((before.useful_count, before.not_useful_count), (2, 1));

        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;
        let store2 = MemoryStore::in_memory()?;
        let mut embedder = Embedder::new()?;
        store2.import(dir.path(), &mut embedder)?;
        let after = store2.get_memory_by_mnemonic("alpha")?.unwrap();

        // Stats must survive the roundtrip.
        assert_eq!(before.recall_count, after.recall_count, "recall_count");
        assert_eq!(before.useful_count, after.useful_count, "useful_count");
        assert_eq!(
            before.not_useful_count, after.not_useful_count,
            "not_useful_count"
        );
        assert_eq!(
            before.last_recalled_at, after.last_recalled_at,
            "last_recalled_at"
        );
        assert_eq!(before.created_at, after.created_at, "created_at");
        assert_eq!(before.updated_at, after.updated_at, "updated_at");

        // And the content/tags/mnemonics/links we already carried.
        assert_eq!(before.content, after.content, "content");
        assert_eq!(before.tags, after.tags, "tags");
        assert_eq!(before.mnemonics, after.mnemonics, "mnemonics");
        assert_eq!(before.links.len(), after.links.len(), "links");
        // Link created_at preserved too.
        assert_eq!(
            before.links[0].created_at, after.links[0].created_at,
            "link created_at"
        );

        Ok(())
    }

    #[test]
    fn test_import_idempotent() -> Result<()> {
        let store = make_store_with_data()?;
        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;

        // Import twice into same store
        let store2 = MemoryStore::in_memory()?;
        let mut embedder = Embedder::new()?;
        let r1 = store2.import(dir.path(), &mut embedder)?;
        assert_eq!(r1.created, 2);

        let r2 = store2.import(dir.path(), &mut embedder)?;
        assert_eq!(r2.unchanged, 2);
        assert_eq!(r2.created, 0);

        Ok(())
    }

    #[test]
    fn test_uuid_stability() -> Result<()> {
        let store = MemoryStore::in_memory()?;
        let emb: Vec<f32> = vec![0.1; 384];
        store.memorize("stable", "content", &[], &emb)?;

        let uuid1: String = store.conn().query_row(
            "SELECT uuid FROM memories WHERE mnemonic = 'stable'",
            [],
            |row| row.get(0),
        )?;

        // Upsert should not change UUID
        store.memorize("stable", "updated content", &[], &emb)?;

        let uuid2: String = store.conn().query_row(
            "SELECT uuid FROM memories WHERE mnemonic = 'stable'",
            [],
            |row| row.get(0),
        )?;

        assert_eq!(uuid1, uuid2, "UUID should be stable across upserts");
        Ok(())
    }

    #[test]
    fn test_parse_frontmatter() {
        let raw = "---\nuuid: abc-123\nmnemonic: test\n---\n\nHello world";
        let Parsed::Memory(fm, body) = parse_frontmatter(raw) else {
            panic!("expected a memory");
        };
        assert_eq!(fm.uuid, "abc-123");
        assert_eq!(fm.mnemonic, "test");
        assert_eq!(body, "Hello world");
    }

    #[test]
    fn test_import_skips_non_memory_files() -> Result<()> {
        let store = make_store_with_data()?;
        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;
        std::fs::write(dir.path().join("README.md"), "# Project memories\n")?;
        std::fs::write(dir.path().join("jekyll.md"), "---\ntitle: x\n---\n\nbody")?;

        let store2 = MemoryStore::in_memory()?;
        let result = store2.import(dir.path(), &mut Embedder::new()?)?;
        assert_eq!(result.created, 2);
        assert_eq!(result.skipped.len(), 2);
        Ok(())
    }

    #[test]
    fn test_import_malformed_memory_is_atomic() -> Result<()> {
        let store = make_store_with_data()?;
        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;
        // Sorts between the two good files; has a uuid, so it is a damaged memory.
        std::fs::write(dir.path().join("b-broken.md"), "---\nuuid: 1234\ntags: nope\n---\n\nx")?;

        let store2 = MemoryStore::in_memory()?;
        assert!(store2.import(dir.path(), &mut Embedder::new()?).is_err());
        assert!(store2.list_all_summaries()?.is_empty(), "nothing imported");
        Ok(())
    }

    fn export_import(store: &MemoryStore) -> Result<(TempDir, MemoryStore, Embedder)> {
        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;
        let store2 = MemoryStore::in_memory()?;
        let mut embedder = Embedder::new()?;
        store2.import(dir.path(), &mut embedder)?;
        Ok((dir, store2, embedder))
    }

    fn edit_file(dir: &Path, name: &str, f: impl Fn(String) -> String) -> Result<()> {
        let path = dir.join(name);
        std::fs::write(&path, f(std::fs::read_to_string(&path)?))?;
        Ok(())
    }

    #[test]
    fn test_import_detects_tag_only_change() -> Result<()> {
        let store = make_store_with_data()?;
        let (dir, store2, mut embedder) = export_import(&store)?;
        edit_file(dir.path(), "project-design.md", |s| s.replace("- arch", "- arch\n- design"))?;

        let r = store2.import(dir.path(), &mut embedder)?;
        assert_eq!((r.updated, r.unchanged), (1, 1));
        assert_eq!(r.plan, vec!["update project design: tags".to_string()]);
        let mem = store2.get_memory_by_mnemonic("project design")?.unwrap();
        assert!(mem.tags.contains(&"design".to_string()));
        Ok(())
    }

    #[test]
    fn test_import_links_new_memories_to_roots() -> Result<()> {
        let store = make_store_with_data()?;
        let dir = TempDir::new()?;
        store.export(dir.path(), None)?;

        let store2 = MemoryStore::in_memory()?;
        store2.memorize("api root", "root", &[], &[0.3; 384])?;
        store2.set_root("api root", Some("api"))?;
        store2.import(dir.path(), &mut Embedder::new()?)?;
        let roots: Vec<String> = store2
            .get_links("api endpoints")?
            .into_iter()
            .filter(|l| l.link_type == "derived_from")
            .map(|l| l.target_mnemonic)
            .collect();
        assert_eq!(roots, ["api root"]);
        Ok(())
    }

    #[test]
    fn test_import_reconciles_status_and_links() -> Result<()> {
        let store = make_store_with_data()?;
        let (dir, store2, mut embedder) = export_import(&store)?;
        edit_file(dir.path(), "api-endpoints.md", |s| s.replacen("---\n", "---\nstatus: retired\n", 1))?;
        // Drop the link from project design to api endpoints.
        edit_file(dir.path(), "project-design.md", |s| {
            let start = s.find("links:").unwrap();
            let end = s[start..].find("created_at: 2").map(|i| start + i).unwrap();
            let after_link = s[end..].find('\n').map(|i| end + i + 1).unwrap();
            format!("{}{}", &s[..start], &s[after_link..])
        })?;

        let r = store2.import(dir.path(), &mut embedder)?;
        assert_eq!(r.updated, 2, "{:?}", r.plan);
        let api = store2.get(&["api endpoints".into()], true)?.remove(0).memory.unwrap();
        assert_eq!(api.status, crate::store::Status::Retired);
        assert!(store2.get_links("project design")?.is_empty());

        // And the export carries the status back out.
        let out = TempDir::new()?;
        store2.export(out.path(), None)?;
        assert!(std::fs::read_to_string(out.path().join("api-endpoints.md"))?.contains("status: retired"));
        Ok(())
    }

    #[test]
    fn test_import_prune_and_dry_run() -> Result<()> {
        let store = make_store_with_data()?;
        let (dir, store2, mut embedder) = export_import(&store)?;
        std::fs::remove_file(dir.path().join("api-endpoints.md"))?;

        let dry = ImportOptions { prune: true, dry_run: true, ..Default::default() };
        let r = store2.import_with(dir.path(), &mut embedder, &dry)?;
        assert_eq!(r.retired, vec!["api endpoints".to_string()]);
        assert_eq!(
            store2.get_memory_by_mnemonic("api endpoints")?.unwrap().status,
            crate::store::Status::Active,
            "dry run commits nothing"
        );

        // Out of scope: prune limited to a tag the missing memory lacks.
        let scoped = ImportOptions { prune: true, tags: vec!["arch".into()], ..Default::default() };
        assert!(store2.import_with(dir.path(), &mut embedder, &scoped)?.retired.is_empty());

        let real = ImportOptions { prune: true, ..Default::default() };
        store2.import_with(dir.path(), &mut embedder, &real)?;
        assert_eq!(
            store2.get_memory_by_mnemonic("api endpoints")?.unwrap().status,
            crate::store::Status::Retired
        );
        Ok(())
    }
}
