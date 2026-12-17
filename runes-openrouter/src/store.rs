//! Only the extension reads the OAuth-issued key. Use a stable lock inode across atomic renames.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Duration;

use runes_protocol::provider::Model;
use serde::{Deserialize, Serialize};

use crate::Result;

const PRIVATE: &str =
    "Check ~/.runes/credentials ownership and permissions (directory 700, files 600)";
const SAVE: &str = "Cannot save OpenRouter credentials";

pub struct Store(pub PathBuf);

#[derive(Default, Serialize, Deserialize)]
pub struct Record {
    pub revision: u64,
    pub key: Option<String>,
    pub models: Vec<Model>,
}

fn private(meta: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == mode
}

impl Store {
    fn exists(&self) -> Result<bool> {
        match self.0.symlink_metadata() {
            Ok(meta) if meta.is_dir() && private(&meta, 0o700) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            _ => Err(PRIVATE),
        }
    }

    fn open(&self, name: &str, create: bool) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .read(true)
            .write(create)
            .create(create)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600)
            .open(self.0.join(name));
        let file = match file {
            Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
            other => other.map_err(|_| PRIVATE)?,
        };
        let meta = file.metadata().map_err(|_| PRIVATE)?;
        if !meta.is_file() || meta.nlink() != 1 || !private(&meta, 0o600) {
            return Err(PRIVATE);
        }
        Ok(Some(file))
    }

    /// A handshake or a turn can read a consistent snapshot without waiting for login.
    pub fn read(&self) -> Result<Record> {
        if self.exists()? {
            if let Some(file) = self.open("openrouter.json", false)? {
                return serde_json::from_reader(file).map_err(|_| "Invalid OpenRouter credentials");
            }
        }
        Ok(Record::default())
    }

    /// Do not hold the lock while the user is in the browser. A newer login or logout wins.
    pub async fn update(&self, login: Option<Record>) -> Result<bool> {
        if !self.exists()? {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.0)
                .map_err(|_| PRIVATE)?;
            self.exists()?;
        }
        let lock = self.open("openrouter.lock", true)?.ok_or(PRIVATE)?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
                Err(_) => return Err(PRIVATE),
            }
        }
        let old = self.read()?;
        if login.as_ref().is_some_and(|r| r.revision != old.revision) {
            return Err("OpenRouter login changed during authorization. Try again.");
        }
        let mut new = login.unwrap_or_default();
        new.revision = old.revision.checked_add(1).ok_or(SAVE)?;
        let tmp = self
            .0
            .join(format!(".openrouter-{}", crate::browser::random()?));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| SAVE)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec(&new)?)?;
            file.sync_all()?;
            fs::rename(&tmp, self.0.join("openrouter.json"))?;
            File::open(&self.0)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result.map_err(|_| SAVE)?;
        Ok(old.key.is_some())
    }
}
