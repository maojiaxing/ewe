//! 本机 Ed25519 Root/Release 密钥签发与持久化 TrustStore。

use anyhow::Result;
use nsh_package::{Certificate, PublicKey, SecretKey, TrustStore};
use std::fs;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn write_secret_file(path: &Path, content: &str) -> Result<()> {
    #[cfg(unix)]
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content.as_bytes())?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, content)?;
    }
    Ok(())
}

pub struct LocalSigner {
    pub root_pub: PublicKey,
    pub release_key: SecretKey,
    pub release_cert: Certificate,
}

impl LocalSigner {
    pub fn load_or_init(keys_dir: &Path) -> Result<Self> {
        fs::create_dir_all(keys_dir)?;
        #[cfg(unix)]
        fs::set_permissions(keys_dir, fs::Permissions::from_mode(0o700))?;
        let root_path = keys_dir.join("root.secret");
        let rel_path = keys_dir.join("release.secret");
        let cert_path = keys_dir.join("release.cert");

        let (root, release, cert) = if root_path.exists() && rel_path.exists() && cert_path.exists()
        {
            (
                SecretKey::from_base64(&fs::read_to_string(&root_path)?)?,
                SecretKey::from_base64(&fs::read_to_string(&rel_path)?)?,
                Certificate::from_json(&fs::read_to_string(&cert_path)?)?,
            )
        } else {
            let root = SecretKey::generate()?;
            let release = SecretKey::generate()?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let cert = nsh_package::certify(
                &root,
                &release.public(),
                &["mod.local.*".to_string(), "frame.ewe.*".to_string()],
                now.saturating_sub(60),
                now + 10 * 365 * 24 * 3600,
            );
            write_secret_file(&root_path, &root.to_base64())?;
            write_secret_file(&rel_path, &release.to_base64())?;
            fs::write(&cert_path, cert.to_json())?;
            (root, release, cert)
        };

        Ok(Self {
            root_pub: root.public(),
            release_key: release,
            release_cert: cert,
        })
    }

    pub fn open_trust_store(&self, state_dir: &Path) -> Result<TrustStore> {
        fs::create_dir_all(state_dir)?;
        let mut store = TrustStore::open(state_dir)?;
        store.add_root(self.root_pub);
        Ok(store)
    }
}
