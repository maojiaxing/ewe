//! 草稿只接受两个平面文件。读取时逐级打开目录，永不跟随工作区中的链接。
use super::ipc;
use anyhow::{Result, ensure};
use rustix::fs::{self as at, FileType, Mode, OFlags};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(super) type Files = BTreeMap<String, Vec<u8>>;
const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

pub(super) fn private_root(base: &Path, sub: &str) -> Result<PathBuf> {
    let root = ipc::prepare(base.join("devtools"), true)?;
    ipc::prepare(root.join(sub), true)
}

pub(super) fn mkdir(path: &Path) -> Result<()> {
    Ok(fs::DirBuilder::new().mode(0o700).create(path)?)
}

pub(super) fn write_new(path: &Path, content: &[u8], editable: bool) -> Result<()> {
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(if editable { 0o600 } else { 0o400 })
        .open(path)?;
    Ok(file.write_all(content)?)
}

fn read_at(dir: impl AsFd, name: &str, limit: usize) -> Result<Vec<u8>> {
    let file = File::from(at::openat(dir, name, READ, Mode::empty())?);
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.nlink() == 1 && meta.len() <= limit as u64);
    let mut buf = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() == meta.len() as usize);
    Ok(buf)
}

pub(super) fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    read_at(
        at::CWD,
        path.to_str()
            .ok_or_else(|| anyhow::anyhow!("invalid path"))?,
        limit,
    )
}

/// 保存创建时的目录身份，不能把随后替换到同一路径的目录当成本次草稿删除。
pub(super) struct Tree {
    pub path: PathBuf,
    fd: OwnedFd,
}

impl Tree {
    pub fn new(path: PathBuf) -> Result<Self> {
        mkdir(&path)?;
        let fd = at::open(&path, READ | OFlags::DIRECTORY, Mode::empty())?;
        Ok(Self { path, fd })
    }

    fn verify(&self) -> Result<()> {
        let meta = self.path.symlink_metadata()?;
        let original = at::fstat(&self.fd)?;
        ensure!(
            meta.is_dir()
                && meta.dev() == original.st_dev as u64
                && meta.ino() == original.st_ino as u64
        );
        Ok(())
    }

    pub fn discard(&self) -> Result<()> {
        self.verify()?;
        Ok(fs::remove_dir_all(&self.path)?)
    }

    pub fn snapshot(&self, name: &str) -> Result<Files> {
        self.verify()?;
        let work = at::openat(&self.fd, "work", READ | OFlags::DIRECTORY, Mode::empty())?;
        let dir = at::openat(&work, name, READ | OFlags::DIRECTORY, Mode::empty())?;
        let mut files = Files::new();
        for entry in at::Dir::read_from(&dir)? {
            let entry = entry?;
            let file = entry.file_name().to_str()?;
            let limit = match file {
                "." | ".." => continue,
                "mod.json" => 16 * 1024,
                "index.tsx" => 256 * 1024,
                _ => anyhow::bail!("unsupported file"),
            };
            ensure!(entry.file_type() == FileType::RegularFile);
            files.insert(file.into(), read_at(&dir, file, limit)?);
        }
        ensure!(files.len() == 2);
        Ok(files)
    }

    pub fn matches(&self, hashes: &BTreeMap<String, String>) -> bool {
        self.verify().is_ok()
            && fs::read_dir(&self.path).is_ok_and(|entries| entries.count() == hashes.len())
            && hashes.iter().all(|(name, hash)| {
                read_at(&self.fd, name, 16 * 1024 * 1024).is_ok_and(|bytes| digest(&bytes) == *hash)
            })
    }
}

pub(super) fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn hashes(files: &Files) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(name, bytes)| (name.clone(), digest(bytes)))
        .collect()
}

#[test]
fn snapshot_rejects_links_extras_and_replaced_directories() -> Result<()> {
    use std::os::unix::fs::symlink;
    let tree = Tree::new(std::env::temp_dir().join(ulid::Ulid::new().to_string()))?;
    let work = tree.path.join("work");
    let dir = work.join("stats");
    fs::create_dir_all(&dir)?;
    let src = dir.join("index.tsx");
    let manifest = dir.join("mod.json");
    fs::write(&manifest, "{}")?;
    symlink(&manifest, &src)?;
    assert!(tree.snapshot("stats").is_err());
    fs::remove_file(&src)?;
    fs::hard_link(&manifest, &src)?;
    assert!(tree.snapshot("stats").is_err());
    fs::remove_file(&src)?;
    fs::write(&src, "test")?;
    assert!(tree.snapshot("stats").is_ok());
    fs::write(dir.join("Cargo.toml"), "")?;
    assert!(tree.snapshot("stats").is_err());
    let moved = tree.path.with_extension("moved");
    fs::rename(&tree.path, &moved)?;
    symlink(&moved, &tree.path)?;
    assert!(tree.discard().is_err());
    assert!(manifest.exists());
    fs::remove_file(&tree.path)?;
    fs::remove_dir_all(moved)?;
    Ok(())
}
