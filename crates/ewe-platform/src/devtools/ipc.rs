//! Unix DevTools discovery, NDJSON transport and private CLI credentials.

use anyhow::{Result, ensure};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use rustix::process::geteuid;
use serde_json::Value;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

pub type Connection = BufReader<UnixStream>;

pub fn operation_id() -> String {
    ulid::Ulid::new().to_string()
}
const MAX_LINE: usize = 256 * 1024;
const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);

fn valid_id(id: &str) -> bool {
    id.len() == 26
        && id.as_bytes()[0] <= b'7'
        && id
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

fn private(stat: &Stat, kind: FileType, mode: Mode) -> bool {
    stat.st_uid == geteuid().as_raw()
        && FileType::from_raw_mode(stat.st_mode) == kind
        && Mode::from_raw_mode(stat.st_mode) == mode
}

fn open_dir(path: &Path) -> Result<OwnedFd> {
    let fd = fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    ensure!(
        private(&fs::fstat(&fd)?, FileType::Directory, Mode::RWXU),
        "DevTools requires a user-owned 0700 runtime directory"
    );
    Ok(fd)
}

pub(super) fn prepare(path: PathBuf, create: bool) -> Result<PathBuf> {
    if create {
        match fs::mkdir(&path, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(err) => return Err(err.into()),
        }
    } else if matches!(fs::lstat(&path), Err(Errno::NOENT)) {
        return Ok(path);
    }
    open_dir(&path)?;
    Ok(path)
}

pub fn runtime_dir(create: bool) -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && root.is_absolute()
        && open_dir(&root).is_ok()
        && std::os::unix::net::SocketAddr::from_pathname(
            root.join("ewe/dev-00000000000000000000000000.sock"),
        )
        .is_ok()
        && let Ok(dir) = prepare(root.join("ewe"), create)
    {
        return Ok(dir);
    }
    prepare(
        format!("/tmp/ewe-dev-{}", geteuid().as_raw()).into(),
        create,
    )
}

pub fn instances(dir: &Path) -> Result<Vec<String>> {
    if matches!(fs::lstat(dir), Err(Errno::NOENT)) {
        return Ok(Vec::new());
    }
    let fd = open_dir(dir)?;
    let mut ids = Vec::new();
    for entry in fs::Dir::read_from(&fd)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().to_str()
            && let Some(id) = name
                .strip_prefix("dev-")
                .and_then(|s| s.strip_suffix(".sock"))
            && valid_id(id)
            && let Ok(stat) = fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW)
            && private(&stat, FileType::Socket, PRIVATE)
        {
            ids.push(id.to_owned());
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

pub struct Endpoint {
    dir: OwnedFd,
    name: String,
    socket: Stat,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        if let Ok(stat) = fs::statat(&self.dir, &self.name, AtFlags::SYMLINK_NOFOLLOW)
            && stat.st_dev == self.socket.st_dev
            && stat.st_ino == self.socket.st_ino
            && FileType::from_raw_mode(stat.st_mode).is_socket()
        {
            let _ = fs::unlinkat(&self.dir, &self.name, AtFlags::empty());
        }
    }
}

pub fn listen(dir: &Path, instance: &str) -> Result<(UnixListener, Endpoint)> {
    ensure!(valid_id(instance), "invalid DevTools instance ID");
    let fd = open_dir(dir)?;
    let name = format!("dev-{instance}.sock");
    let listener = UnixListener::bind(dir.join(&name))?;
    let socket = fs::statat(&fd, &name, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        FileType::from_raw_mode(socket.st_mode).is_socket(),
        "invalid DevTools socket"
    );
    let endpoint = Endpoint {
        dir: fd,
        name,
        socket,
    };
    fs::chmodat(&endpoint.dir, &endpoint.name, PRIVATE, AtFlags::empty())?;
    Ok((listener, endpoint))
}

pub async fn connect(dir: &Path, instance: &str) -> Result<Connection> {
    ensure!(valid_id(instance), "invalid DevTools instance ID");
    let fd = open_dir(dir)?;
    let name = format!("dev-{instance}.sock");
    let stat = fs::statat(&fd, &name, AtFlags::SYMLINK_NOFOLLOW)?;
    ensure!(
        private(&stat, FileType::Socket, PRIVATE),
        "invalid DevTools socket"
    );
    let stream = UnixStream::connect(dir.join(name)).await?;
    check_peer(&stream)?;
    Ok(Connection::new(stream))
}

pub fn check_peer(stream: &UnixStream) -> Result<()> {
    ensure!(
        stream.peer_cred()?.uid() == geteuid().as_raw(),
        "wrong DevTools peer UID"
    );
    Ok(())
}

pub async fn read(stream: &mut Connection) -> Result<Value> {
    let mut line = Vec::new();
    stream
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(
        line.pop() == Some(b'\n'),
        "incomplete or oversized DevTools message"
    );
    Ok(serde_json::from_slice(&line)?)
}

