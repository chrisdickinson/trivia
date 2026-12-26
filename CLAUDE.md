# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What is Trivia?

A semantic memory store for Claude Code. Memorize facts with a mnemonic key, recall them by meaning using vector embeddings. Runs as a CLI, an MCP server (stdin/stdout JSON-RPC), and a web UI.

## Commands

```bash
just build          # cargo build --release
just test           # cargo test --workspace
just www            # serve web UI (Axum, default port 3000)
just vite           # React dev server (Vite, proxies to Axum API)
just dev            # www + vite in parallel
```

Build the web UI before `cargo build` if `apps/cli/www/dist/` is missing:
```bash
cd apps/cli/www && npm ci && npm run build
```

Run a single test:
```bash
cargo test -p trivia-core -- test_name
```

## Architecture

**Workspace:** two members — `crates/core` (library) and `apps/cli` (binary, named `trivia`).

### `crates/core` (trivia-core)

- **`changeset.rs`** — the single write path: `MemoryStore::apply(&[Op])` runs ops (memorize, create, edit, alias, link, merge, retire, restore, set root, rename tag, set stats, set watermark) in one transaction; import writes only through it. Public write methods are wrappers. Writing a memory's tags links it `derived_from` the root of each tag it carries or sits below (`memories.root_of`); declaring a root backfills those links.
- **`store.rs`** — `MemoryStore` wrapping a single `rusqlite::Connection`. SQLite schema: `memories` table, `memory_vectors` (sqlite-vec, float[384] KNN via L2), `memory_links` (typed edges), `memory_fts` (FTS5 with porter stemmer, synced via triggers). Additive migration — no version table, `ADD COLUMN IF NOT EXISTS` pattern.
- **`backup.rs`** — `MemoryStore::new` calls it before `migrate`: when `store_meta.trivia_version` differs from the crate version, copies the database to `<db>.backups/` (newest 5 kept) with SQLite's backup API under a write lock, then stamps the new version. Not `VACUUM INTO`, which may renumber rowids.
- **`embedder.rs`** — `Embedder` wrapping `fastembed::TextEmbedding` (AllMiniLM-L6-V2, 384 dims). Embeds the **mnemonic**, not the content.
- **`config.rs`** — `TriviaConfig` from `trivia.toml`, discovered by walking up from `CLAUDE_PLUGIN_ROOT` or CWD.
- **`flags.rs`** — boolean feature flags, declared in `FLAGS` and read as `config.flags.enabled(&FLAG)`. Precedence: `--flag` > `TRIVIA_FLAG_<NAME>` > `[flags]` in `~/.config/trivia/config.toml` (`UserConfig`) > default.
- **`export.rs`** — Markdown + YAML frontmatter export/import. Two-pass import (memories first, then links by UUID).

### `apps/cli` (trivia-cli → binary `trivia`)

- **`main.rs`** — Clap CLI. Auto-detects MCP mode when stdin is not a TTY and no args given. DB path: `TRIVIA_DB` env > config > `~/.claude/trivia.db`.
- **`mcp.rs`** — MCP server via `tower-mcp` + `StdioTransport`. Tools: memorize (a list of memories, each with its own `links`), recall, list, get, rate, link, merge, edit, rename-tag, export, import, list-tags. Uses `Arc<Mutex<MemoryStore>>` / `Arc<Mutex<Embedder>>` for async.
- **`ingest.rs`** — `trivia ingest`: renders transcript entries past the session's watermark (`ingest_watermarks`, written by `Op::SetWatermark` in the same `apply` as the memories), pipes them to an extraction command, memorizes the JSON array it prints. `--debounce` makes one process per session wait (per-session `.request` mtime + `.lock`) until no run has been requested for that long, then load the model and ingest. Driven by the `bivious` plugin's `Stop` hook (`plugins/bivious/`), whose `scripts/install` symlinks the root one; its plugin.json version must match the workspace's (`tests/plugin_versions.rs`).
- **`www.rs`** — Axum REST API. Static files embedded at compile time via `include_dir!("www/dist")` with SPA fallback.

### `apps/cli/www` (React web UI)

React 19 + TypeScript + Vite + Tailwind 4 + React Query + React Router 7 + d3 (force graph).

## Key Design Details

- **Composite recall scoring:** similarity (1.0), FTS (0.5), tag boost (0.2), rating (0.15), recency (0.1, 7-day half-life), link (0.1), frequency (0.05).
- **Auto-merge threshold:** 0.15 distance on memorize. **Auto-link threshold:** 0.30.
- **Tags** stored as JSON arrays in SQLite; queried with `json_each()`. Recall's tag filter and `list` match a tag and everything below it (`a/b` → `a/b/c`, `a/b:c`). An empty tag-filtered recall is explained by `explain_empty`: per-tag reach, similar tags, unfiltered count. `rename-tag` moves a tag, the tags below it and its root, in one `Op::RenameTag`. memorize/edit warn when a new tag looks like an existing one (`near_duplicate_tags`: case, typo, or bare segment of a longer tag).
- **UUIDs** preserved across upserts for export/import roundtrip fidelity. **Short ids** (`sid`) are the shortest unused 6+ hex prefix of the uuid; anything taking a mnemonic also accepts one.
- **Retire, don't delete:** `status` is `active` | `retired`. Recall, list and neighbour search skip retired memories; recall returns a stub for a retired memory that would have ranked and has a successor (inbound `supersedes` link). `merge` retires the discard. Hard delete is `gc` / web purge only.
- **Import is a reconcile** in one transaction: matched by uuid; title, content, tags, aliases, status and links between imported memories follow the files. `--prune` retires in-scope memories with no file.
- Core is synchronous `rusqlite`; async servers wrap in `tokio::sync::Mutex`.
