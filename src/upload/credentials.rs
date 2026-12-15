//! This computer's upload key, kept in `credentials.json` next to the config file. The key is
//! never part of the settings or the GUI status, which other computers may be allowed to read.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    /// The server the key belongs to. A key is only ever sent to its own server.
    pub server: String,
    pub key: String,
    pub key_id: String,
    /// RFC 3339.
    pub created_at: String,
}

/// Leaves the key out, so it never ends up in a log.
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("server", &self.server)
            .field("key_id", &self.key_id)
            .field("created_at", &self.created_at)
            .finish_non_exhaustive()
    }
}

/// `credentials.json` in the config file's folder.
pub fn file_for(config_file: &Path) -> PathBuf {
    config_file.with_file_name("credentials.json")
}

/// The saved credentials; `None` if there are none yet.
pub fn load(file: &Path) -> Result<Option<Credentials>> {
    match std::fs::read(file) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("reading {}", file.display()))?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Saves through a temporary file, so a crash never leaves half a file. Only the owner can read
/// it on Unix.
pub fn save(file: &Path, c: &Credentials) -> Result<()> {
    let write = || -> std::io::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = file.with_extension("json.tmp");
        std::fs::remove_file(&tmp).ok(); // the mode below only applies to a new file
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(c)?)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(tmp, file)
    };
    write().with_context(|| format!("saving {}", file.display()))
}

/// Forgets the key. No file is fine.
pub fn remove(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(|| format!("removing {}", file.display())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_loads_and_removes() {
        let dir = std::env::temp_dir().join(format!("qsorder-cred-{}", std::process::id()));
        let file = file_for(&dir.join("config.json"));
        assert_eq!(file, dir.join("credentials.json"));
        assert!(load(&file).unwrap().is_none());
        let c = Credentials {
            server: "http://127.0.0.1:1".into(),
            key: "qsk_abc_secret".into(),
            key_id: "abc".into(),
            created_at: "2026-12-15T10:00:00Z".into(),
        };
        save(&file, &c).unwrap();
        save(&file, &c).unwrap(); // over an existing file
        assert_eq!(load(&file).unwrap(), Some(c.clone()));
        assert!(!format!("{c:?}").contains("secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        remove(&file).unwrap();
        remove(&file).unwrap();
        assert!(load(&file).unwrap().is_none());
        std::fs::write(&file, "{ nope").unwrap();
        assert!(load(&file).is_err());
        std::fs::remove_dir_all(dir).ok();
    }
}