pub async fn write(stream: &mut Connection, value: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    ensure!(line.len() <= MAX_LINE, "DevTools message too large");
    line.push(b'\n');
    stream.write_all(&line).await?;
    Ok(())
}

fn credential(dir: &Path, instance: &str, view: &str) -> Result<(OwnedFd, String)> {
    ensure!(
        valid_id(instance) && valid_id(view),
        "invalid DevTools instance or view ID"
    );
    let fd = open_dir(dir)?;
    let name = format!("dev-{instance}-{view}.token");
    match fs::statat(&fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => check_token(&stat)?,
        Err(Errno::NOENT) => {}
        Err(err) => return Err(err.into()),
    }
    Ok((fd, name))
}

fn check_token(stat: &Stat) -> Result<()> {
    ensure!(
        private(stat, FileType::RegularFile, PRIVATE) && stat.st_nlink == 1 && stat.st_size <= 128,
        "invalid DevTools credential file"
    );
    Ok(())
}

pub fn save_token(dir: &Path, instance: &str, view: &str, token: &str) -> Result<()> {
    let (fd, name) = credential(dir, instance, view)?;
    let tmp = format!(".{name}.{}", std::process::id());
    let mut file = File::from(fs::openat(
        &fd,
        &tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        PRIVATE,
    )?);
    let result = (|| -> Result<()> {
        file.write_all(token.as_bytes())?;
        fs::renameat(&fd, &tmp, &fd, &name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::unlinkat(&fd, &tmp, AtFlags::empty());
    }
    result
}

pub fn token(dir: &Path, instance: &str, view: &str) -> Result<String> {
    let (fd, name) = credential(dir, instance, view)?;
    let mut file = File::from(fs::openat(
        fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    check_token(&fs::fstat(&file)?)?;
    let mut token = String::new();
    file.read_to_string(&mut token)?;
    Ok(token)
}

pub fn forget(dir: &Path, instance: &str, view: &str) -> Result<()> {
    let (fd, name) = credential(dir, instance, view)?;
    match fs::unlinkat(fd, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const A: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const B: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAW";

    #[test]
    fn canonical_ulids_only() {
        assert!(valid_id(A));
        assert!(!valid_id(&A.to_lowercase()));
        assert!(!valid_id(&A.replace('0', "8")));
        assert!(!valid_id(&A.replace('A', "I")));
        assert!(!valid_id("../view"));
    }

    #[tokio::test]
    async fn private_discovery_and_credentials() -> Result<()> {
        let dir = PathBuf::from(format!("/tmp/ewe-ipc-test-{}", std::process::id()));
        assert!(instances(&dir)?.is_empty());
        assert!(!dir.exists());
        prepare(dir.clone(), true)?;
        let (_b, guard_b) = listen(&dir, B)?;
        let (a, guard_a) = listen(&dir, A)?;
        assert_eq!(instances(&dir)?, [A, B]);
        assert!(listen(&dir, A).is_err());
        let _client = connect(&dir, A).await?;
        check_peer(&a.accept().await?.0)?;
        drop(guard_b);
        assert_eq!(instances(&dir)?, [A]);
        let path = dir.join(format!("dev-{A}.sock"));
        fs::chmod(&path, Mode::RWXU)?;
        assert!(connect(&dir, A).await.is_err());
        std::fs::remove_file(&path)?;
        std::fs::write(&path, "replacement")?;
        drop(guard_a);
        assert!(path.exists());
        save_token(&dir, A, B, "first")?;
        save_token(&dir, A, B, "second")?;
        assert_eq!(token(&dir, A, B)?, "second");
        forget(&dir, A, B)?;
        assert!(token(&dir, A, B).is_err());
        symlink(&path, dir.join(credential(&dir, A, B)?.1))?;
        assert!(save_token(&dir, A, B, "third").is_err());
        assert!(token(&dir, A, B).is_err());
        assert!(forget(&dir, A, B).is_err());
        assert_eq!(std::fs::read_to_string(path)?, "replacement");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn preserves_pipeline_and_rejects_oversize() -> Result<()> {
        let (tx, rx) = UnixStream::pair()?;
        let (mut tx, mut rx) = (Connection::new(tx), Connection::new(rx));
        tx.write_all(b"1\n2\n").await?;
        assert_eq!(read(&mut rx).await?, 1);
        assert_eq!(read(&mut rx).await?, 2);
        assert!(
            write(&mut tx, &Value::String("x".repeat(MAX_LINE)))
                .await
                .is_err()
        );
        let bytes = vec![b'x'; MAX_LINE + 1];
        let (sent, received) = tokio::join!(tx.write_all(&bytes), read(&mut rx));
        sent?;
        assert!(received.is_err());
        Ok(())
    }
}
