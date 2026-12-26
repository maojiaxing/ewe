use super::{APP_ID, AuthorizedExtension, ExtensionBuilder, Target};
use crate::mods::signer::LocalSigner;
use anyhow::{Context, Result, ensure};
use ewe_core::copy_store::write_atomic;
use nsh_package::{ApiVersion, App, Contents, Extension};
use serde::{Deserialize, Serialize};
use std::{fs, io::ErrorKind, path::Path};

#[derive(Debug)]
pub enum SignedExtension {
    Current { build: u64 },
    Candidate { build: u64, bytes: Vec<u8> },
}

#[derive(Default, Serialize, Deserialize)]
struct Reservation {
    build: u64,
    // Keep the previous signed identity across unsuccessful compilation attempts.
    signed: Option<(String, String)>,
}

// Never hold the installation lock across an await. Failed builds consume their reservation.
fn locked<T>(
    updates: &Path,
    id: &str,
    f: impl FnOnce(&Path, Reservation) -> Result<T>,
) -> Result<T> {
    let dir = updates.join("ewe-builds");
    fs::create_dir_all(&dir)?;
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("lock"))?;
    file.lock()?;
    let path = dir.join(format!("{id}.json"));
    let state = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(err) if err.kind() == ErrorKind::NotFound => Reservation::default(),
        Err(err) => return Err(err.into()),
    };
    f(&path, state)
}

impl ExtensionBuilder {
    /// `updates` is NSH's per-application updates_dir. Publication to next.nshpkg must
    /// recheck source, revision and approval; a signed candidate is not an installation.
    pub async fn build_extension(
        &mut self,
        ext: &AuthorizedExtension,
        updates: &Path,
        signer: &LocalSigner,
    ) -> Result<SignedExtension> {
        let manifest = ext.manifest();
        let id = &manifest.id;
        let revision = Self::revision(ext.files(), Target::Desktop, Some(ext));
        let header = Extension::new(APP_ID, ApiVersion::new(1, 0));
        let (build, current) = locked(updates, id, |path, old| {
            let trust = signer.open_trust_store(&updates.join("trust"))?;
            let mut floor = trust.accepted_build(id).unwrap_or_default();
            let current = updates.join("extensions").join(id).join("current.nshpkg");
            match fs::read(current) {
                Ok(bytes) => {
                    let verified = trust.verify(&bytes, nsh_package::RUNTIME_VERSION)?;
                    ensure!(
                        verified.app.id == *id && verified.extension.as_ref() == Some(&header),
                        "安装包与宿主或扩展 ID 不匹配"
                    );
                    let installed = verified.app.build;
                    if installed == floor
                        && old
                            .signed
                            .as_ref()
                            .is_some_and(|(rev, hash)| rev == &revision && hash == &verified.sha256)
                    {
                        return Ok((installed, true));
                    }
                    floor = floor.max(installed);
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            let build = old
                .build
                .max(floor)
                .checked_add(1)
                .context("扩展构建号已耗尽")?;
            let next = Reservation { build, ..old };
            write_atomic(path, &serde_json::to_vec(&next)?)?;
            Ok((build, false))
        })?;
        if current {
            return Ok(SignedExtension::Current { build });
        }
        let module = self.extension(ext, Target::Desktop).await?;
        let mut contents = Contents::new(
            App {
                id: id.clone(),
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                build,
            },
            module.code.clone(),
        )
        .min_runtime(nsh_package::RUNTIME_VERSION)
        .extension(header);
        for (path, data) in &module.assets {
            contents = contents.asset(path, data.clone());
        }
        if let Some(map) = &module.source_map {
            contents = contents.source_map(map.clone());
        }
        let bytes = nsh_package::build(&contents, &signer.release_key, &signer.release_cert)?;
        locked(updates, id, |path, mut state| {
            ensure!(state.build == build, "已被更新的构建取代");
            state.signed = Some((revision, nsh_package::identity(&bytes)?));
            write_atomic(path, &serde_json::to_vec(&state)?)
        })?;
        Ok(SignedExtension::Candidate { build, bytes })
    }
}
