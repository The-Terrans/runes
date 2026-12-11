//! Finding a session log: the newest in a project (`--continue`) or by id (`--resume`).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{bail, Result};
use tokio::io::AsyncBufReadExt;

use super::id;

/// How many matches an ambiguous `--resume` lists.
const SHOWN: usize = 5;

/// The `cwd` in a session log's first line (the `meta` entry), if it has one.
pub async fn session_cwd(path: &Path) -> Option<String> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut first = String::new();
    tokio::io::BufReader::new(file)
        .read_line(&mut first)
        .await
        .ok()?;
    let meta: serde_json::Value = serde_json::from_str(&first).ok()?;
    (meta["type"] == "meta").then(|| meta["cwd"].as_str().map(String::from))?
}

/// The `.jsonl` files directly in `d`, as (stem, path). A missing folder has none.
async fn logs(d: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut entries = match tokio::fs::read_dir(d).await {
        Ok(e) => e,
        Err(_) => return Ok(Vec::new()),
    };
    let mut out = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(stem) = name.strip_suffix(".jsonl") {
            if entry.file_type().await?.is_file() {
                out.push((stem.to_string(), entry.path()));
            }
        }
    }
    Ok(out)
}

/// The newest session started in `cwd`, looking only in its project folder under `d`.
/// Files whose meta `cwd` differs (another path with the same slug) are skipped.
pub async fn latest_in(d: &Path, cwd: &Path) -> Result<Option<PathBuf>> {
    let mut found = Vec::new();
    for (stem, path) in logs(&d.join(id::slug(cwd))).await? {
        if id::is_id(&stem) {
            let modified = tokio::fs::metadata(&path)
                .await
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            found.push((stem, modified, path));
        }
    }
    // Newest second first; within one second, the most recently written file.
    found.sort_by(|a, b| (&b.0[..id::TIME_LEN], b.1, &b.0).cmp(&(&a.0[..id::TIME_LEN], a.1, &a.0)));
    let want = cwd.to_string_lossy();
    for (_, _, path) in found {
        if session_cwd(&path).await.as_deref() == Some(&*want) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The session whose id is `part`, or the only one whose id contains it. Searches every
/// project folder under `d` and the old flat `<secs>.jsonl` files in `d` itself.
pub async fn by_id_in(d: &Path, part: &str) -> Result<PathBuf> {
    if part.is_empty() {
        bail!("--resume needs a session id");
    }
    let mut all = logs(d).await?;
    if let Ok(mut entries) = tokio::fs::read_dir(d).await {
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() {
                all.extend(logs(&entry.path()).await?);
            }
        }
    }

    let exact: Vec<_> = all
        .iter()
        .filter(|(stem, _)| stem == part)
        .cloned()
        .collect();
    let mut matches = if exact.is_empty() {
        all.into_iter()
            .filter(|(stem, _)| stem.contains(part))
            .collect()
    } else {
        exact
    };
    match matches.len() {
        0 => bail!("no session matches `{part}` in {}", d.display()),
        1 => Ok(matches.remove(0).1),
        n => {
            matches.sort_by(|a, b| b.0.cmp(&a.0));
            let mut msg = format!("`{part}` matches {n} sessions; give more of the id:");
            for (stem, path) in matches.iter().take(SHOWN) {
                let cwd = session_cwd(path).await.unwrap_or_else(|| "?".into());
                msg.push_str(&format!("\n  {stem}  {cwd}"));
            }
            if n > SHOWN {
                msg.push_str(&format!("\n  … and {} more", n - SHOWN));
            }
            bail!(msg)
        }
    }
}
