use std::sync::Arc;

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::Mutex;
use tower_mcp::error::ResultExt;
use tower_mcp::extract::{Extension, Json, State};
use tower_mcp::oauth::token::TokenClaims;
use tower_mcp::transport::stdio::StdioTransport;
use tower_mcp::{CallToolResult, McpRouter, ToolBuilder};
use trivia_core::{
    Embedder, Got, ListOptions, ListPage, Memory, MemoryStore, MemorizeResult, NearTag, Op, Outcome, RecallOptions,
    Status, Superseded, TriviaConfig,
};

use crate::acl::Acl;
use crate::auth_middleware::acl_from_claims;

struct AppState {
    store: Arc<Mutex<MemoryStore>>,
    embedder: Arc<Mutex<Embedder>>,
    config: TriviaConfig,
    acl: Arc<Acl>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MemorizeInput {
    /// Short identifier: a file path, concept name, or phrase
    mnemonic: String,
    /// The fact or context to remember
    content: String,
    /// Optional categorization tags. A tag with a root memory (see `edit`'s `root_of`) links this memory `derived_from` the root.
    #[serde(default)]
    tags: Vec<String>,
    /// Links from this memory to others, created in the same write
    #[serde(default)]
    links: Vec<LinkSpec>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LinkSpec {
    /// Mnemonic or short id of the memory to link to
    target: String,
    /// "derived_from" (default), "related" or "supersedes"
    #[serde(default = "derived_from")]
    link_type: String,
}

fn derived_from() -> String {
    "derived_from".into()
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MemorizeManyInput {
    /// Memories to write, in order; a link may target one written earlier in the list
    memories: Vec<MemorizeInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RecallInput {
    /// Natural language query — matched by meaning, not keywords. Describe what you're looking for.
    query: String,
    /// Maximum number of results (default: 5, max: 10)
    limit: Option<usize>,
    /// Optional tag filter — only return memories with at least one of these tags or a tag below one (`a/b` also matches `a/b/c` and `a/b:c`)
    tags: Option<Vec<String>>,
    /// Minimum composite score threshold — filter out low-relevance results
    min_score: Option<f64>,
    /// Boost results containing this text in mnemonic or body. Prefer short, specific strings.
    full_text_search: Option<String>,
    /// Exclude memories with any of these tags or a tag below one
    exclude_tags: Option<Vec<String>>,
    /// Maximum body characters to return per memory (truncates with "... (N more chars)")
    truncate: Option<usize>,
    /// Also return retired memories (hidden by default)
    #[serde(default)]
    include_retired: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListInput {
    /// Tag to list. Includes memories tagged below it (`tag/…`, `tag:…`). Omit to see tag groups only; use "*" for every memory.
    tag: Option<String>,
    /// Cursor from the previous page's "next" line
    cursor: Option<String>,
    /// Page size (default: 50, max: 200)
    limit: Option<usize>,
    /// Include retired memories
    #[serde(default)]
    include_retired: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct GetInput {
    /// Short ids (as shown by list/recall, e.g. "a1b2c3") or exact mnemonics. Up to 20.
    ids: Vec<String>,
    /// Return a retired memory itself instead of forwarding to its successor
    #[serde(default)]
    include_retired: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListTagsInput {
    /// Only tags starting with this prefix (e.g. "research/")
    prefix: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RetireInput {
    /// Mnemonic or short id of the memory that replaces this one, if any
    superseded_by: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct MergeInput {
    /// Mnemonic of the memory to keep
    keep: String,
    /// Mnemonic of the memory to absorb and retire
    discard: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EditInput {
    /// Mnemonic or short id of the memory to edit
    mnemonic: String,
    /// Replace the memory's content
    content: Option<String>,
    /// Append text to the memory's content (after a blank line)
    append: Option<String>,
    /// Retire the memory: hidden from recall and list, links and aliases kept. Pass `{}` when it is simply wrong, or name its replacement.
    retire: Option<RetireInput>,
    /// Restore a retired memory
    #[serde(default)]
    restore: bool,
    /// New mnemonic (will re-embed the memory)
    new_mnemonic: Option<String>,
    /// Tags to add
    #[serde(default)]
    add_tags: Vec<String>,
    /// Tags to remove
    #[serde(default)]
    remove_tags: Vec<String>,
    /// Additional mnemonic aliases to add (each gets its own embedding for recall)
    #[serde(default)]
    add_mnemonics: Vec<String>,
    /// Mnemonic aliases to remove
    #[serde(default)]
    remove_mnemonics: Vec<String>,
    /// Make this memory the root of a tag: every memory with that tag, or a tag below it, is linked `derived_from` it, now and on later writes. Takes the tag from any previous root. "" stops this memory being a root.
    root_of: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RenameTagInput {
    /// Current tag name
    old_tag: String,
    /// New tag name
    new_tag: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ExportInput {
    /// Directory to export memories to
    directory: String,
    /// Optional tag filter — only export memories with at least one matching tag
    #[serde(default)]
    tags: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ImportInput {
    /// Directory to import memories from
    directory: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RateInput {
    /// Mnemonic of a single memory to rate (use this or mnemonics, not both)
    mnemonic: Option<String>,
    /// Mnemonics of multiple memories to rate at once
    mnemonics: Option<Vec<String>>,
    /// Whether the memory was useful (true) or not useful (false)
    useful: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LinkInput {
    /// Mnemonic of the source memory
    source: String,
    /// Mnemonic of the target memory
    target: String,
    /// Type of link: "related", "supersedes", or "derived_from"
    link_type: String,
    /// Remove this link instead of creating it
    #[serde(default)]
    remove: bool,
}

fn format_memorize_response(input: &MemorizeInput, result: &MemorizeResult) -> String {
    let mut output = if let Some(ref merged) = result.merged_with {
        format!("Memorized #{} and merged with: {merged}", result.id)
    } else {
        format!("Memorized: {} #{}", input.mnemonic, result.id)
    };
    if result.restored {
        output.push_str("\n(This mnemonic named a retired memory; it is active again.)");
    }
    for root in &result.roots {
        output.push_str(&format!("\nLinked derived_from: {root} (tag root)"));
    }
    for l in &input.links {
        output.push_str(&format!("\nLinked {}: {}", l.link_type, l.target));
    }

    if !result.neighbors.is_empty() {
        output.push_str("\n\nNearby memories:");
        for n in &result.neighbors {
            let tags_str = if n.tags.is_empty() {
                String::new()
            } else {
                format!(", tags: [{}]", n.tags.join(", "))
            };
            output.push_str(&format!(
                "\n  - \"{}\" (distance: {:.2}{tags_str})",
                n.mnemonic, n.distance
            ));
        }

        // Warn about very close neighbors
        let close: Vec<&trivia_core::MemorizeNeighbor> = result
            .neighbors
            .iter()
            .filter(|n| n.distance < 0.22)
            .collect();
        if !close.is_empty() {
            output.push_str("\n\nNote: ");
            for (i, n) in close.iter().enumerate() {
                if i > 0 {
                    output.push_str(", ");
                }
                output.push_str(&format!("\"{}\" (distance {:.2})", n.mnemonic, n.distance));
            }
            let verb = if close.len() == 1 { "is" } else { "are" };
            output.push_str(&format!(
                " {verb} fairly close. If these memories compete in future recalls, \
                 consider using `edit` to disambiguate their mnemonics.",
            ));
        }
    }

    output
}

fn format_memories(memories: &[Memory], truncate: Option<usize>) -> String {
    let mut output = String::new();
    for (i, mem) in memories.iter().enumerate() {
        output.push_str(&format!(
            "{}. [{}] #{} (score: {:.4})\n",
            i + 1,
            mem.mnemonic,
            mem.id,
            mem.score,
        ));
        output.push_str(&format_memory_body(mem, truncate));
    }
    output
}

fn format_superseded(stubs: &[Superseded]) -> String {
    stubs
        .iter()
        .map(|s| format!("[{}] #{} → superseded by [{}]\n", s.mnemonic, s.id, s.successor))
        .collect()
}

/// Metadata lines, then the (optionally truncated) body.
fn format_memory_body(mem: &Memory, truncate: Option<usize>) -> String {
    let mut output = String::new();
    {
        if mem.status == Status::Retired {
            match &mem.superseded_by {
                Some(s) => output.push_str(&format!("   status: retired → superseded by [{s}]\n")),
                None => output.push_str("   status: retired\n"),
            }
        }
        output.push_str(&format!(
            "   created: {} | updated: {} | recalled: {} times\n",
            mem.created_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
            mem.updated_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
            mem.recall_count,
        ));
        if !mem.tags.is_empty() {
            output.push_str(&format!("   tags: {}\n", mem.tags.join(", ")));
        }
        if mem.mnemonics.len() > 1 {
            let aliases: Vec<&str> = mem.mnemonics.iter()
                .filter(|m| m.as_str() != mem.mnemonic)
                .map(|m| m.as_str())
                .collect();
            if !aliases.is_empty() {
                output.push_str(&format!("   aliases: {}\n", aliases.join(", ")));
            }
        }
        if !mem.links.is_empty() {
            let link_strs: Vec<String> = mem
                .links
                .iter()
                .map(|l| {
                    let (other, id) = if l.source_mnemonic == mem.mnemonic {
                        (&l.target_mnemonic, &l.target_id)
                    } else {
                        (&l.source_mnemonic, &l.source_id)
                    };
                    format!("{other} #{id} ({})", l.link_type)
                })
                .collect();
            output.push_str(&format!("   links: {}\n", link_strs.join(", ")));
        }
        output.push('\n');

        // Body with optional truncation
        let body = &mem.content;
        match truncate {
            Some(max) if body.chars().count() > max => {
                let truncated: String = body.chars().take(max).collect();
                let remaining = body.chars().count() - max;
                output.push_str(&format!("{}... ({} more chars)\n", truncated, remaining));
            }
            _ => {
                output.push_str(body);
                output.push('\n');
            }
        }
        output.push('\n');
    }
    output
}

fn format_list(page: &ListPage, tag: Option<&str>) -> String {
    let mut out = String::new();
    let Some(tag) = tag else {
        out.push_str(&format!(
            "{} memories in {} tag groups ({} untagged). Call `list` with a tag to see its memories, or tag \"*\" for all.\n\n",
            page.total,
            page.groups.len(),
            page.untagged
        ));
        for g in &page.groups {
            out.push_str(&format!("{} ({} memories", g.tag, g.memories));
            if g.subtags > 0 {
                out.push_str(&format!(", {} subtags", g.subtags));
            }
            out.push_str(")\n");
        }
        return out;
    };
    if page.total == 0 {
        return format!("No memories tagged {tag} or below it. Try `list` with no tag, or `list-tags` with a prefix.");
    }
    out.push_str(&format!(
        "{tag}: {} memories; showing {}–{}.\n",
        page.total,
        page.start + 1,
        page.start + page.items.len()
    ));
    if !page.groups.is_empty() {
        let groups: Vec<String> = page.groups.iter().map(|g| format!("{} ({})", g.tag, g.memories)).collect();
        out.push_str(&format!("Subgroups: {}\n", groups.join(", ")));
    }
    out.push('\n');
    for h in &page.items {
        let tags: Vec<&str> = h.tags.iter().map(String::as_str).filter(|t| *t != tag).collect();
        out.push_str(&format!("#{} {}", h.id, h.mnemonic));
        if !tags.is_empty() {
            out.push_str(&format!(" [{}]", tags.join(", ")));
        }
        out.push_str(&format!(" ({} chars, {})", h.chars, h.updated_at.strftime("%Y-%m-%d")));
        if h.status == Status::Retired {
            out.push_str(" retired");
        }
        out.push('\n');
    }
    if let Some(next) = &page.next {
        out.push_str(&format!("\nMore: call `list` again with cursor {}\n", serde_json::to_string(next).unwrap_or_default()));
    }
    out
}

fn format_got(got: &[Got]) -> String {
    let mut out = String::new();
    for g in got {
        let Some(mem) = &g.memory else {
            out.push_str(&format!("[{}] not found\n\n", g.key));
            continue;
        };
        out.push_str(&format!("[{}] #{}\n", mem.mnemonic, mem.id));
        if let Some(from) = &g.forwarded_from {
            out.push_str(&format!("   (requested [{from}], which is retired and superseded by this)\n"));
        }
        out.push_str(&format!(
            "   created: {} | updated: {}\n",
            mem.created_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
            mem.updated_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
        ));
        out.push_str(&format_memory_body(mem, None));
    }
    out
}

/// Helper: look up a memory's tags by mnemonic. Returns None if not found.
/// Memorize `inputs` and their links in one transaction.
async fn memorize_all(app: &AppState, claims: &TokenClaims, inputs: &[MemorizeInput]) -> Result<String> {
    let (acl, username) = acl_from_claims(claims, &app.acl);
    let user_tag = username.map(|name| format!("@{name}"));
    let mut ops = Vec::new();
    let mut embedder = app.embedder.lock().await;
    for input in inputs {
        let mut tags = TriviaConfig::merge_tags(&app.config.memorize.tags, &input.tags);
        if let Some(t) = &user_tag
            && !tags.contains(t)
        {
            tags.push(t.clone());
        }
        // ACL: at least one tag must grant update
        if !acl.is_open() && !acl.check_update(&tags) {
            anyhow::bail!("access denied for {}: your permissions are [{acl}] which do not grant update access", input.mnemonic);
        }
        ops.push(Op::Memorize {
            mnemonic: input.mnemonic.clone(),
            content: input.content.clone(),
            embedding: embedder.embed(&input.mnemonic)?,
            tags,
            // Shared access gets no auto-merge and no neighbour report.
            auto_merge: acl.is_open(),
        });
        ops.extend(input.links.iter().map(|l| Op::Link {
            source: input.mnemonic.clone(),
            target: l.target.clone(),
            link_type: l.link_type.clone(),
            created_at: None,
        }));
    }
    drop(embedder);

    // ACL: an existing link target must grant update
    if !acl.is_open() {
        for l in inputs.iter().flat_map(|i| &i.links) {
            if let Some(tags) = memory_tags(&app.store, &l.target).await?
                && !acl.check_update(&tags)
            {
                anyhow::bail!("access denied for link target {}: your permissions are [{acl}] which do not grant update access", l.target);
            }
        }
    }

    let new_tags: Vec<String> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Memorize { tags, .. } => Some(tags.iter().cloned()),
            _ => None,
        })
        .flatten()
        .collect();
    let store = app.store.lock().await;
    let near = near_duplicate_tags(&store, &acl, &new_tags)?;
    let outcomes = store.apply(&ops)?;
    drop(store);
    let results = outcomes.iter().filter_map(|o| match o {
        Outcome::Memorized(r) => Some(r),
        _ => None,
    });
    let mut out = inputs
        .iter()
        .zip(results)
        .map(|(input, r)| format_memorize_response(input, r))
        .collect::<Vec<_>>()
        .join("\n\n");
    out.push_str(&format_near_tags(&near));
    Ok(out)
}

/// Existing tags each new tag in `tags` likely duplicates, limited to readable ones.
fn near_duplicate_tags(store: &MemoryStore, acl: &Acl, tags: &[String]) -> Result<Vec<NearTag>> {
    let mut near = store.near_duplicate_tags(tags)?;
    if !acl.is_open() {
        for n in &mut near {
            n.similar.retain(|tc| acl.check_read(std::slice::from_ref(&tc.tag)));
        }
        near.retain(|n| !n.similar.is_empty());
    }
    Ok(near)
}

fn format_near_tags(near: &[NearTag]) -> String {
    let mut out = String::new();
    for n in near {
        let similar: Vec<String> = n.similar.iter().map(|tc| format!("`{}` ({})", tc.tag, tc.count)).collect();
        out.push_str(&format!("\n\nNew tag `{}` resembles existing {}.", n.tag, similar.join(", ")));
    }
    if !near.is_empty() {
        out.push_str(" If they name the same thing, use the existing tag: `edit` with `add_tags`/`remove_tags`, or `rename-tag` to fold one into the other.");
    }
    out
}

async fn memory_tags(store: &Arc<Mutex<MemoryStore>>, mnemonic: &str) -> Result<Option<Vec<String>>> {
    let s = store.lock().await;
    match s.get_memory_by_mnemonic(mnemonic)? {
        Some(mem) => Ok(Some(mem.tags)),
        None => Ok(None),
    }
}

/// Build the MCP router with ACL enforcement.
pub fn build_mcp_router(
    store: Arc<Mutex<MemoryStore>>,
    embedder: Arc<Mutex<Embedder>>,
    config: TriviaConfig,
    acl: Arc<Acl>,
) -> McpRouter {
    let state = Arc::new(AppState { store, embedder, config, acl });
    build_router(state)
}

/// Serve MCP over stdio (no ACL restrictions).
pub async fn serve(store: MemoryStore, embedder: Embedder, config: TriviaConfig) -> Result<()> {
    let state = Arc::new(AppState {
        store: Arc::new(Mutex::new(store)),
        embedder: Arc::new(Mutex::new(embedder)),
        config,
        acl: Arc::new(Acl::open()),
    });

    let router = build_router(state);
    StdioTransport::new(router).run().await?;
    Ok(())
}

fn build_router(state: Arc<AppState>) -> McpRouter {
    let s = state.clone();
    let memorize = ToolBuilder::new("memorize")
        .description("Store a fact or context for later recall. Use a mnemonic (file path, concept, phrase) plus the content to remember. Good examples include \"project design\"; \"feedback on src/files/foo.rs\"; \"implementation of the Frobnicator Component\". You're looking to capture what the memory was about with the mnemonic rather than the content of the memory. Mnemonics that are very similar to existing ones may be auto-merged. The response will note nearby memories and warn about close collisions. Pass `links` to link the new memory in the same write; to save several at once, use `memorize_many`.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<MemorizeInput>| async move {
                let out = memorize_all(&app, &claims, std::slice::from_ref(&input)).await
                    .tool_context("memorize failed")?;
                Ok(CallToolResult::text(out))
            },
        )
        .build();

    let s = state.clone();
    let memorize_many = ToolBuilder::new("memorize_many")
        .description("Memorize several facts in one call, each with its own tags and links, all or nothing. Use it to save the findings of a research pass together. Links may target memories written earlier in the same call.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<MemorizeManyInput>| async move {
                let out = memorize_all(&app, &claims, &input.memories).await
                    .tool_context("memorize_many failed")?;
                Ok(CallToolResult::text(out))
            },
        )
        .build();

    let s = state.clone();
    let recall = ToolBuilder::new("recall")
        .description("Retrieve previously memorized facts by semantic similarity. Provide a natural language query describing what you're looking for. Use `full_text_search` alongside it to boost results that contain a specific keyword or phrase — this is useful when you know the exact term but want semantic ranking too. Use min_score to filter low-relevance results. Use exclude_tags to hide irrelevant categories. A tag filter also matches tags below it: `a/b` matches `a/b/c` and `a/b:c`. When a tag-filtered recall finds nothing, the response says how many memories each tag matches, suggests similar existing tags, and gives the unfiltered result count.")
        .read_only()
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<RecallInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                let embedding = app.embedder.lock().await.embed(&input.query)
                    .tool_context("embedding failed")?;
                let limit = input.limit.unwrap_or(5).clamp(1, 10);
                let opts = RecallOptions {
                    limit,
                    tags: input.tags.as_deref(),
                    fts_query: input.full_text_search.as_deref(),
                    exclude_tags: input.exclude_tags.as_deref(),
                    include_retired: input.include_retired,
                };
                let recalled = app.store.lock().await
                    .recall_with(&embedding, &opts)
                    .tool_context("recall failed")?;
                let mut memories = recalled.memories;
                let mut superseded = recalled.superseded;

                // ACL: post-filter by read access
                if !acl.is_open() {
                    memories.retain(|m| acl.check_read(&m.tags));
                    // Stubs name memories the caller may not read; drop them.
                    superseded.clear();
                }

                // Apply min_score: param > config > 0.0
                let min_score = input.min_score
                    .or(app.config.recall.min_score)
                    .unwrap_or(0.0);
                memories.retain(|m| m.score >= min_score);

                if memories.is_empty() && superseded.is_empty() {
                    if opts.tags.is_none_or(|t| t.is_empty()) {
                        return Ok(CallToolResult::text("No memories found."));
                    }
                    let readable = |tags: &[String]| acl.is_open() || acl.check_read(tags);
                    let why = app.store.lock().await
                        .explain_empty(&embedding, &opts, min_score, &readable)
                        .tool_context("recall failed")?;
                    return Ok(CallToolResult::text(format!("No memories found.\n{why}")));
                }

                let truncate = input.truncate.or(app.config.recall.body_max_chars);
                let mut output = format_memories(&memories, truncate);
                output.push_str(&format_superseded(&superseded));
                Ok(CallToolResult::text(output))
            },
        )
        .build();

    let s = state.clone();
    let rate = ToolBuilder::new("rate")
        .description("Rate previously recalled memories as useful or not useful. Call this after using recalled memories to improve future ranking. Accepts a single mnemonic or a batch of mnemonics. Silent on complete success; reports only not-found mnemonics.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<RateInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                // Merge single + batch mnemonics
                let mut all = input.mnemonics.unwrap_or_default();
                if let Some(single) = input.mnemonic {
                    if !all.contains(&single) {
                        all.insert(0, single);
                    }
                }
                if all.is_empty() {
                    return Err(anyhow::anyhow!("provide mnemonic or mnemonics"))
                        .tool_context("rate failed");
                }

                // ACL: each memory must grant update
                if !acl.is_open() {
                    for mn in &all {
                        if let Some(tags) = memory_tags(&app.store, mn).await
                            .tool_context("rate failed")? {
                            if !acl.check_update(&tags) {
                                return Err(anyhow::anyhow!(
                                    "access denied: your permissions are [{}] which do not grant update access", acl
                                )).tool_context("rate denied");
                            }
                        }
                    }
                }

                let not_found = app.store
                    .lock()
                    .await
                    .rate_batch(&all, input.useful)
                    .tool_context("rate failed")?;

                if not_found.is_empty() {
                    Ok(CallToolResult::text(String::new()))
                } else {
                    let msg = not_found.iter()
                        .map(|m| format!("Not found: {}", m))
                        .collect::<Vec<_>>()
                        .join("\n");
                    Ok(CallToolResult::text(msg))
                }
            },
        )
        .build();

    let s = state.clone();
    let link = ToolBuilder::new("link")
        .description("Create or remove (`remove: true`) a link between two memories, named by mnemonic or short id. Link types: \"related\" (topically connected), \"supersedes\" (source replaces target — to retire the target too, use `edit` with `retire`), \"derived_from\" (source was created based on target).")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<LinkInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                // ACL: both memories must grant update
                if !acl.is_open() {
                    for mn in [&input.source, &input.target] {
                        if let Some(tags) = memory_tags(&app.store, mn).await
                            .tool_context("link failed")? {
                            if !acl.check_update(&tags) {
                                return Err(anyhow::anyhow!(
                                    "access denied: your permissions are [{}] which do not grant update access", acl
                                )).tool_context("link denied");
                            }
                        }
                    }
                }

                let store = app.store.lock().await;
                if input.remove {
                    store.unlink(&input.source, &input.target, &input.link_type)
                        .tool_context("unlink failed")?;
                    return Ok(CallToolResult::text(format!(
                        "Unlinked: {} --[{}]--> {}",
                        input.source, input.link_type, input.target
                    )));
                }
                store.link(&input.source, &input.target, &input.link_type)
                    .tool_context("link failed")?;
                Ok(CallToolResult::text(format!(
                    "Linked: {} --[{}]--> {}",
                    input.source, input.link_type, input.target
                )))
            },
        )
        .build();

    let s = state.clone();
    let merge = ToolBuilder::new("merge")
        .description("Merge two memories: keep absorbs discard's content, tags, aliases and links. The discard memory is retired as superseded by keep. Use when two memories cover the same topic and should be one entry. Prefer `link` over merge when memories are related but distinct.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<MergeInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                // ACL: both memories must grant update
                if !acl.is_open() {
                    for mn in [&input.keep, &input.discard] {
                        if let Some(tags) = memory_tags(&app.store, mn).await
                            .tool_context("merge failed")? {
                            if !acl.check_update(&tags) {
                                return Err(anyhow::anyhow!(
                                    "access denied: your permissions are [{}] which do not grant update access", acl
                                )).tool_context("merge denied");
                            }
                        }
                    }
                }

                let embedding = app
                    .embedder
                    .lock()
                    .await
                    .embed(&input.keep)
                    .tool_context("embedding failed")?;
                app.store
                    .lock()
                    .await
                    .merge(&input.keep, &input.discard, &embedding)
                    .tool_context("merge failed")?;
                Ok(CallToolResult::text(format!(
                    "Merged: {} absorbed {}",
                    input.keep, input.discard
                )))
            },
        )
        .build();

    let s = state.clone();
    let export = ToolBuilder::new("export")
        .description("Export memories to a directory as markdown files with YAML frontmatter. Optionally filter by tags.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<ExportInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                let dir = std::path::Path::new(&input.directory);
                let tags = input.tags.as_deref();

                if acl.is_open() {
                    app.store.lock().await
                        .export(dir, tags)
                        .tool_context("export failed")?;
                } else {
                    // ACL: only export readable memories
                    let acl = acl.clone();
                    app.store.lock().await
                        .export_filtered(dir, tags, move |mem_tags| acl.check_read(mem_tags))
                        .tool_context("export failed")?;
                }

                Ok(CallToolResult::text(format!("Exported to: {}", input.directory)))
            },
        )
        .build();

    let s = state.clone();
    let import = ToolBuilder::new("import")
        .description("Import memories from a directory of markdown files with YAML frontmatter.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<ImportInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                // ACL: import is blocked in shared mode
                if !acl.is_open() {
                    return Err(anyhow::anyhow!("import is disabled in shared mode"))
                        .tool_context("import denied");
                }

                let dir = std::path::Path::new(&input.directory);
                let mut embedder = app.embedder.lock().await;
                let result = app
                    .store
                    .lock()
                    .await
                    .import(dir, &mut embedder)
                    .tool_context("import failed")?;
                Ok(CallToolResult::text(format!(
                    "Imported: {} created, {} updated, {} unchanged, {} skipped",
                    result.created, result.updated, result.unchanged, result.skipped.len()
                )))
            },
        )
        .build();

    let s = state.clone();
    let list_tags = ToolBuilder::new("list-tags")
        .description("List tags with the number of memories using each. Pass `prefix` to see one family (e.g. \"research/\"); to browse memories, use `list`.")
        .read_only()
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<ListTagsInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                let tags = app
                    .store
                    .lock()
                    .await
                    .list_tags(input.prefix.as_deref())
                    .tool_context("list-tags failed")?;

                // ACL: post-filter by read access
                let tags: Vec<_> = if acl.is_open() {
                    tags
                } else {
                    tags.into_iter()
                        .filter(|t| acl.tag_level(&t.tag) >= crate::acl::AccessLevel::Read)
                        .collect()
                };

                if tags.is_empty() {
                    return Ok(CallToolResult::text("No tags found."));
                }

                let mut output = String::new();
                for t in &tags {
                    output.push_str(&format!("{} ({} memories)\n", t.tag, t.count));
                }
                Ok(CallToolResult::text(output))
            },
        )
        .build();

    let s = state.clone();
    let list = ToolBuilder::new("list")
        .description("Browse memories without searching. With no tag: tag groups and counts only. With a tag: one page of headlines (short id, mnemonic, other tags, size) for memories carrying that tag or any tag below it, plus its subgroups. Use this to enumerate a topic instead of repeated `recall`s; then fetch the bodies you need with `get`.")
        .read_only()
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<ListInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                let opts = ListOptions {
                    tag: input.tag.as_deref(),
                    after: input.cursor.as_deref(),
                    limit: input.limit.unwrap_or(50).clamp(1, 200),
                    include_retired: input.include_retired,
                };
                let visible = |tags: &[String]| acl.is_open() || acl.check_read(tags);
                let page = app.store.lock().await
                    .list(&opts, &visible)
                    .tool_context("list failed")?;
                Ok(CallToolResult::text(format_list(&page, input.tag.as_deref())))
            },
        )
        .build();

    let s = state.clone();
    let get = ToolBuilder::new("get")
        .description("Fetch full memories by short id (from `list` or `recall`) or exact mnemonic. Use instead of `recall` when you already know which memory you want. A retired memory forwards to the memory that superseded it.")
        .read_only()
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<GetInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                if input.ids.is_empty() || input.ids.len() > 20 {
                    return Err(anyhow::anyhow!("provide 1 to 20 ids")).tool_context("get failed");
                }
                let mut got = app.store.lock().await
                    .get(&input.ids, input.include_retired)
                    .tool_context("get failed")?;
                if !acl.is_open() {
                    for g in &mut got {
                        if g.memory.as_ref().is_some_and(|m| !acl.check_read(&m.tags)) {
                            g.memory = None;
                            g.forwarded_from = None;
                        }
                    }
                }
                Ok(CallToolResult::text(format_got(&got)))
            },
        )
        .build();

    let s = state.clone();
    let edit = ToolBuilder::new("edit")
        .description("Edit an existing memory, named by mnemonic or short id: replace or append to its content, rename it, change tags or aliases, retire/restore it, or make it the root of a tag (`root_of`). All changes in one call apply together or not at all. Retire a memory that is wrong or replaced (`retire: {}` or `retire: {superseded_by: \"…\"}`): it disappears from recall and list, and lookups of it forward to its replacement. There is no delete. Renaming re-embeds the memory; each alias gets its own embedding for recall.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<EditInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                if input.new_mnemonic.is_none() && input.add_tags.is_empty() && input.remove_tags.is_empty()
                    && input.add_mnemonics.is_empty() && input.remove_mnemonics.is_empty()
                    && input.content.is_none() && input.append.is_none() && input.retire.is_none() && !input.restore
                    && input.root_of.is_none() {
                    return Err(anyhow::anyhow!("provide at least one of: content, append, new_mnemonic, add_tags, remove_tags, add_mnemonics, remove_mnemonics, retire, restore, root_of"))
                        .tool_context("edit failed");
                }
                if input.retire.is_some() && input.restore {
                    return Err(anyhow::anyhow!("retire and restore are exclusive")).tool_context("edit failed");
                }

                // ACL: memory's current tags (and a named successor's) must grant update
                let successor = input.retire.as_ref().and_then(|r| r.superseded_by.as_deref());
                if !acl.is_open() {
                    for mn in std::iter::once(input.mnemonic.as_str()).chain(successor) {
                        if let Some(tags) = memory_tags(&app.store, mn).await
                            .tool_context("edit failed")? {
                            if !acl.check_update(&tags) {
                                return Err(anyhow::anyhow!(
                                    "access denied: your permissions are [{}] which do not grant update access",
                                    acl
                                )).tool_context("edit denied");
                            }
                        }
                    }
                }

                let title = app.store.lock().await
                    .get_memory_by_mnemonic(&input.mnemonic)
                    .tool_context("edit failed")?
                    .map(|m| m.mnemonic)
                    .ok_or_else(|| anyhow::anyhow!("memory not found: {}", input.mnemonic))
                    .tool_context("edit failed")?;
                let after = input.new_mnemonic.clone().unwrap_or_else(|| title.clone());

                let mut embedder = app.embedder.lock().await;
                let mut ops = Vec::new();
                if let Some(content) = &input.content {
                    ops.push(Op::SetContent { target: title.clone(), content: content.clone() });
                }
                if let Some(text) = &input.append {
                    ops.push(Op::Append { target: title.clone(), text: text.clone() });
                }
                if !input.add_tags.is_empty() || !input.remove_tags.is_empty() {
                    ops.push(Op::Tags { target: title.clone(), add: input.add_tags.clone(), remove: input.remove_tags.clone() });
                }
                if let Some(new_title) = &input.new_mnemonic {
                    let embedding = embedder.embed(new_title).tool_context("embedding failed")?;
                    ops.push(Op::Rename { target: title.clone(), new_title: new_title.clone(), embedding });
                }
                for text in &input.add_mnemonics {
                    let embedding = embedder.embed(text).tool_context("embedding failed")?;
                    ops.push(Op::AddAlias { target: after.clone(), text: text.clone(), embedding });
                }
                for text in &input.remove_mnemonics {
                    ops.push(Op::RemoveAlias { target: after.clone(), text: text.clone() });
                }
                if let Some(retire) = &input.retire {
                    ops.push(Op::Retire { target: after.clone(), superseded_by: retire.superseded_by.clone() });
                }
                if input.restore {
                    let embedding = embedder.embed(&after).tool_context("embedding failed")?;
                    ops.push(Op::Restore { target: after.clone(), embedding });
                }
                if let Some(tag) = &input.root_of {
                    ops.push(Op::SetRoot { target: after.clone(), tag: (!tag.is_empty()).then(|| tag.clone()) });
                }
                drop(embedder);

                let store = app.store.lock().await;
                let near = near_duplicate_tags(&store, &acl, &input.add_tags).tool_context("edit failed")?;
                let result = store.edit(&title, &after, &ops).tool_context("edit failed")?;
                drop(store);

                let mut output = if let Some(retire) = &input.retire {
                    match &retire.superseded_by {
                        Some(s) => format!("Retired: \"{}\" (superseded by \"{s}\")", result.new_mnemonic),
                        None => format!("Retired: \"{}\"", result.new_mnemonic),
                    }
                } else if input.restore {
                    format!("Restored: \"{}\"", result.new_mnemonic)
                } else if result.re_embedded {
                    format!("Renamed: \"{}\" -> \"{}\"", result.old_mnemonic, result.new_mnemonic)
                } else {
                    format!("Updated: \"{}\"", result.old_mnemonic)
                };
                if !result.tags.is_empty() {
                    output.push_str(&format!("\nTags: [{}]", result.tags.join(", ")));
                }
                if result.mnemonics.len() > 1 {
                    output.push_str(&format!("\nMnemonics: [{}]", result.mnemonics.join(", ")));
                }
                match input.root_of.as_deref() {
                    Some("") => output.push_str("\nNo longer a tag root"),
                    Some(tag) => output.push_str(&format!("\nRoot of tag: {tag}")),
                    None => {}
                }
                output.push_str(&format_near_tags(&near));
                Ok(CallToolResult::text(output))
            },
        )
        .build();

    let s = state.clone();
    let rename_tag = ToolBuilder::new("rename-tag")
        .description("Rename a tag, and every tag below it (`a` moves `a/b` and `a:c` too), across all memories, retired ones included. A root of the tag moves with it. Use it to fold a duplicate tag into the one in use. No re-embedding needed.")
        .extractor_handler(
            s,
            |State(app): State<Arc<AppState>>,
             Extension(claims): Extension<TokenClaims>,
             Json(input): Json<RenameTagInput>| async move {
                let (acl, _username) = acl_from_claims(&claims, &app.acl);
                // ACL: both old and new tag must grant update
                if !acl.is_open() {
                    if acl.tag_level(&input.old_tag) < crate::acl::AccessLevel::Update {
                        return Err(anyhow::anyhow!(
                            "access denied: your permissions are [{}] which do not grant update access",
                            acl
                        )).tool_context("rename-tag denied");
                    }
                    if acl.tag_level(&input.new_tag) < crate::acl::AccessLevel::Update {
                        return Err(anyhow::anyhow!(
                            "access denied: your permissions are [{}] which do not grant update access",
                            acl
                        )).tool_context("rename-tag denied");
                    }
                }

                let count = app.store.lock().await
                    .rename_tag(&input.old_tag, &input.new_tag)
                    .tool_context("rename-tag failed")?;
                Ok(CallToolResult::text(format!(
                    "Renamed tag \"{}\" -> \"{}\" across {count} memories",
                    input.old_tag, input.new_tag
                )))
            },
        )
        .build();

    // Default TokenClaims for stdio/test (no HTTP middleware).
    // For HTTP, the auth middleware inserts per-request claims which override this.
    let default_claims = crate::auth_middleware::default_claims(&state.acl);

    McpRouter::new()
        .server_info("trivia", "0.1.0")
        .instructions("Semantic memory store. Memories are keyed by a short mnemonic (a concept name, file path, or phrase) and hold longer-form content. The mnemonic is what gets embedded for vector search; content is searched via full-text keyword match.\n\nTypical workflow: `recall` before starting work to load relevant context, `memorize` to save new facts, `rate` results after using them so ranking improves over time. Very similar mnemonics are auto-merged on memorize (distance < 0.15) and auto-linked (distance < 0.30).\n\n`recall` is a ranked search capped at 10 results. To enumerate a tag, use `list` (headlines, paginated); to read memories you already know, use `get` with their short ids (`#a1b2c3`, shown by list and recall). Any tool that takes a mnemonic also accepts a short id.\n\nWhen a memory is wrong or replaced, retire it with `edit` (`retire: {superseded_by: …}`); recall then hides it and points to its replacement. Use `edit` to rename mnemonics that collide in recall, or to replace or append to content. Use `merge` when two memories cover the same topic. Use `link` to create (or remove) explicit relationships between distinct memories; when the links are known at write time, pass them to `memorize` instead, and save several memories at once with `memorize_many`. A memory made the root of a tag (`edit` with `root_of`) gets a `derived_from` link from every memory with that tag.\n\nMemories can have multiple mnemonic aliases via `edit`'s `add_mnemonics`/`remove_mnemonics` parameters. Each alias gets its own embedding vector, increasing recall surface area when different phrasings are used.")
        .with_state(default_claims)
        .tool(memorize)
        .tool(memorize_many)
        .tool(recall)
        .tool(list)
        .tool(get)
        .tool(rate)
        .tool(link)
        .tool(merge)
        .tool(edit)
        .tool(rename_tag)
        .tool(export)
        .tool(import)
        .tool(list_tags)
}

#[cfg(test)]
mod tests {
    use schemars::schema_for;
    use tower_mcp::NoParams;

    #[test]
    fn no_params_schema_is_valid_mcp_object() {
        let schema = schema_for!(NoParams);
        let value = serde_json::to_value(&schema).unwrap();
        assert_eq!(value["type"], "object");
        // MCP requires "type": "object", not "type": "null"
        assert_ne!(value["type"], "null");
    }
}
