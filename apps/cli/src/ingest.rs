//! `trivia ingest`: extract memories from the part of a Claude Code transcript
//! not yet ingested, by piping it to an extraction command.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use trivia_core::{Embedder, MemoryStore, Op};

pub const DEFAULT_SHELL: &str =
    "claude --model sonnet -p --safe-mode --strict-mcp-config --tools '' --no-session-persistence";
const PROMPT: &str = include_str!("ingest_prompt.md");
/// Set in the extraction command's environment; the Stop hook exits when it sees it.
pub const ACTIVE_ENV: &str = "BIVIOUS_ACTIVE";
const CHUNK_BYTES: usize = 150_000;
const TOOL_TEXT_BYTES: usize = 400;

pub struct Options {
    pub session_id: String,
    pub transcript: Option<PathBuf>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub shell: String,
    pub prompt_file: Option<PathBuf>,
    pub tags: Vec<String>,
    pub dry_run: bool,
    /// Ingest only once the session has gone this long without another run being requested.
    pub debounce: Duration,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub struct Candidate {
    pub mnemonic: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// One rendered transcript chunk and the timestamp of its last entry.
#[derive(Debug, PartialEq)]
pub struct Chunk {
    pub text: String,
    pub until: String,
}

/// Ingest `opts.session_id` once it has been quiet for `opts.debounce`. `open`
/// runs only when an ingest does, so a waiting process holds no model or database.
pub fn run(opts: Options, open: impl FnOnce() -> Result<(MemoryStore, Embedder)>) -> Result<()> {
    let files = SessionFiles::new(&opts.session_id)?;
    let mut open = Some(open);
    let mut opened: Option<(MemoryStore, Embedder)> = None;
    let ran = debounced(&files, opts.debounce, || {
        if opened.is_none() {
            opened = Some((open.take().expect("opened once"))()?);
        }
        let (store, embedder) = opened.as_mut().expect("just opened");
        ingest(store, embedder, &opts)
    })?;
    if !ran {
        eprintln!("ingest: {} is already waiting or running", opts.session_id);
    }
    Ok(())
}

/// Request a run, then, unless another process already holds the session, wait
/// until no run has been requested for `debounce` and call `work`. Requests that
/// arrive while `work` runs get another round. Returns whether this process ran.
fn debounced(files: &SessionFiles, debounce: Duration, mut work: impl FnMut() -> Result<()>) -> Result<bool> {
    files.request()?;
    let mut ran = false;
    loop {
        let Some(_lock) = files.try_lock()? else { return Ok(ran) };
        let started = loop {
            let now = SystemTime::now();
            match (files.requested()? + debounce).duration_since(now) {
                Ok(wait) if !wait.is_zero() => std::thread::sleep(wait),
                _ => break now,
            }
        };
        work()?;
        ran = true;
        drop(_lock);
        // Checked after unlocking: a request that found the lock held is seen here.
        if files.requested()? <= started {
            return Ok(ran);
        }
    }
}

/// Per-session files: `<id>.request`, whose mtime is the last time a run was
/// requested, and `<id>.lock`, held by the one process waiting or ingesting. The
/// OS releases the lock when that process exits, however it exits.
struct SessionFiles {
    request: PathBuf,
    lock: PathBuf,
}

impl SessionFiles {
    fn new(session_id: &str) -> Result<Self> {
        let dir = dirs::cache_dir().ok_or_else(|| anyhow!("no cache directory"))?.join("trivia/ingest");
        Self::in_dir(&dir, session_id)
    }

    fn in_dir(dir: &Path, session_id: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let name: String =
            session_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect();
        Ok(Self { request: dir.join(format!("{name}.request")), lock: dir.join(format!("{name}.lock")) })
    }

    fn request(&self) -> Result<()> {
        let file = File::options().create(true).truncate(false).write(true).open(&self.request)?;
        file.set_modified(SystemTime::now())?;
        Ok(())
    }

    fn requested(&self) -> Result<SystemTime> {
        Ok(std::fs::metadata(&self.request)?.modified()?)
    }

    fn try_lock(&self) -> Result<Option<File>> {
        let file = File::options().create(true).truncate(false).write(true).open(&self.lock)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

fn ingest(store: &MemoryStore, embedder: &mut Embedder, opts: &Options) -> Result<()> {
    let transcript = match &opts.transcript {
        Some(p) => p.clone(),
        None => find_transcript(&opts.session_id)?,
    };
    let since = match &opts.since {
        Some(s) => Some(s.clone()),
        None => store.ingest_watermark(&opts.session_id)?,
    };
    let since = since.map(|s| parse_ts(&s)).transpose()?;
    let until = opts.until.as_deref().map(parse_ts).transpose()?.unwrap_or_else(Timestamp::now);
    let prompt = match &opts.prompt_file {
        Some(p) => std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
        None => PROMPT.to_string(),
    };

    let file = File::open(&transcript).with_context(|| format!("opening {}", transcript.display()))?;
    let chunks = chunks(BufReader::new(file), since, until, CHUNK_BYTES)?;
    if chunks.is_empty() {
        eprintln!("ingest: nothing new in {}", opts.session_id);
        return Ok(());
    }

    for chunk in chunks {
        let out = extract(&opts.shell, &prompt, &chunk.text)?;
        let candidates = parse_candidates(&out).context("extraction output")?;
        if opts.dry_run {
            println!("{}", serde_json::to_string_pretty(&candidates)?);
            continue;
        }
        let mut ops = Vec::with_capacity(candidates.len() + 1);
        for c in &candidates {
            let mut tags = opts.tags.clone();
            for t in &c.tags {
                if !tags.contains(t) {
                    tags.push(t.clone());
                }
            }
            ops.push(Op::Memorize {
                mnemonic: c.mnemonic.clone(),
                content: c.content.clone(),
                tags,
                embedding: embedder.embed(&c.mnemonic)?,
                auto_merge: true,
            });
        }
        ops.push(Op::SetWatermark { session_id: opts.session_id.clone(), until: chunk.until.clone() });
        store.apply(&ops)?;
        eprintln!("ingest: {} memories through {}", candidates.len(), chunk.until);
    }
    Ok(())
}

fn find_transcript(session_id: &str) -> Result<PathBuf> {
    let projects = dirs::home_dir().ok_or_else(|| anyhow!("no home directory"))?.join(".claude/projects");
    let name = format!("{session_id}.jsonl");
    for dir in std::fs::read_dir(&projects).with_context(|| format!("reading {}", projects.display()))? {
        let path = dir?.path().join(&name);
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!("no transcript for session {session_id}; pass --transcript")
}

fn parse_ts(s: &str) -> Result<Timestamp> {
    s.parse().with_context(|| format!("not an RFC 3339 timestamp: {s}"))
}

/// Render main-thread user and assistant entries with `since < timestamp <= until`
/// into chunks of about `max_bytes`.
pub fn chunks(reader: impl BufRead, since: Option<Timestamp>, until: Timestamp, max_bytes: usize) -> Result<Vec<Chunk>> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut last = String::new();
    for line in reader.lines() {
        let line = line?;
        let Ok(entry) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(ts) = entry.get("timestamp").and_then(Value::as_str) else { continue };
        let Ok(at) = ts.parse::<Timestamp>() else { continue };
        if since.is_some_and(|s| at <= s) || at > until {
            continue;
        }
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || entry.get("isMeta").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(rendered) = render(&entry) else { continue };
        if !text.is_empty() && text.len() + rendered.len() > max_bytes {
            out.push(Chunk { text: std::mem::take(&mut text), until: last.clone() });
        }
        text.push_str(&rendered);
        last = ts.to_string();
    }
    if !text.is_empty() {
        out.push(Chunk { text, until: last });
    }
    Ok(out)
}

fn render(entry: &Value) -> Option<String> {
    let role = match entry.get("type")?.as_str()? {
        r @ ("user" | "assistant") => r,
        _ => return None,
    };
    let content = entry.get("message")?.get("content")?;
    let mut out = String::new();
    let mut line = |s: String| {
        if !s.trim().is_empty() {
            out.push_str(&s);
            out.push('\n');
        }
    };
    match content {
        Value::String(s) => line(format!("{role}: {s}")),
        Value::Array(blocks) => {
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => line(format!("{role}: {}", b.get("text")?.as_str()?)),
                    Some("tool_use") => line(format!(
                        "[tool {}] {}",
                        b.get("name").and_then(Value::as_str).unwrap_or("?"),
                        clip(&b.get("input").map(Value::to_string).unwrap_or_default())
                    )),
                    Some("tool_result") => line(format!("[result] {}", clip(&tool_result_text(b)))),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    (!out.is_empty()).then_some(out)
}

fn tool_result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

fn clip(s: &str) -> String {
    if s.len() <= TOOL_TEXT_BYTES {
        return s.to_string();
    }
    let mut end = TOOL_TEXT_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} more bytes)", &s[..end], s.len() - end)
}

/// Run `shell` with the prompt and transcript on stdin; returns its stdout.
fn extract(shell: &str, prompt: &str, transcript: &str) -> Result<String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(shell)
        .env(ACTIVE_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("running {shell}"))?;
    let input = format!("{prompt}\n<transcript>\n{transcript}</transcript>\n");
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output()?;
    writer.join().map_err(|_| anyhow!("stdin writer panicked"))??;
    if !out.status.success() {
        bail!("{shell} exited with {}", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The last top-level JSON array of candidates in `out`, which may wrap it in
/// prose or a code fence. Candidates with an empty mnemonic or content are dropped.
pub fn parse_candidates(out: &str) -> Result<Vec<Candidate>> {
    let mut found = None;
    let mut i = 0;
    while let Some(off) = out[i..].find('[') {
        let start = i + off;
        let mut values = serde_json::Deserializer::from_str(&out[start..]).into_iter::<Vec<Candidate>>();
        match values.next() {
            Some(Ok(list)) => {
                found = Some(list);
                i = start + values.byte_offset();
            }
            _ => i = start + 1,
        }
    }
    let found = found.ok_or_else(|| anyhow!("no JSON array of {{mnemonic, content, tags}} in: {}", clip(out.trim())))?;
    Ok(found.into_iter().filter(|c| !c.mnemonic.trim().is_empty() && !c.content.trim().is_empty()).collect())
}

/// `project:<name>` for the git repository holding `cwd`, else for `cwd` itself.
pub fn project_tag(cwd: &Path) -> Option<String> {
    let top = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| cwd.to_path_buf());
    Some(format!("project:{}", top.file_name()?.to_str()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    const TRANSCRIPT: &str = r#"{"type":"queue-operation","timestamp":"2026-01-01T00:00:00Z"}
{"type":"user","timestamp":"2026-01-01T00:00:01Z","message":{"role":"user","content":"use HTTPS to push"}}
{"type":"assistant","timestamp":"2026-01-01T00:00:02Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"ok"},{"type":"tool_use","name":"Bash","input":{"command":"git push"}}]}}
{"type":"user","timestamp":"2026-01-01T00:00:03Z","isSidechain":true,"message":{"role":"user","content":"subagent"}}
{"type":"user","timestamp":"2026-01-01T00:00:04Z","message":{"role":"user","content":[{"type":"tool_result","content":[{"type":"text","text":"pushed"}]}]}}
not json
{"type":"user","timestamp":"2026-01-01T00:00:05Z","message":{"role":"user","content":"later"}}
"#;

    #[test]
    fn chunks_render_main_thread_between_watermarks() {
        let got = chunks(TRANSCRIPT.as_bytes(), Some(ts("2026-01-01T00:00:00Z")), ts("2026-01-01T00:00:04Z"), 1 << 20)
            .unwrap();
        assert_eq!(
            got,
            [Chunk {
                text: "user: use HTTPS to push\nassistant: ok\n[tool Bash] {\"command\":\"git push\"}\n[result] pushed\n"
                    .into(),
                until: "2026-01-01T00:00:04Z".into(),
            }]
        );
        let rest = chunks(TRANSCRIPT.as_bytes(), Some(ts("2026-01-01T00:00:04Z")), ts("2027-01-01T00:00:00Z"), 1 << 20)
            .unwrap();
        assert_eq!(rest[0].text, "user: later\n");
    }

    #[test]
    fn chunks_split_at_entry_boundaries() {
        let got = chunks(TRANSCRIPT.as_bytes(), None, ts("2027-01-01T00:00:00Z"), 30).unwrap();
        let untils: Vec<_> = got.iter().map(|c| c.until.as_str()).collect();
        assert_eq!(
            untils,
            ["2026-01-01T00:00:01Z", "2026-01-01T00:00:02Z", "2026-01-01T00:00:05Z"],
            "an oversized entry gets its own chunk; small ones share"
        );
    }

    #[test]
    fn debounce_coalesces_requests_into_one_run() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("trivia-debounce-{}", std::process::id()));
        let files = SessionFiles::in_dir(&dir, "s")?;
        let debounce = Duration::from_millis(300);
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let begin = std::time::Instant::now();
        std::thread::scope(|scope| -> Result<()> {
            let waiter = scope.spawn(|| {
                debounced(&files, debounce, || {
                    runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                })
            });
            std::thread::sleep(Duration::from_millis(150));
            let other = SessionFiles::in_dir(&dir, "s")?;
            assert!(!debounced(&other, debounce, || panic!("the waiter runs it"))?, "a second request defers");
            assert!(waiter.join().unwrap()?);
            Ok(())
        })?;
        assert_eq!(runs.into_inner(), 1);
        assert!(begin.elapsed() >= Duration::from_millis(450), "the second request restarted the wait");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_request_during_a_run_gets_another_round() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("trivia-rerun-{}", std::process::id()));
        let files = SessionFiles::in_dir(&dir, "s")?;
        let mut runs = 0;
        debounced(&files, Duration::ZERO, || {
            runs += 1;
            if runs == 1 {
                std::thread::sleep(Duration::from_millis(5));
                SessionFiles::in_dir(&dir, "s")?.request()?;
            }
            Ok(())
        })?;
        assert_eq!(runs, 2);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn parse_candidates_finds_the_last_array() {
        let out = "Here you go [sic]:\n```json\n[{\"mnemonic\":\"push\",\"content\":\"HTTPS\",\"tags\":[\"git\"]},\
                   {\"mnemonic\":\"\",\"content\":\"dropped\",\"tags\":[]}]\n```\n";
        assert_eq!(
            parse_candidates(out).unwrap(),
            [Candidate { mnemonic: "push".into(), content: "HTTPS".into(), tags: vec!["git".into()] }]
        );
        assert!(parse_candidates("[]").unwrap().is_empty());
        assert!(parse_candidates("I could not find anything.").is_err());
    }
}
