//! `~/.runes/cache/models.json`: what runes learned about each model, keyed by
//! `provider/model`. Holds no keys; deleting it is always safe.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Info;

/// An entry this old is still used, but refreshed in the background for the next run.
pub const FRESH_SECS: u64 = 24 * 60 * 60;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Entry {
    /// `api` for a models API or `extension:<name>` for a registered catalog.
    pub source: String,
    /// Unix seconds.
    pub fetched_at: u64,
    #[serde(flatten)]
    pub info: Info,
}

/// One model's place in one cache file.
#[derive(Clone, Debug)]
pub struct Slot {
    pub path: PathBuf,
    pub key: String,
}

/// What to do with a model's entry at `now`.
#[derive(Debug, PartialEq)]
pub enum Plan {
    Use(Info),
    /// Use it this run, and fetch a new one for the next.
    UseAndRefresh(Info),
    Fetch,
}

pub fn plan(entry: Option<Entry>, now: u64) -> Plan {
    match entry {
        Some(e) if now.saturating_sub(e.fetched_at) < FRESH_SECS => Plan::Use(e.info),
        Some(e) => Plan::UseAndRefresh(e.info),
        None => Plan::Fetch,
    }
}

/// The entry for `slot`, if the file has a readable one.
pub fn get(slot: &Slot) -> Option<Entry> {
    read(&slot.path).remove(&slot.key)
}

/// Save `info` as fetched from the models API at `now`, keeping every other entry.
pub fn put(slot: &Slot, info: &Info, now: u64) -> std::io::Result<()> {
    let mut all = read(&slot.path);
    all.insert(
        slot.key.clone(),
        Entry {
            source: "api".into(),
            fetched_at: now,
            info: info.clone(),
        },
    );
    write(&slot.path, &all)
}

/// Replace one registration, including removal of obsolete models after a failed handshake.
pub fn replace_catalog(
    path: &Path,
    provider: &str,
    models: &[runes_protocol::provider::Model],
    now: u64,
) -> std::io::Result<()> {
    let mut all = read(path);
    let source = format!("extension:{provider}");
    let before = all.len();
    all.retain(|_, entry| entry.source != source);
    if models.is_empty() && before == all.len() {
        return Ok(());
    }
    for model in models {
        all.insert(
            format!("{provider}/{}", model.id),
            Entry {
                source: source.clone(),
                fetched_at: now,
                info: model.info.clone(),
            },
        );
    }
    write(path, &all)
}

/// Drop the entry for `slot`, keeping every other one.
pub fn remove(slot: &Slot) -> std::io::Result<()> {
    let mut all = read(&slot.path);
    if all.remove(&slot.key).is_none() {
        return Ok(());
    }
    write(&slot.path, &all)
}

/// A missing or broken file reads as empty: it is only a cache.
fn read(path: &Path) -> BTreeMap<String, Entry> {
    std::fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<BTreeMap<String, Value>>(&raw).ok())
        .map(|all| {
            all.into_iter()
                .filter_map(|(k, v)| Some((k, serde_json::from_value(v).ok()?)))
                .collect()
        })
        .unwrap_or_default()
}

/// Write to a temporary file, then rename, so a reader never sees half a file.
fn write(path: &Path, all: &BTreeMap<String, Entry>) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    let body = serde_json::to_vec_pretty(all).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(n: u64) -> Info {
        Info {
            context_tokens: Some(n),
            ..Info::default()
        }
    }

    fn entry(at: u64) -> Entry {
        Entry {
            source: "api".into(),
            fetched_at: at,
            info: info(1),
        }
    }

    fn slot(name: &str, key: &str) -> Slot {
        let dir = std::env::temp_dir().join(format!("runes-models-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Slot {
            path: dir.join("cache").join("models.json"),
            key: key.into(),
        }
    }

    #[test]
    fn entries_under_a_day_old_are_used_older_ones_refreshed() {
        let now = 10 * FRESH_SECS;
        assert_eq!(plan(Some(entry(now - 60)), now), Plan::Use(info(1)));
        assert_eq!(
            plan(Some(entry(now - FRESH_SECS)), now),
            Plan::UseAndRefresh(info(1))
        );
        assert_eq!(plan(None, now), Plan::Fetch);
    }

    #[test]
    fn put_keeps_other_models_and_creates_the_directory() {
        let a = slot("keep", "openai/a");
        let b = Slot {
            key: "openai/b".into(),
            ..a.clone()
        };
        put(&a, &info(100), 5).unwrap();
        put(&b, &info(200), 6).unwrap();
        assert_eq!(get(&a).unwrap().info, info(100));
        assert_eq!(get(&b).unwrap().fetched_at, 6);
        let raw = std::fs::read_to_string(&a.path).unwrap();
        assert!(raw.contains("\"source\": \"api\""), "{raw}");
        assert!(
            !raw.contains("thinking"),
            "unknown fields are left out: {raw}"
        );
    }

    #[test]
    fn a_broken_file_reads_as_empty_and_is_replaced() {
        let s = slot("broken", "openai/a");
        std::fs::create_dir_all(s.path.parent().unwrap()).unwrap();
        std::fs::write(&s.path, "{not json").unwrap();
        assert_eq!(get(&s), None);
        put(&s, &info(7), 1).unwrap();
        assert_eq!(get(&s).unwrap().info, info(7));
    }

    #[test]
    fn one_bad_entry_does_not_hide_the_others() {
        let s = slot("one-bad", "openai/a");
        std::fs::create_dir_all(s.path.parent().unwrap()).unwrap();
        std::fs::write(
            &s.path,
            r#"{"openai/a": {"source": "api", "fetched_at": 3, "context_tokens": 9},
                "openai/b": {"fetched_at": "yesterday"}}"#,
        )
        .unwrap();
        assert_eq!(get(&s).unwrap().info, info(9));
    }
}
