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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn try_sign_test_pkg(
        signer: &LocalSigner,
        app_id: &str,
    ) -> std::result::Result<Vec<u8>, nsh_package::Error> {
        let contents = nsh_package::Contents::new(
            nsh_package::App {
                id: app_id.to_string(),
                name: "Test".to_string(),
                version: "0.1.0".to_string(),
                build: 1,
            },
            "export default {};".to_string(),
        )
        .min_runtime(nsh_package::RUNTIME_VERSION);
        nsh_package::build(&contents, &signer.release_key, &signer.release_cert)
    }

    fn sign_test_pkg(signer: &LocalSigner, app_id: &str) -> Vec<u8> {
        try_sign_test_pkg(signer, app_id).unwrap()
    }

    #[test]
    fn load_or_init_generates_reloads_enforces_unix_modes_and_verifies_scoped_packages() {
        let base = temp_dir("ewe-signer-init");
        let keys_dir = base.join("keys");
        let trust_dir = base.join("trust");

        // 1. 首次初始化生成 Ed25519 密钥与证书，且 Unix 权限严格受限（目录 0700、私钥 0600）
        let first = LocalSigner::load_or_init(&keys_dir).unwrap();
        assert!(keys_dir.join("root.secret").is_file());
        assert!(keys_dir.join("release.secret").is_file());
        assert!(keys_dir.join("release.cert").is_file());

        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(&keys_dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(
                fs::metadata(keys_dir.join("root.secret"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(keys_dir.join("release.secret"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        // 2. 二次加载幂等复用同一套密钥与证书
        let second = LocalSigner::load_or_init(&keys_dir).unwrap();
        assert_eq!(first.root_pub, second.root_pub);
        assert_eq!(first.release_key.to_base64(), second.release_key.to_base64());
        assert_eq!(first.release_cert.to_json(), second.release_cert.to_json());

        // 3. TrustStore 放行证书作用域内的 mod.local.* 与 frame.ewe.*，拒绝越权命名空间及陌生签发者
        let store = second.open_trust_store(&trust_dir).unwrap();
        let mod_pkg = sign_test_pkg(&second, "mod.local.details");
        assert!(store.verify(&mod_pkg, nsh_package::RUNTIME_VERSION).is_ok());

        let frame_pkg = sign_test_pkg(&second, "frame.ewe.settings");
        assert!(
            store
                .verify(&frame_pkg, nsh_package::RUNTIME_VERSION)
                .is_ok()
        );

        assert!(
            try_sign_test_pkg(&second, "mod.external.evil").is_err(),
            "certificate scoped to mod.local.*/frame.ewe.* must reject signing other app ids"
        );

        let other_dir = base.join("other-keys");
        let other_signer = LocalSigner::load_or_init(&other_dir).unwrap();
        let untrusted_pkg = sign_test_pkg(&other_signer, "mod.local.details");
        assert!(
            store
                .verify(&untrusted_pkg, nsh_package::RUNTIME_VERSION)
                .is_err(),
            "TrustStore must reject packages signed by a different root"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn load_or_init_errors_on_corrupt_files_and_regenerates_incomplete_triplet() {
        let base = temp_dir("ewe-signer-corrupt");
        let keys_dir = base.join("keys");
        let initial = LocalSigner::load_or_init(&keys_dir).unwrap();

        // 1. 损坏 release.cert 时返回 Err，避免静默覆盖已有密钥
        fs::write(keys_dir.join("release.cert"), "{not-valid-cert").unwrap();
        assert!(LocalSigner::load_or_init(&keys_dir).is_err());

        // 2. 损坏 root.secret 时同样返回 Err
        fs::write(keys_dir.join("release.cert"), initial.release_cert.to_json()).unwrap();
        fs::write(keys_dir.join("root.secret"), "!!!invalid-base64!!!").unwrap();
        assert!(LocalSigner::load_or_init(&keys_dir).is_err());

        // 3. 缺少任一文件（未完整初始化）时重新生成一致的新密钥与证书
        fs::remove_file(keys_dir.join("release.cert")).unwrap();
        let regenerated = LocalSigner::load_or_init(&keys_dir).unwrap();
        assert_ne!(regenerated.root_pub, initial.root_pub);
        let store = regenerated.open_trust_store(&base.join("trust")).unwrap();
        let pkg = sign_test_pkg(&regenerated, "mod.local.reinit");
        assert!(store.verify(&pkg, nsh_package::RUNTIME_VERSION).is_ok());

        let _ = fs::remove_dir_all(&base);
    }
}
