use std::collections::HashSet;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use trivia_core::flags::FLAGS;
use trivia_core::{
    Embedder, FlagArg, Flags, ImportOptions, ListOptions, MemoryStore, Op, Status, TriviaConfig, UserConfig,
};

use trivia_cli::{acl, mcp, www};

#[derive(Parser)]
#[command(name = "trivia", about = "Semantic memory store")]
struct Cli {
    /// Turn a feature flag on, or off with `NAME=false`; overrides
    /// `TRIVIA_FLAG_<NAME>` and the user config file
    #[arg(long = "flag", value_name = "NAME[=BOOL]")]
    flags: Vec<FlagArg>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Store a fact or context for later recall
    Memorize {
        /// Short identifier (file path, concept, phrase)
        mnemonic: String,
        /// The fact or context to remember
        content: String,
        /// Categorization tags
        #[arg(long, short)]
        tag: Vec<String>,
        /// Link to this memory (mnemonic or short id), in the same write
        #[arg(long)]
        link: Vec<String>,
        /// Type of the `--link` links
        #[arg(long, default_value = "derived_from")]
        link_type: String,
    },
    /// Retrieve memories by semantic similarity
    Recall {
        /// Natural language search query
        query: String,
        /// Maximum number of results
        #[arg(long, short, default_value_t = 5)]
        limit: usize,
        /// Filter by tag; also matches tags below it (`a/b` matches `a/b/c`)
        #[arg(long, short)]
        tag: Vec<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a link between two memories
    Link {
        /// Mnemonic of the source memory
        source: String,
        /// Mnemonic of the target memory
        target: String,
        /// Type of link: related, supersedes, derived_from
        #[arg(long, short = 't', default_value = "related")]
        link_type: String,
    },
    /// Remove a link between two memories
    Unlink {
        /// Mnemonic of the source memory
        source: String,
        /// Mnemonic of the target memory
        target: String,
        /// Type of link: related, supersedes, derived_from
        #[arg(long, short = 't', default_value = "related")]
        link_type: String,
    },
    /// Retire a memory: hidden from recall and list, links and aliases kept
    Retire {
        /// Mnemonic or short id
        mnemonic: String,
        /// Mnemonic or short id of the memory that replaces it
        #[arg(long)]
        superseded_by: Option<String>,
    },
    /// Restore a retired memory
    Restore {
        /// Mnemonic or short id
        mnemonic: String,
    },
    /// Make a memory the root of a tag: memories with the tag, or a tag below
    /// it, are linked `derived_from` it
    Root {
        /// Mnemonic or short id
        mnemonic: String,
        /// Tag; omit to stop the memory being a root
        tag: Option<String>,
    },
    /// Permanently delete retired memories that nothing links to
    Gc {
        /// Only those retired at least this many days ago
        #[arg(long, default_value_t = 30)]
        older_than: u32,
    },
    /// Browse memories: tag groups, or a page of one tag's memories
    List {
        /// Tag to list (includes tags below it); "*" for all; omit for groups
        tag: Option<String>,
        /// Cursor: last mnemonic of the previous page
        #[arg(long)]
        after: Option<String>,
        #[arg(long, short, default_value_t = 50)]
        limit: usize,
        /// Include retired memories
        #[arg(long)]
        retired: bool,
    },
    /// Print memories by short id or mnemonic
    Get {
        ids: Vec<String>,
        /// Show a retired memory instead of its successor
        #[arg(long)]
        retired: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show all links for a memory
    Links {
        /// Mnemonic to show links for
        mnemonic: String,
    },
    /// Merge two memories: keep absorbs discard
    Merge {
        /// Mnemonic of the memory to keep
        keep: String,
        /// Mnemonic of the memory to absorb and delete
        discard: String,
    },
    /// Rate a memory as useful or not useful
    Rate {
        /// Mnemonic of the memory to rate
        mnemonic: String,
        /// Mark as useful
        #[arg(long, group = "rating")]
        useful: bool,
        /// Mark as not useful
        #[arg(long, group = "rating")]
        not_useful: bool,
    },
    /// Export memories to a directory as markdown files
    Export {
        /// Target directory
        directory: String,
        /// Only export memories with these tags
        #[arg(long, short)]
        tag: Vec<String>,
    },
    /// Import memories from a directory of markdown files
    Import {
        /// Source directory
        directory: String,
        /// Retire in-scope memories that have no file
        #[arg(long)]
        prune: bool,
        /// Scope for --prune: memories with any of these tags (default: all)
        #[arg(long, short)]
        tag: Vec<String>,
        /// Print the plan without changing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// List feature flags with their values and where each was set
    Flags,
    /// Start MCP server (stdin/stdout JSON-RPC)
    Mcp,
    /// Start web UI server
    Www {
        /// Tag-based ACL for shared MCP access (e.g. 'project:update,*:read')
        #[arg(long)]
        share: Option<String>,
    },
    /// List all unique tags with memory counts
    ListTags {
        /// Only tags starting with this prefix
        prefix: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Add an alias mnemonic to a memory
    AddMnemonic {
        /// Title (primary mnemonic) of the memory
        title: String,
        /// Alias text to add
        alias: String,
    },
    /// Remove an alias mnemonic from a memory
    RemoveMnemonic {
        /// Title (primary mnemonic) of the memory
        title: String,
        /// Alias text to remove
        alias: String,
    },
    /// Find and interactively merge similar memories
    Automerge {
        /// Max L2 distance to suggest as merge candidates
        #[arg(long, short, default_value_t = 0.25)]
        threshold: f64,
        /// Show candidates without prompting
        #[arg(long)]
        dry_run: bool,
    },
    /// Extract memories from the part of a Claude Code session transcript not yet ingested
    Ingest {
        /// Session id; the watermark and lock are kept per session
        #[arg(long, required_unless_present = "hook")]
        session_id: Option<String>,
        /// Read session_id, transcript_path and cwd from Claude Code hook JSON on stdin
        #[arg(long)]
        hook: bool,
        /// Transcript JSONL (default: ~/.claude/projects/*/<session-id>.jsonl)
        #[arg(long)]
        transcript: Option<PathBuf>,
        /// Only entries after this RFC 3339 time (default: the session's watermark)
        #[arg(long)]
        since: Option<String>,
        /// Only entries up to this RFC 3339 time (default: now)
        #[arg(long)]
        until: Option<String>,
        /// Extraction command; gets the prompt and transcript on stdin, prints a JSON array
        #[arg(long, default_value = trivia_cli::ingest::DEFAULT_SHELL)]
        shell: String,
        /// Replace the built-in extraction prompt
        #[arg(long)]
        prompt_file: Option<PathBuf>,
        /// Directory the session ran in, for the `project:` tag (default: current directory)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Extra tags for every memory
        #[arg(long, short)]
        tag: Vec<String>,
        /// Print candidates without writing them or moving the watermark
        #[arg(long)]
        dry_run: bool,
        /// Wait until no ingest of this session has been requested for this long
        /// (e.g. `10m`); a request while waiting restarts the wait
        #[arg(long, default_value = "0s")]
        debounce: jiff::SignedDuration,
    },
    /// Manage users, providers, and identity links
    Admin {
        #[command(subcommand)]
        command: AdminCommand,
    },
}

#[derive(Subcommand)]
enum AdminCommand {
    /// Add a user
    AddUser {
        /// Username
        username: String,
        /// ACL spec (e.g. '*:update', 'project:read,*:none')
        #[arg(long, default_value = "*:none")]
        acl: String,
    },
    /// Remove a user
    RemoveUser {
        /// Username
        username: String,
    },
    /// List all users
    ListUsers,
    /// Add an OAuth provider
    AddProvider {
        /// Provider name (e.g. 'github')
        name: String,
        /// Provider type
        #[arg(long = "type")]
        provider_type: String,
        /// OAuth client ID
        #[arg(long)]
        client_id: String,
        /// OAuth client secret
        #[arg(long)]
        client_secret: String,
    },
    /// Remove an OAuth provider
    RemoveProvider {
        /// Provider name
        name: String,
    },
    /// List all OAuth providers
    ListProviders,
    /// Link a user identity to an OAuth provider
    LinkIdentity {
        /// Username
        username: String,
        /// Provider name
        #[arg(long)]
        provider: String,
        /// Provider username (e.g. GitHub login)
        #[arg(long)]
        provider_username: String,
        /// Provider user ID (stable, numeric). If omitted, uses provider_username.
        #[arg(long)]
        provider_user_id: Option<String>,
    },
}

fn db_path(config: &TriviaConfig) -> PathBuf {
    if let Ok(path) = std::env::var("TRIVIA_DB") {
        PathBuf::from(path)
    } else if let Some(ref db) = config.database {
        PathBuf::from(db)
    } else {
        dirs::home_dir()
            .expect("could not determine home directory")
            .join(".claude")
            .join("trivia.db")
    }
}

fn load_config() -> TriviaConfig {
    let start = std::env::var("CLAUDE_PLUGIN_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().unwrap_or_default());
    TriviaConfig::discover(&start)
        .map(|(c, _)| c)
        .unwrap_or_default()
}

/// Returns `trivia/config.toml` in `$XDG_CONFIG_HOME` or `~/.config`, or in
/// `%APPDATA%` on Windows.
fn user_config_path() -> Option<PathBuf> {
    // `dirs::config_dir` is `~/Library/Application Support` on macOS.
    let dir = if cfg!(windows) {
        dirs::config_dir()
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| dirs::home_dir().map(|home| home.join(".config")))
    };
    dir.map(|d| d.join("trivia").join("config.toml"))
}

fn load_flags(cli: &[FlagArg]) -> Result<Flags> {
    let user = user_config_path().map_or_else(|| Ok(UserConfig::default()), |p| UserConfig::load(&p))?;
    let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
    let flags = Flags::resolve(FLAGS, cli, env, &user.flags)?;
    for name in &flags.unknown {
        eprintln!("warning: ignoring unknown flag `{name}`");
    }
    Ok(flags)
}

fn print_flags(flags: &Flags) {
    if flags.resolved.is_empty() {
        println!("No flags defined.");
    }
    for r in &flags.resolved {
        println!("{} = {} ({})\n   {}", r.flag.name, r.enabled, r.source, r.flag.description);
    }
}

/// `trivia ingest`, kept apart from `main` so a debounced wait loads no model
/// and opens no database until it ingests.
fn ingest(command: Command, config: &TriviaConfig) -> Result<()> {
    let Command::Ingest {
        mut session_id,
        hook,
        mut transcript,
        since,
        until,
        shell,
        prompt_file,
        mut cwd,
        tag,
        dry_run,
        debounce,
    } = command
    else {
        unreachable!()
    };
    if hook {
        let input: serde_json::Value = serde_json::from_reader(io::stdin())?;
        let field = |k: &str| input.get(k).and_then(|v| v.as_str()).map(str::to_string);
        session_id = session_id.or(field("session_id"));
        transcript = transcript.or(field("transcript_path").map(PathBuf::from));
        cwd = cwd.or(field("cwd").map(PathBuf::from));
    }
    let session_id = session_id.ok_or_else(|| anyhow::anyhow!("no session_id in hook input"))?;
    let cwd = cwd.map_or_else(std::env::current_dir, Ok)?;
    let mut tags = vec!["source:bivious".to_string()];
    tags.extend(trivia_cli::ingest::project_tag(&cwd));
    let tags = TriviaConfig::merge_tags(&config.memorize.tags, &[tags, tag].concat());
    let opts = trivia_cli::ingest::Options {
        session_id,
        transcript,
        since,
        until,
        shell,
        prompt_file,
        tags,
        dry_run,
        debounce: debounce.try_into().map_err(|_| anyhow::anyhow!("--debounce must not be negative"))?,
    };
    trivia_cli::ingest::run(opts, || {
        let mut store = MemoryStore::new(&db_path(config))?;
        if !config.recall.tags.is_empty() {
            store.set_boost_tags(config.recall.tags.clone());
        }
        Ok((store, Embedder::new()?))
    })
}

fn main() -> Result<()> {
    let mut config = load_config();

    // Auto-detect: if stdin is not a TTY and no args, run MCP server
    if !io::stdin().is_terminal() && std::env::args().count() == 1 {
        config.flags = load_flags(&[])?;
        let mut store = MemoryStore::new(&db_path(&config))?;
        if !config.recall.tags.is_empty() {
            store.set_boost_tags(config.recall.tags.clone());
        }
        let embedder = Embedder::new()?;
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(mcp::serve(store, embedder, config));
    }

    let cli = Cli::parse();
    config.flags = load_flags(&cli.flags)?;
    match cli.command {
        Command::Ingest { .. } => return ingest(cli.command, &config),
        Command::Flags => {
            print_flags(&config.flags);
            return Ok(());
        }
        _ => {}
    }
    let mut store = MemoryStore::new(&db_path(&config))?;
    if !config.recall.tags.is_empty() {
        store.set_boost_tags(config.recall.tags.clone());
    }
    let mut embedder = Embedder::new()?;

    match cli.command {
        Command::Memorize {
            mnemonic,
            content,
            tag,
            link,
            link_type,
        } => {
            let tags = TriviaConfig::merge_tags(&config.memorize.tags, &tag);
            let embedding = embedder.embed(&mnemonic)?;
            let mut ops = vec![Op::Memorize {
                mnemonic: mnemonic.clone(),
                content,
                tags,
                embedding,
                auto_merge: true,
            }];
            ops.extend(link.into_iter().map(|target| Op::Link {
                source: mnemonic.clone(),
                target,
                link_type: link_type.clone(),
                created_at: None,
            }));
            store.apply(&ops)?;
            eprintln!("Memorized: {mnemonic}");
        }
        Command::Ingest { .. } | Command::Flags => unreachable!("handled before the embedder loads"),
        Command::Recall {
            query,
            limit,
            tag,
            json,
        } => {
            let embedding = embedder.embed(&query)?;
            let tags = if tag.is_empty() {
                None
            } else {
                Some(tag.as_slice())
            };
            let memories = store.recall(&embedding, limit, tags, None, None)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&memories)?);
            } else if memories.is_empty() {
                println!("No memories found.");
                if let Some(tags) = tags {
                    let opts = trivia_core::RecallOptions { limit, tags: Some(tags), ..Default::default() };
                    println!("{}", store.explain_empty(&embedding, &opts, f64::MIN, &|_| true)?);
                }
            } else {
                for (i, mem) in memories.iter().enumerate() {
                    println!(
                        "{}. [{}] #{} (score: {:.4})",
                        i + 1,
                        mem.mnemonic,
                        mem.id,
                        mem.score,
                    );
                    println!(
                        "   created: {} | updated: {} | recalled: {} times",
                        mem.created_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
                        mem.updated_at.strftime("%Y-%m-%dT%H:%M:%SZ"),
                        mem.recall_count,
                    );
                    if !mem.tags.is_empty() {
                        println!("   tags: {}", mem.tags.join(", "));
                    }
                    if mem.mnemonics.len() > 1 {
                        let aliases: Vec<&str> = mem.mnemonics.iter()
                            .filter(|m| m.as_str() != mem.mnemonic)
                            .map(|m| m.as_str())
                            .collect();
                        if !aliases.is_empty() {
                            println!("   aliases: {}", aliases.join(", "));
                        }
                    }
                    if !mem.links.is_empty() {
                        let link_strs: Vec<String> = mem
                            .links
                            .iter()
                            .map(|l| {
                                let other = if l.source_mnemonic == mem.mnemonic {
                                    &l.target_mnemonic
                                } else {
                                    &l.source_mnemonic
                                };
                                format!("{} ({})", other, l.link_type)
                            })
                            .collect();
                        println!("   links: {}", link_strs.join(", "));
                    }
                    println!();
                    println!("{}", mem.content);
                    println!();
                }
            }
        }
        Command::Rate {
            mnemonic,
            useful,
            not_useful,
        } => {
            if !useful && !not_useful {
                anyhow::bail!("specify --useful or --not-useful");
            }
            store.rate(&mnemonic, useful)?;
            let label = if useful { "useful" } else { "not useful" };
            eprintln!("Rated {mnemonic} as {label}");
        }
        Command::Link {
            source,
            target,
            link_type,
        } => {
            store.link(&source, &target, &link_type)?;
            println!("Linked: {} --[{}]--> {}", source, link_type, target);
        }
        Command::Merge { keep, discard } => {
            let embedding = embedder.embed(&keep)?;
            store.merge(&keep, &discard, &embedding)?;
            eprintln!("Merged: {keep} absorbed {discard}");
        }
        Command::Links { mnemonic } => {
            let links = store.get_links(&mnemonic)?;
            if links.is_empty() {
                println!("No links found for: {mnemonic}");
            } else {
                for link in &links {
                    println!(
                        "{} --[{}]--> {}",
                        link.source_mnemonic, link.link_type, link.target_mnemonic
                    );
                }
            }
        }
        Command::Export { directory, tag } => {
            let dir = std::path::Path::new(&directory);
            let merged = TriviaConfig::merge_tags(&config.export.tags, &tag);
            let tags = if merged.is_empty() {
                None
            } else {
                Some(merged.as_slice())
            };
            store.export(dir, tags)?;
            eprintln!("Exported to: {directory}");
        }
        Command::Import { directory, prune, tag, dry_run } => {
            let dir = std::path::Path::new(&directory);
            let opts = ImportOptions { prune, tags: tag, dry_run };
            let result = store.import_with(dir, &mut embedder, &opts)?;
            for path in &result.skipped {
                eprintln!("Skipped (no trivia frontmatter): {}", path.display());
            }
            if dry_run {
                for line in &result.plan {
                    println!("{line}");
                }
            }
            eprintln!(
                "{}: {} created, {} updated, {} unchanged, {} retired, {} skipped",
                if dry_run { "Would import" } else { "Imported" },
                result.created, result.updated, result.unchanged, result.retired.len(), result.skipped.len()
            );
        }
        Command::Unlink { source, target, link_type } => {
            store.unlink(&source, &target, &link_type)?;
            println!("Unlinked: {} --[{}]--> {}", source, link_type, target);
        }
        Command::Retire { mnemonic, superseded_by } => {
            store.retire(&mnemonic, superseded_by.as_deref())?;
            eprintln!("Retired: {mnemonic}");
        }
        Command::Root { mnemonic, tag } => {
            store.set_root(&mnemonic, tag.as_deref())?;
        }
        Command::Restore { mnemonic } => {
            let title = store
                .get_memory_by_mnemonic(&mnemonic)?
                .ok_or_else(|| anyhow::anyhow!("memory not found: {mnemonic}"))?
                .mnemonic;
            store.restore(&mnemonic, &embedder.embed(&title)?)?;
            eprintln!("Restored: {title}");
        }
        Command::Gc { older_than } => {
            let purged = store.gc(older_than)?;
            for title in &purged {
                println!("{title}");
            }
            eprintln!("Purged {} retired memories.", purged.len());
        }
        Command::List { tag, after, limit, retired } => {
            let opts = ListOptions {
                tag: tag.as_deref(),
                after: after.as_deref(),
                limit,
                include_retired: retired,
            };
            let page = store.list(&opts, &|_| true)?;
            for g in &page.groups {
                println!("{} ({} memories, {} subtags)", g.tag, g.memories, g.subtags);
            }
            for h in &page.items {
                let mark = if h.status == Status::Retired { " (retired)" } else { "" };
                println!("#{}\t{}\t[{}]{mark}", h.id, h.mnemonic, h.tags.join(", "));
            }
            if let Some(next) = page.next {
                eprintln!("more: --after {}", serde_json::to_string(&next)?);
            }
        }
        Command::Get { ids, retired, json } => {
            let got = store.get(&ids, retired)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&got)?);
            } else {
                for g in &got {
                    match &g.memory {
                        None => println!("[{}] not found\n", g.key),
                        Some(m) => {
                            println!("[{}] #{}", m.mnemonic, m.id);
                            if let Some(from) = &g.forwarded_from {
                                println!("   (forwarded from retired [{from}])");
                            }
                            if !m.tags.is_empty() {
                                println!("   tags: {}", m.tags.join(", "));
                            }
                            println!("\n{}\n", m.content);
                        }
                    }
                }
            }
        }
        Command::Mcp => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(mcp::serve(store, embedder, config))?;
        }
        Command::Www { share } => {
            let bind_addr = std::env::var("BIND_ADDR")
                .unwrap_or_else(|_| "127.0.0.1:3000".to_string());
            let base_path = www::normalize_base_path(
                &std::env::var("TRIVIA_BASE_PATH").unwrap_or_default(),
            );
            let acl = match share {
                Some(spec) => acl::Acl::parse(&spec)?,
                None => acl::Acl::closed(),
            };
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(www::serve(store, embedder, &bind_addr, &base_path, config, acl))?;
        }
        Command::ListTags { prefix, json } => {
            let tags = store.list_tags(prefix.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tags)?);
            } else if tags.is_empty() {
                println!("No tags found.");
            } else {
                for t in &tags {
                    println!("{} ({} memories)", t.tag, t.count);
                }
            }
        }
        Command::AddMnemonic { title, alias } => {
            let embedding = embedder.embed(&alias)?;
            store.add_mnemonic(&title, &alias, &embedding)?;
            eprintln!("Added mnemonic alias \"{alias}\" to \"{title}\"");
        }
        Command::RemoveMnemonic { title, alias } => {
            store.remove_mnemonic(&title, &alias)?;
            eprintln!("Removed mnemonic alias \"{alias}\" from \"{title}\"");
        }
        Command::Automerge {
            threshold,
            dry_run,
        } => {
            // ANSI codes
            const BOLD: &str = "\x1b[1m";
            const DIM: &str = "\x1b[2m";
            const RESET: &str = "\x1b[0m";
            const GREEN: &str = "\x1b[32m";
            const RED: &str = "\x1b[31m";
            const YELLOW: &str = "\x1b[33m";
            const CYAN: &str = "\x1b[36m";

            let truncate = |s: &str, max: usize| -> String {
                if s.len() <= max {
                    s.to_string()
                } else {
                    format!("{}{DIM}...{RESET}", &s[..max])
                }
            };

            let summaries = store.list_all_summaries()?;
            let mut discarded: HashSet<String> = HashSet::new();
            let mut merged_count = 0;
            let stdin = io::stdin();

            for summary in &summaries {
                if discarded.contains(&summary.mnemonic) {
                    continue;
                }

                let content_embedding = embedder.embed(&summary.content)?;

                let mut exclude = discarded.clone();
                exclude.insert(summary.mnemonic.clone());

                let candidates =
                    store.find_merge_candidates(&content_embedding, threshold, &exclude, 1)?;

                let candidate = match candidates.first() {
                    Some(c) => c,
                    None => continue,
                };

                eprintln!(
                    "\n{DIM}───────────────────────────────────────{RESET} {YELLOW}d={:.4}{RESET}",
                    candidate.distance,
                );
                // Keep side
                eprintln!(
                    "  {GREEN}{BOLD}keep{RESET}    {BOLD}{}{RESET}",
                    summary.mnemonic,
                );
                eprintln!("          {}", truncate(&summary.content, 200));
                if !summary.tags.is_empty() {
                    eprintln!("          {DIM}tags: {}{RESET}", summary.tags.join(", "));
                }
                // Discard side
                eprintln!(
                    "  {RED}{BOLD}discard{RESET} {BOLD}{}{RESET}",
                    candidate.mnemonic,
                );
                eprintln!("          {}", truncate(&candidate.content, 200));
                if !candidate.tags.is_empty() {
                    eprintln!("          {DIM}tags: {}{RESET}", candidate.tags.join(", "));
                }

                if dry_run {
                    continue;
                }

                eprint!(
                    "\n  {CYAN}{BOLD}[y]{RESET} merge  {CYAN}{BOLD}[s]{RESET} swap & merge  {CYAN}{BOLD}[l]{RESET} link  {CYAN}{BOLD}[n]{RESET} skip  {CYAN}{BOLD}[q]{RESET} quit  "
                );
                io::stderr().flush()?;

                let mut input = String::new();
                stdin.lock().read_line(&mut input)?;
                let choice = input.trim().to_lowercase();

                match choice.as_str() {
                    "y" | "yes" => {
                        let emb = embedder.embed(&summary.mnemonic)?;
                        store.merge(&summary.mnemonic, &candidate.mnemonic, &emb)?;
                        discarded.insert(candidate.mnemonic.clone());
                        merged_count += 1;
                        eprintln!("  {GREEN}Merged: {BOLD}{}{RESET}{GREEN} absorbed {}{RESET}", summary.mnemonic, candidate.mnemonic);
                    }
                    "s" | "swap" => {
                        let emb = embedder.embed(&candidate.mnemonic)?;
                        store.merge(&candidate.mnemonic, &summary.mnemonic, &emb)?;
                        discarded.insert(summary.mnemonic.clone());
                        merged_count += 1;
                        eprintln!("  {GREEN}Merged: {BOLD}{}{RESET}{GREEN} absorbed {}{RESET}", candidate.mnemonic, summary.mnemonic);
                    }
                    "l" | "link" => {
                        store.link(&summary.mnemonic, &candidate.mnemonic, "related")?;
                        eprintln!("  Linked: {} \u{2194} {}", summary.mnemonic, candidate.mnemonic);
                    }
                    "q" | "quit" => {
                        eprintln!("  {DIM}Quitting.{RESET}");
                        break;
                    }
                    _ => {
                        eprintln!("  {DIM}Skipped.{RESET}");
                    }
                }
            }

            eprintln!("\n{BOLD}{merged_count}{RESET} memories merged.");
        }
        Command::Admin { command: admin_cmd } => {
            match admin_cmd {
                AdminCommand::AddUser { username, acl: acl_spec } => {
                    // Validate the ACL spec parses
                    acl::Acl::parse(&acl_spec)?;
                    let user = store.create_user(&username, &acl_spec)?;
                    eprintln!("Created user: {} (acl: {})", user.username, user.acl);
                }
                AdminCommand::RemoveUser { username } => {
                    if store.delete_user(&username)? {
                        eprintln!("Removed user: {username}");
                    } else {
                        eprintln!("User not found: {username}");
                    }
                }
                AdminCommand::ListUsers => {
                    let users = store.list_users()?;
                    if users.is_empty() {
                        println!("No users.");
                    } else {
                        for u in &users {
                            println!("{} (acl: {})", u.username, u.acl);
                        }
                    }
                }
                AdminCommand::AddProvider {
                    name,
                    provider_type,
                    client_id,
                    client_secret,
                } => {
                    let prov = store.create_provider(&name, &provider_type, &client_id, &client_secret)?;
                    eprintln!("Created provider: {} (type: {})", prov.name, prov.provider_type);
                }
                AdminCommand::RemoveProvider { name } => {
                    if store.delete_provider(&name)? {
                        eprintln!("Removed provider: {name}");
                    } else {
                        eprintln!("Provider not found: {name}");
                    }
                }
                AdminCommand::ListProviders => {
                    let providers = store.list_providers()?;
                    if providers.is_empty() {
                        println!("No providers.");
                    } else {
                        for p in &providers {
                            let status = if p.enabled { "enabled" } else { "disabled" };
                            println!("{} (type: {}, {})", p.name, p.provider_type, status);
                        }
                    }
                }
                AdminCommand::LinkIdentity {
                    username,
                    provider,
                    provider_username,
                    provider_user_id,
                } => {
                    let user = store.get_user_by_username(&username)?
                        .ok_or_else(|| anyhow::anyhow!("user not found: {username}"))?;
                    let prov = store.get_provider_by_name(&provider)?
                        .ok_or_else(|| anyhow::anyhow!("provider not found: {provider}"))?;
                    let puid = provider_user_id.as_deref().unwrap_or(&provider_username);
                    store.link_identity(user.id, prov.id, &provider_username, puid)?;
                    eprintln!(
                        "Linked {username} to {provider} as {provider_username} (id: {puid})"
                    );
                }
            }
        }
    }

    Ok(())
}
