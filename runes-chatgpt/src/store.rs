//! One account per installation. The lock has a stable inode even when the data file is replaced.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use runes_protocol::provider::Model;
use serde::{Deserialize, Serialize};

use crate::Result;

const UNSAFE: &str = "Check ~/.runes/credentials (owner only, directory 700, files 600)";
const FAILED: &str = "Could not save ChatGPT credentials";

#[derive(Serialize, Deserialize, Default)]
pub struct Account {
    pub host: String,
    pub client_id: Option<String>,
    pub subject: Option<String>,
    pub session: Option<Session>,
    pub models: Vec<Model>,
    // Invalidates any pending browser login on logout or another successful login.
    pub generation: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub access: String,
    pub refresh: String,
    pub expires: u64,
    pub scope: String,
}

pub struct Store(pub PathBuf);

pub struct Locked<'a> {
    _lock: File,
    dir: &'a Path,
    pub account: Account,
}

fn private(m: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == mode
}

fn file(dir: &Path, name: &str, create: bool) -> Result<Option<File>> {
    let f = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(name));
    let f = match f {
        Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other.map_err(|_| UNSAFE)?,
    };
    let m = f.metadata().map_err(|_| UNSAFE)?;
    if !m.is_file() || m.nlink() != 1 || !private(&m, 0o600) {
        return Err(UNSAFE);
    }
    Ok(Some(f))
}

impl Store {
    fn check_dir(&self) -> Result<bool> {
        let m = match self.0.symlink_metadata() {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            other => other.map_err(|_| UNSAFE)?,
        };
        if !m.is_dir() || !private(&m, 0o700) {
            return Err(UNSAFE);
        }
        Ok(true)
    }

    /// An atomic snapshot is enough for initialize. Never wait for a refresh here.
    pub fn read(&self) -> Result<Account> {
        if self.check_dir()? {
            if let Some(f) = file(&self.0, "chatgpt.json", false)? {
                return serde_json::from_reader(f).map_err(|_| "Invalid ChatGPT credential file");
            }
        }
        Ok(Account::default())
    }

    pub async fn lock(&self) -> Result<Locked<'_>> {
        if !self.check_dir()? {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.0)
                .map_err(|_| UNSAFE)?;
            self.check_dir()?;
        }
        let lock = file(&self.0, "chatgpt.lock", true)?.ok_or(UNSAFE)?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
                Err(_) => return Err(UNSAFE),
            }
        }
        Ok(Locked {
            _lock: lock,
            dir: &self.0,
            account: self.read()?,
        })
    }
}

impl Locked<'_> {
    pub fn save(&self) -> Result<()> {
        let tmp = self
            .dir
            .join(format!(".chatgpt-{}", crate::identity::random()?));
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|_| FAILED)?;
        let result = (|| {
            out.write_all(&serde_json::to_vec(&self.account)?)?;
            out.sync_all()?;
            fs::rename(&tmp, self.dir.join("chatgpt.json"))?;
            File::open(self.dir)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result.map_err(|_| FAILED)
    }
}
