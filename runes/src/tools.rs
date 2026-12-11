use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::provider::{FnDef, ToolDef};

const MAX_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 50_000;
const MAX_BASH_BYTES: usize = 30_000;

pub fn specs() -> Vec<ToolDef> {
    vec![
        spec(
            "read",
            "Read a text file. Returns numbered lines. Use offset/limit for large files.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path, or relative to the working directory" },
                    "offset": { "type": "integer", "description": "First line to read (1-based)" },
                    "limit": { "type": "integer", "description": "Maximum lines to read" }
                },
                "required": ["path"]
            }),
        ),
        spec(
            "write",
            "Write a complete file, creating parent directories. Overwrites existing content.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        ),
        spec(
            "edit",
            "Replace an exact snippet in a file. old_text must match exactly once; include surrounding context to disambiguate.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        ),
        spec(
            "bash",
            "Run a shell command with `sh -c` in the working directory. Returns stdout, stderr, and exit code.",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "Kill after this many ms (default 120000)" }
                },
                "required": ["command"]
            }),
        ),
    ]
}

fn spec(name: &str, description: &str, parameters: Value) -> ToolDef {
    ToolDef {
        kind: "function",
        function: FnDef {
            name: name.into(),
            description: description.into(),
            parameters,
        },
    }
}

/// Execute a tool call. Errors are returned as text for the model to read.
pub async fn run(name: &str, args: &Value, cwd: &Path) -> Result<String> {
    match name {
        "read" => read(args, cwd).await,
        "write" => write(args, cwd).await,
        "edit" => edit(args, cwd).await,
        "bash" => bash(args, cwd).await,
        other => bail!("unknown tool `{other}`; available: read, write, edit, bash"),
    }
}

fn resolve(cwd: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .with_context(|| format!("missing string argument `{key}`"))
}

fn truncate_bytes(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_string();
    }
    let mut end = limit;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[truncated: {} of {} bytes shown]",
        &s[..end],
        end,
        s.len()
    )
}

async fn read(args: &Value, cwd: &Path) -> Result<String> {
    let path = resolve(cwd, arg(args, "path")?);
    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_READ_LINES as u64) as usize;

    let content = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;

    let total = content.lines().count();
    let mut out = String::new();
    for (i, line) in content.lines().enumerate().skip(offset - 1).take(limit) {
        out.push_str(&format!("{:>6}\t{}\n", i + 1, line));
    }
    if out.is_empty() {
        bail!(
            "no lines at offset {offset}; {} has {total} lines",
            path.display()
        );
    }
    let shown = out.lines().count();
    if offset - 1 + shown < total {
        out.push_str(&format!(
            "[{} lines total, showing {}-{}; continue with offset={}]\n",
            total,
            offset,
            offset - 1 + shown,
            offset + shown
        ));
    }
    Ok(truncate_bytes(&out, MAX_READ_BYTES))
}

async fn write(args: &Value, cwd: &Path) -> Result<String> {
    let path = resolve(cwd, arg(args, "path")?);
    let content = arg(args, "content")?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    tokio::fs::write(&path, content)
        .await
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(format!(
        "wrote {} bytes to {}",
        content.len(),
        path.display()
    ))
}

async fn edit(args: &Value, cwd: &Path) -> Result<String> {
    let path = resolve(cwd, arg(args, "path")?);
    let old = arg(args, "old_text")?;
    let new = arg(args, "new_text")?;
    if old.is_empty() {
        bail!("old_text is empty; use the write tool to create or replace a file");
    }
    let content = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    let hits = content.matches(old).count();
    match hits {
        0 => bail!(
            "old_text not found in {}; read the file and copy the exact text",
            path.display()
        ),
        1 => {}
        n => bail!(
            "old_text matches {n} times in {}; include more surrounding context",
            path.display()
        ),
    }
    let updated = content.replacen(old, new, 1);
    tokio::fs::write(&path, &updated)
        .await
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(format!(
        "edited {}: replaced {} bytes with {} bytes",
        path.display(),
        old.len(),
        new.len()
    ))
}

async fn bash(args: &Value, cwd: &Path) -> Result<String> {
    let command = arg(args, "command")?;
    let timeout = Duration::from_millis(
        args.get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(120_000),
    );

    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Own process group, so a timeout or cancel can kill everything `sh` started.
    #[cfg(unix)]
    cmd.process_group(0);

    let child = cmd.spawn().context("spawning sh")?;
    let mut group = KillGroup(child.id());

    // If this future is dropped (the turn was cancelled), `group` is dropped too
    // and takes the whole process tree down with it.
    let out = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(res) => res.context("waiting for sh")?,
        Err(_) => bail!("command timed out after {:?}: {command}", timeout),
    };
    // Finished normally: leave anything it deliberately backgrounded alone.
    group.disarm();

    let mut text = String::new();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stdout.trim().is_empty() {
        text.push_str(&stdout);
    }
    if !stderr.trim().is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    if text.trim().is_empty() {
        text.push_str("(no output)");
    }
    if !out.status.success() {
        let code = out
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        text = format!("exit {code}\n{text}");
    }
    Ok(truncate_bytes(&text, MAX_BASH_BYTES))
}

