//! 本机 Ed25519 Root/Release 密钥签发与持久化 TrustStore。

use anyhow::Result;
use nsh_package::{Certificate, PublicKey, SecretKey, TrustStore};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct LocalSigner {
    pub root_pub: PublicKey,
    pub release_key: SecretKey,
    pub release_cert: Certificate,
}

impl LocalSigner {
    pub fn load_or_init(keys_dir: &Path) -> Result<Self> {
        fs::create_dir_all(keys_dir)?;
        let root_path = keys_dir.join("root.secret");
        let rel_path = keys_dir.join("release.secret");
        let cert_path = keys_dir.join("release.cert");

        // NOTE(nsh 0.9.0): 若 SecretKey/Certificate 序列化方法名有微调，对照本地 cargo doc 对齐
        let (root, release, cert) = if root_path.exists() && rel_path.exists() && cert_path.exists() {
            (
                SecretKey::from_bytes(&fs::read(&root_path)?)?,
                SecretKey::from_bytes(&fs::read(&rel_path)?)?,
                Certificate::from_bytes(&fs::read(&cert_path)?)?,
            )
        } else {
            let root = SecretKey::generate();
            let release = SecretKey::generate();
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let cert = nsh_package::certify(
                &root,
                &release.public_key(),
                &["mod.local.*"],
                now.saturating_sub(60),
                now + 10 * 365 * 24 * 3600,
            )?;
            fs::write(&root_path, root.to_bytes())?;
            fs::write(&rel_path, release.to_bytes())?;
            fs::write(&cert_path, cert.to_bytes())?;
            (root, release, cert)
        };

        Ok(Self {
            root_pub: root.public_key(),
            release_key: release,
            release_cert: cert,
        })
    }

    pub fn open_trust_store(&self, state_dir: &Path) -> Result<TrustStore> {
        fs::create_dir_all(state_dir)?;
        let mut store = TrustStore::open(state_dir)?;
        store.trust_root(self.root_pub.clone());
        Ok(store)
    }
}
