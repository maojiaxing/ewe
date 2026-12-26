//! 草稿只接受两个平面文件。读取时逐级验证目录，永不跟随工作区中的符号链接或 Win32 重解析点。

use crate::inspect_socket as ipc;
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) type Files = BTreeMap<String, Vec<u8>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileId {
    pub volume: u64,
    pub index: u64,
}

pub(crate) fn private_root(base: &Path, sub: &str) -> Result<PathBuf> {
    let root = ipc::prepare(base.join("devtools"), true)?;
    ipc::prepare(root.join(sub), true)
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(crate) fn hashes(files: &Files) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(name, bytes)| (name.clone(), digest(bytes)))
        .collect()
}

#[cfg(unix)]
mod unix_fs {
    use super::{FileId, Files, digest};
    use anyhow::{Result, ensure};
    use rustix::fs::{self as at, FileType, Mode, OFlags};
    use std::collections::BTreeMap;
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};

    const READ: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC)
        .union(OFlags::NONBLOCK);

    pub(crate) fn mkdir(path: &Path) -> Result<()> {
        Ok(fs::DirBuilder::new().mode(0o700).create(path)?)
    }

    pub(crate) fn write_new(path: &Path, content: &[u8], editable: bool) -> Result<()> {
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

    pub(crate) fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
        read_at(
            at::CWD,
            path.to_str()
                .ok_or_else(|| anyhow::anyhow!("invalid path"))?,
            limit,
        )
    }

    pub(crate) fn file_id_no_follow(path: &Path) -> Result<FileId> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "not a regular file: {}", path.display());
        Ok(FileId {
            volume: meta.dev(),
            index: meta.ino(),
        })
    }

    pub(crate) fn remove_file_if_id(path: &Path, expected: FileId) {
        if file_id_no_follow(path).ok() == Some(expected) {
            let _ = fs::remove_file(path);
        }
    }

    /// 保存创建时的目录身份，不能把随后替换到同一路径的目录当成本次草稿删除。
    pub(crate) struct Tree {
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
                    "mod.json" | "extension.json" => 16 * 1024,
                    "index.tsx" => 256 * 1024,
                    _ => anyhow::bail!("unsupported file"),
                };
                ensure!(entry.file_type() == FileType::RegularFile);
                files.insert(file.into(), read_at(&dir, file, limit)?);
            }
            ensure!(
                files.len() == 2
                    && files.contains_key("index.tsx")
                    && (files.contains_key("mod.json") ^ files.contains_key("extension.json"))
            );
            Ok(files)
        }

        pub fn matches(&self, hashes: &BTreeMap<String, String>) -> bool {
            self.verify().is_ok()
                && fs::read_dir(&self.path).is_ok_and(|entries| entries.count() == hashes.len())
                && hashes.iter().all(|(name, hash)| {
                    read_at(&self.fd, name, 16 * 1024 * 1024)
                        .is_ok_and(|bytes| digest(&bytes) == *hash)
                })
        }
    }
}

#[cfg(windows)]
mod win_fs {
    use super::{FileId, Files, digest};
    use crate::inspect_socket::win;
    use anyhow::{Result, ensure};
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::windows::io::{AsRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    pub(crate) fn mkdir(path: &Path) -> Result<()> {
        win::create_private_dir(path)
    }

    pub(crate) fn write_new(path: &Path, content: &[u8], editable: bool) -> Result<()> {
        win::write_new_file(path, content, editable, true)
    }

    pub(crate) fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
        let (buf, _) = win::read_regular_no_reparse(path, limit, false)?;
        Ok(buf)
    }

    pub(crate) fn file_id_no_follow(path: &Path) -> Result<FileId> {
        let file = win::open_file_no_reparse(
            path,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            OPEN_EXISTING,
            0,
            None,
        )?;
        let info = win::file_info(file.as_raw_handle() as HANDLE)?;
        let (volume, index) = win::info_file_id(&info);
        Ok(FileId { volume, index })
    }

    pub(crate) fn remove_file_if_id(path: &Path, expected: FileId) {
        if file_id_no_follow(path).ok() == Some(expected) {
            let _ = win::remove_readonly_file(path);
        }
    }

