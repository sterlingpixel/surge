//! Paired-device store. Pairing = both users confirmed the same 6-digit code;
//! afterwards the peer's device id is trusted and connects without prompts.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::RwLock,
};

use anyhow::Result;

use crate::identity::DeviceId;

#[derive(Debug, Default)]
pub struct TrustStore {
    path: Option<PathBuf>,
    peers: RwLock<BTreeMap<DeviceId, String>>,
}

impl TrustStore {
    /// In-memory store (tests, guest sessions).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Load from `path` (a missing file means "no trusted peers yet").
    /// Format: one `<hex id>\t<name>` per line.
    pub fn load(path: &Path) -> Result<Self> {
        let mut peers = BTreeMap::new();
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let mut it = line.splitn(2, '\t');
                if let (Some(id), name) = (it.next(), it.next()) {
                    if let Ok(id) = id.parse::<DeviceId>() {
                        peers.insert(id, name.unwrap_or("").to_string());
                    }
                }
            }
        }
        Ok(Self { path: Some(path.to_path_buf()), peers: RwLock::new(peers) })
    }

    pub fn is_trusted(&self, id: &DeviceId) -> bool {
        self.peers.read().unwrap().contains_key(id)
    }

    pub fn name_of(&self, id: &DeviceId) -> Option<String> {
        self.peers.read().unwrap().get(id).cloned()
    }

    pub fn trust(&self, id: DeviceId, name: &str) -> Result<()> {
        let clean: String = name.chars().filter(|c| !c.is_control()).collect();
        self.peers.write().unwrap().insert(id, clean);
        self.save()
    }

    pub fn revoke(&self, id: &DeviceId) -> Result<bool> {
        let removed = self.peers.write().unwrap().remove(id).is_some();
        self.save()?;
        Ok(removed)
    }

    pub fn list(&self) -> Vec<(DeviceId, String)> {
        self.peers.read().unwrap().iter().map(|(k, v)| (*k, v.clone())).collect()
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = String::new();
        for (id, name) in self.peers.read().unwrap().iter() {
            out.push_str(&format!("{id}\t{name}\n"));
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, out)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Identity;

    #[test]
    fn trust_persists_and_revokes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("trusted.tsv");
        let id = Identity::ephemeral().unwrap().device_id();
        let other = Identity::ephemeral().unwrap().device_id();
        {
            let t = TrustStore::load(&p).unwrap();
            assert!(!t.is_trusted(&id));
            t.trust(id, "Pixel 9").unwrap();
        }
        let t = TrustStore::load(&p).unwrap();
        assert!(t.is_trusted(&id));
        assert!(!t.is_trusted(&other));
        assert_eq!(t.name_of(&id).as_deref(), Some("Pixel 9"));
        assert!(t.revoke(&id).unwrap());
        assert!(!TrustStore::load(&p).unwrap().is_trusted(&id));
    }
}
