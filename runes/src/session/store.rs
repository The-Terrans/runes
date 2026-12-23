//! Listing, exact lookup, renaming, and deleting session logs.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
pub use runes_protocol::ui::SessionSummary as Summary;
use runes_protocol::ui::TitleSource;
use serde_json::{json, Value};

use crate::compact::SUMMARY_HEADER;
use crate::ext::now_ms;

/// Maximum character length for a title derived from the first user prompt.
const MAX_TITLE_CHARS: usize = 60;

/// Validate that `id` is a safe session identifier (no path separators, dots, or control chars).
fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid session id `{id}`");
    }
    Ok(())
}

/// Scan the root and one level of project folders, never following symlinks.
fn discover(dir: &Path, root: bool) -> Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut all = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let ft = entry.file_type()?;
        if root && ft.is_dir() {
            all.extend(discover(&entry.path(), false)?);
        } else if ft.is_file() {
            let name = entry.file_name();
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
                continue;
            };
            if validate_id(stem).is_ok() {
                all.push((stem.to_string(), entry.path()));
            }
        }
    }
    Ok(all)
}

/// Find the unique session log with exact id `id` under `dir`.
/// Rejects traversal/unsafe ids and never matches partial ids.
pub fn exact(dir: &Path, id: &str) -> Result<PathBuf> {
    validate_id(id)?;
    let mut matches: Vec<PathBuf> = discover(dir, true)?
        .into_iter()
        .filter_map(|(stem, path)| (stem == id).then_some(path))
        .collect();
    match matches.len() {
        0 => bail!("no session with id `{id}` in {}", dir.display()),
        1 => Ok(matches.remove(0)),
        _ => bail!("multiple sessions have id `{id}` in {}", dir.display()),
    }
}

/// List all sessions under `dir`, newest first.
pub fn list(dir: &Path) -> Result<Vec<Summary>> {
    let mut out = Vec::new();
    for (id, path) in discover(dir, true)? {
        if let Some(summary) = summarize(id, &path)? {
            out.push(summary);
        }
    }
    out.sort_by(|a, b| b.updated.cmp(&a.updated).then_with(|| b.id.cmp(&a.id)));
    Ok(out)
}

/// Append a `title` event to the session with exact id `id`.
/// Safe for active sessions: opens with `O_APPEND` and writes one JSONL line.
pub fn rename(dir: &Path, id: &str, name: &str) -> Result<()> {
    let title = normalize_whitespace(name);
    if title.is_empty() {
        bail!("session name cannot be empty");
    }
    let path = exact(dir, id)?;
    let line = json!({
        "type": "title",
        "title": title,
        "ts": now_ms(),
    });
    let mut file = OpenOptions::new()
        .append(true)
        .open(&path)
        .with_context(|| format!("opening session {}", path.display()))?;
    file.write_all(format!("{line}\n").as_bytes())
        .with_context(|| format!("writing session {}", path.display()))?;
    file.flush()
        .with_context(|| format!("flushing session {}", path.display()))?;
    Ok(())
}

/// Delete the session log with exact id `id`.
/// Fails if any process currently holds the session open via a shared lock.
/// Callers are still responsible for protecting the current session and confirming with the user.
pub fn delete(dir: &Path, id: &str) -> Result<()> {
    let path = exact(dir, id)?;
    let file = OpenOptions::new()
        .append(true)
        .open(&path)
        .with_context(|| format!("opening session {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            bail!("cannot delete session `{id}`: it is currently open");
        }
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("locking session {}", path.display()));
        }
    }
    fs::remove_file(&path).with_context(|| format!("deleting session {}", path.display()))?;
    drop(file);
    Ok(())
}

/// Best-effort cleanup of the log just closed. Never infer emptiness from the
/// replayed conversation: `/clear` hides messages but must not lose the log.
pub fn remove_if_empty(path: &Path) -> Result<bool> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(false);
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    if file.try_lock().is_err() {
        return Ok(false); // Another process may still be using this session.
    }
    let mut lines = BufReader::new(&file).lines();
    let Some(first) = lines.next().transpose()? else {
        return Ok(false);
    };
    let meta: Value = serde_json::from_str(&first)?;
    if meta["type"] != "meta"
        || meta["created"].as_str() != path.file_stem().and_then(|s| s.to_str())
    {
        return Ok(false);
    }
    for line in lines {
        let event: Value = serde_json::from_str(&line?)?;
        match event["type"].as_str() {
            Some("clear" | "model" | "thinking" | "context_window") => {}
            // Keep titles, messages (including pre-clear history), and unfamiliar records.
            _ => return Ok(false),
        }
    }
    fs::remove_file(path)?;
    Ok(true)
}

fn summarize(id: String, path: &Path) -> Result<Option<Summary>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("opening session {}", path.display())),
    };
    let updated = file
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut cwd = None;
    let mut explicit_title = None;
    let mut first_prompt = None;

    loop {
        buf.clear();
        let n = match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        let line = String::from_utf8_lossy(&buf[..n]);
        // After the first prompt, avoid decoding potentially huge replies and tool results.
        if (first_prompt.is_some() || explicit_title.is_some()) && !line.contains("\"title\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("meta") if cwd.is_none() => {
                if let Some(c) = v["cwd"].as_str() {
                    cwd = Some(c.to_string());
                }
            }
            Some("title") => {
                if let Some(t) = v["title"].as_str() {
                    let norm = normalize_whitespace(t);
                    if !norm.is_empty() {
                        explicit_title = Some(norm);
                    }
                }
            }
            Some("message") if first_prompt.is_none() => {
                let msg = &v["message"];
                if msg["role"].as_str() == Some("user") {
                    if let Some(content) = msg["content"].as_str() {
                        // turn_start prepends extension context to the stored user message.
                        let content = if content.starts_with("<extension name=\"") {
                            content
                                .split_once("</extension>\n\n")
                                .map_or(content, |(_, prompt)| prompt)
                        } else {
                            content
                        };
                        if !content.starts_with(SUMMARY_HEADER) {
                            let norm = normalize_whitespace(content);
                            if !norm.is_empty() {
                                first_prompt = Some(shorten_prompt(&norm));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let (title, title_source) = match (explicit_title, first_prompt) {
        (Some(name), _) => (name, TitleSource::Named),
        (None, Some(prompt)) => (prompt, TitleSource::Prompt),
        (None, None) => ("No prompt yet".into(), TitleSource::Empty),
    };
    Ok(Some(Summary {
        id,
        cwd: cwd.unwrap_or_default(),
        title,
        title_source,
        updated,
        running: false,
        busy: false,
        attached: false,
    }))
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shorten_prompt(s: &str) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_none() {
        head
    } else {
        let clipped: String = head.chars().take(MAX_TITLE_CHARS - 1).collect();
        format!("{}…", clipped.trim_end())
    }
}