    fn remove_children_no_reparse(dir: &Path) -> Result<()> {
        let (_dir_handle, _) = win::open_dir_no_reparse(dir, false)?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let child = entry.path();
            if let Ok((_sub, info)) = win::open_dir_no_reparse(&child, false) {
                ensure!(info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0);
                ensure!(info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0);
                remove_children_no_reparse(&child)?;
                drop(_sub);
                fs::remove_dir(&child)?;
            } else {
                // 仅删除非重解析点普通文件（清除只读位后再删）
                let _ = file_id_no_follow(&child)?;
                win::remove_readonly_file(&child)?;
            }
        }
        Ok(())
    }

    /// 保存创建时的目录身份，不能把随后替换到同一路径的目录/重解析点当成本次草稿删除。
    pub(crate) struct Tree {
        pub path: PathBuf,
        id: FileId,
        handle: Mutex<Option<OwnedHandle>>,
    }

    impl Tree {
        pub fn new(path: PathBuf) -> Result<Self> {
            mkdir(&path)?;
            let (handle, info) = win::open_dir_no_reparse(&path, true)?;
            let (volume, index) = win::info_file_id(&info);
            Ok(Self {
                path,
                id: FileId { volume, index },
                handle: Mutex::new(Some(handle)),
            })
        }

        fn verify(&self) -> Result<()> {
            let (_h, info) = win::open_dir_no_reparse(&self.path, false)?;
            let (volume, index) = win::info_file_id(&info);
            ensure!(FileId { volume, index } == self.id);
            Ok(())
        }

        pub fn discard(&self) -> Result<()> {
            self.verify()?;
            remove_children_no_reparse(&self.path)?;
            // Windows 上须先释放自身目录句柄，再删除该空目录
            self.handle.lock().unwrap().take();
            fs::remove_dir(&self.path)?;
            Ok(())
        }

        pub fn snapshot(&self, name: &str) -> Result<Files> {
            self.verify()?;
            let work_path = self.path.join("work");
            let (_work_handle, work_info) = win::open_dir_no_reparse(&work_path, false)?;
            let work_id = win::info_file_id(&work_info);
            let dir_path = work_path.join(name);
            let (_dir_handle, dir_info) = win::open_dir_no_reparse(&dir_path, false)?;
            let dir_id = win::info_file_id(&dir_info);

            let mut files = Files::new();
            for entry in fs::read_dir(&dir_path)? {
                let entry = entry?;
                let os_name = entry.file_name();
                let file = os_name
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid file name"))?;
                let limit = match file {
                    "mod.json" | "extension.json" => 16 * 1024,
                    "index.tsx" => 256 * 1024,
                    _ => anyhow::bail!("unsupported file"),
                };
                let (bytes, _) = win::read_regular_no_reparse(&dir_path.join(file), limit, false)?;
                files.insert(file.into(), bytes);
            }
            ensure!(
                files.len() == 2
                    && files.contains_key("index.tsx")
                    && (files.contains_key("mod.json") ^ files.contains_key("extension.json"))
            );
            // 复核目录链路未在读取窗口内被替换
            self.verify()?;
            let (_, work_after) = win::open_dir_no_reparse(&work_path, false)?;
            ensure!(win::info_file_id(&work_after) == work_id);
            let (_, dir_after) = win::open_dir_no_reparse(&dir_path, false)?;
            ensure!(win::info_file_id(&dir_after) == dir_id);
            Ok(files)
        }

        pub fn matches(&self, hashes: &BTreeMap<String, String>) -> bool {
            self.verify().is_ok()
                && fs::read_dir(&self.path).is_ok_and(|entries| entries.count() == hashes.len())
                && hashes.iter().all(|(name, hash)| {
                    win::read_regular_no_reparse(&self.path.join(name), 16 * 1024 * 1024, false)
                        .is_ok_and(|(bytes, _)| digest(&bytes) == *hash)
                })
        }
    }
}

#[cfg(unix)]
pub(crate) use unix_fs::*;
#[cfg(windows)]
pub(crate) use win_fs::*;

#[cfg(unix)]
#[test]
fn snapshot_rejects_links_extras_and_replaced_directories() -> Result<()> {
    use std::fs;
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

#[cfg(windows)]
#[test]
fn windows_snapshot_rejects_hardlinks_extras_and_replaced_directories() -> Result<()> {
    use std::fs;
    let tree = Tree::new(std::env::temp_dir().join(ulid::Ulid::new().to_string()))?;
    let work = tree.path.join("work");
    let dir = work.join("stats");
    fs::create_dir_all(&dir)?;
    let src = dir.join("index.tsx");
    let manifest = dir.join("mod.json");
    fs::write(&manifest, "{}")?;
    fs::hard_link(&manifest, &src)?;
    assert!(tree.snapshot("stats").is_err());
    fs::remove_file(&src)?;
    fs::write(&src, "test")?;
    assert!(tree.snapshot("stats").is_ok());
    fs::write(dir.join("Cargo.toml"), "")?;
    assert!(tree.snapshot("stats").is_err());
    fs::remove_file(dir.join("Cargo.toml"))?;
    write_new(&tree.path.join("readonly.txt"), b"ro", false)?;
    tree.discard()?;
    assert!(!tree.path.exists());
    Ok(())
}