/// Kills a process group on drop unless disarmed.
struct KillGroup(Option<u32>);

impl KillGroup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for KillGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.and_then(|p| i32::try_from(p).ok()) {
            // SAFETY: kill(2) with a negative pid signals the process group; no memory is touched.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("runes-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn write_then_read_numbers_lines() {
        let dir = tmp("read");
        let cwd = dir.clone();
        write(&json!({"path":"a.txt","content":"one\ntwo\n"}), &cwd)
            .await
            .unwrap();
        let out = read(&json!({"path":"a.txt"}), &cwd).await.unwrap();
        assert!(out.contains("     1\tone"), "{out}");
        assert!(out.contains("     2\ttwo"), "{out}");
    }

    #[tokio::test]
    async fn read_offset_reports_remainder() {
        let dir = tmp("offset");
        write(&json!({"path":"a.txt","content":"1\n2\n3\n4\n"}), &dir)
            .await
            .unwrap();
        let out = read(&json!({"path":"a.txt","offset":3,"limit":1}), &dir)
            .await
            .unwrap();
        assert!(out.contains("     3\t3"), "{out}");
        assert!(out.contains("continue with offset=4"), "{out}");

        // Reading to the end must not advertise a next page.
        let out = read(&json!({"path":"a.txt","offset":3}), &dir)
            .await
            .unwrap();
        assert!(!out.contains("continue with offset"), "{out}");
    }

    #[tokio::test]
    async fn read_past_end_is_an_error() {
        let dir = tmp("past-end");
        write(&json!({"path":"a.txt","content":"1\n2\n"}), &dir)
            .await
            .unwrap();
        let err = read(&json!({"path":"a.txt","offset":9}), &dir)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("has 2 lines"), "{err}");
    }

    #[tokio::test]
    async fn edit_requires_unique_match() {
        let dir = tmp("edit");
        write(&json!({"path":"a.txt","content":"x\nx\n"}), &dir)
            .await
            .unwrap();
        let err = edit(&json!({"path":"a.txt","old_text":"x","new_text":"y"}), &dir)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("matches 2 times"), "{err}");

        let out = edit(
            &json!({"path":"a.txt","old_text":"x\nx\n","new_text":"y\n"}),
            &dir,
        )
        .await
        .unwrap();
        assert!(out.starts_with("edited"), "{out}");
        let body = std::fs::read_to_string(dir.join("a.txt")).unwrap();
        assert_eq!(body, "y\n");
    }

    #[tokio::test]
    async fn edit_reports_missing_text() {
        let dir = tmp("missing");
        write(&json!({"path":"a.txt","content":"abc"}), &dir)
            .await
            .unwrap();
        let err = edit(
            &json!({"path":"a.txt","old_text":"zzz","new_text":"q"}),
            &dir,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("not found"), "{err}");
    }

    #[tokio::test]
    async fn bash_captures_output_and_exit_code() {
        let dir = tmp("bash");
        let out = bash(&json!({"command":"echo hi; exit 3"}), &dir)
            .await
            .unwrap();
        assert!(out.starts_with("exit 3"), "{out}");
        assert!(out.contains("hi"), "{out}");
    }

    /// True while `pid` exists and is not a zombie.
    #[cfg(target_os = "linux")]
    fn alive(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => false,
            Ok(stat) => stat
                .rsplit_once(") ")
                .map(|(_, rest)| !rest.starts_with('Z'))
                .unwrap_or(false),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_bash_kills_background_children() {
        let dir = tmp("kill");
        let pidfile = dir.join("pid");
        let _ = std::fs::remove_file(&pidfile);
        let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());

        // Simulates Esc: the bash future is dropped while the command is running.
        let args = json!({ "command": command });
        let run = bash(&args, &dir);
        assert!(tokio::time::timeout(Duration::from_millis(300), run)
            .await
            .is_err());

        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..50 {
            if !alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("background `sleep` (pid {pid}) survived cancellation");
    }

    #[tokio::test]
    async fn bash_times_out() {
        let dir = tmp("timeout");
        let err = bash(&json!({"command":"sleep 5","timeout_ms":50}), &dir)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("timed out"), "{err}");
    }
}
