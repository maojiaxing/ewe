//! 本机 DevTools 发现、NDJSON 传输与私有 CLI 凭据（Unix Domain Socket / Windows Named Pipe）。

use anyhow::{Result, ensure};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub const AGENT_HANDLE_ENV: &str = "EWE_DEV_AGENT_HANDLE";

pub fn operation_id() -> String {
    ulid::Ulid::new().to_string()
}

const MAX_LINE: usize = 256 * 1024;
const MAX_AGENT_HANDLE_BYTES: usize = 1024;

fn valid_id(id: &str) -> bool {
    id.len() == 26
        && id.as_bytes()[0] <= b'7'
        && id
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

#[cfg(any(windows, test))]
fn pipe_name_for(instance: &str) -> String {
    format!(r"\\.\pipe\ewe-dev-{instance}")
}

#[cfg(any(windows, test))]
fn pipe_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;{sid})")
}

#[cfg(any(windows, test))]
fn dir_sddl(sid: &str) -> String {
    format!("D:P(A;OICI;GA;;;{sid})")
}

#[cfg(any(windows, test))]
fn file_sddl(sid: &str) -> String {
    format!("D:P(A;;GA;;;{sid})")
}

#[cfg(unix)]
mod unix_impl {
    use super::{Connection, valid_id};
    use anyhow::{Result, ensure};
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
    use rustix::io::Errno;
    use rustix::process::geteuid;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::path::{Path, PathBuf};
    use tokio::net::{UnixListener, UnixStream};

    pub type Stream = UnixStream;

    pub struct Listener(UnixListener);

    impl Listener {
        pub async fn accept(&mut self) -> std::io::Result<(Stream, ())> {
            let (stream, _) = self.0.accept().await?;
            Ok((stream, ()))
        }
    }

    const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);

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

    pub fn prepare(path: PathBuf, create: bool) -> Result<PathBuf> {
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

    pub fn listen(dir: &Path, instance: &str) -> Result<(Listener, Endpoint)> {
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
        Ok((Listener(listener), endpoint))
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

    pub fn check_peer(stream: &Stream) -> Result<()> {
        ensure!(
            stream.peer_cred()?.uid() == geteuid().as_raw(),
            "wrong DevTools peer UID"
        );
        Ok(())
    }

    pub(super) fn credential(dir: &Path, instance: &str, view: &str) -> Result<(OwnedFd, String)> {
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
            private(stat, FileType::RegularFile, PRIVATE)
                && stat.st_nlink == 1
                && stat.st_size <= 128,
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

    pub fn save_agent_handle(
        dir: &Path,
        grant_id: &str,
        payload: &serde_json::Value,
    ) -> Result<PathBuf> {
        ensure!(valid_id(grant_id), "invalid DevTools agent grant ID");
        let bytes = serde_json::to_vec(payload)?;
        ensure!(
            bytes.len() <= super::MAX_AGENT_HANDLE_BYTES,
            "DevTools agent handle payload too large"
        );
        let fd = open_dir(dir)?;
        let name = format!("dev-agent-{grant_id}.handle");
        let mut file = File::from(fs::openat(
            &fd,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            PRIVATE,
        )?);
        if let Err(err) = file.write_all(&bytes) {
            let _ = fs::unlinkat(&fd, &name, AtFlags::empty());
            return Err(err.into());
        }
        Ok(dir.join(name))
    }

    pub fn read_agent_handle(path: &Path) -> Result<serde_json::Value> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid DevTools agent handle path"))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid DevTools agent handle filename"))?;
        let grant_id = name
            .strip_prefix("dev-agent-")
            .and_then(|s| s.strip_suffix(".handle"))
            .ok_or_else(|| anyhow::anyhow!("invalid DevTools agent handle filename"))?;
        ensure!(valid_id(grant_id), "invalid DevTools agent grant ID");
        let dir_fd = open_dir(parent)?;
        let mut file = File::from(fs::openat(
            &dir_fd,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let stat = fs::fstat(&file)?;
        ensure!(
            private(&stat, FileType::RegularFile, PRIVATE)
                && stat.st_nlink == 1
                && stat.st_size <= super::MAX_AGENT_HANDLE_BYTES as i64,
            "invalid DevTools agent handle file"
        );
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub fn remove_agent_handle(path: &Path) {
        let Some(parent) = path.parent() else { return };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let Some(grant_id) = name
            .strip_prefix("dev-agent-")
            .and_then(|s| s.strip_suffix(".handle"))
        else {
            return;
        };
        if !valid_id(grant_id) {
            return;
        }
        if let Ok(dir_fd) = open_dir(parent)
            && let Ok(stat) = fs::statat(&dir_fd, name, AtFlags::SYMLINK_NOFOLLOW)
            && private(&stat, FileType::RegularFile, PRIVATE)
            && stat.st_nlink == 1
        {
            let _ = fs::unlinkat(&dir_fd, name, AtFlags::empty());
        }
    }
}

#[cfg(windows)]
mod win_impl {
    use super::{Connection, dir_sddl, file_sddl, pipe_name_for, pipe_sddl, valid_id};
    use anyhow::{Context, Result, anyhow, bail, ensure};
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::ptr;
    use std::task::{Context as TaskContext, Poll};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
        ERROR_PIPE_BUSY, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetTokenInformation,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
        GetFileInformationByHandle, GetFileType, LOCKFILE_EXCLUSIVE_LOCK,
        LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT, SetFileAttributesW,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const MAX_PIPE_INSTANCES: usize = 64;

    pub(crate) mod win {
        use super::*;

        pub(crate) fn wide(s: &OsStr) -> Vec<u16> {
            s.encode_wide().chain(Some(0)).collect()
        }

        pub(crate) fn wide_str(s: &str) -> Vec<u16> {
            wide(OsStr::new(s))
        }

        struct RawHandleGuard(HANDLE);

        impl Drop for RawHandleGuard {
            fn drop(&mut self) {
                if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        struct LocalFreeGuard(*mut c_void);

        impl Drop for LocalFreeGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        LocalFree(self.0);
                    }
                }
            }
        }

        pub(crate) struct TokenUserSid {
            // 堆上固定地址、usize 对齐的缓冲，使 `TOKEN_USER.User.Sid` 指针在整个生命周期内保持有效
            buf: Box<[usize]>,
        }

        impl TokenUserSid {
            fn from_token(token: HANDLE) -> Result<Self> {
                let mut needed: u32 = 0;
                unsafe {
                    GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
                }
                ensure!(
                    needed as usize >= size_of::<TOKEN_USER>(),
                    "GetTokenInformation(TokenUser) failed: {}",
                    io::Error::last_os_error()
                );
                let words = (needed as usize).div_ceil(size_of::<usize>());
                let mut buf = vec![0usize; words].into_boxed_slice();
                let ok = unsafe {
                    GetTokenInformation(
                        token,
                        TokenUser,
                        buf.as_mut_ptr() as *mut c_void,
                        (buf.len() * size_of::<usize>()) as u32,
                        &mut needed,
                    )
                };
                ensure!(
                    ok != 0,
                    "GetTokenInformation(TokenUser) failed: {}",
                    io::Error::last_os_error()
                );
                Ok(Self { buf })
            }

            pub(crate) fn current_user() -> Result<Self> {
                let mut token: HANDLE = ptr::null_mut();
                let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
                ensure!(
                    ok != 0,
                    "OpenProcessToken failed: {}",
                    io::Error::last_os_error()
                );
                let _guard = RawHandleGuard(token);
                Self::from_token(token)
            }

            pub(crate) fn psid(&self) -> PSID {
                unsafe { (*(self.buf.as_ptr() as *const TOKEN_USER)).User.Sid }
            }

            pub(crate) fn to_string_sid(&self) -> Result<String> {
                let mut ptr_wide: *mut u16 = ptr::null_mut();
                let ok = unsafe { ConvertSidToStringSidW(self.psid(), &mut ptr_wide) };
                ensure!(
                    ok != 0 && !ptr_wide.is_null(),
                    "ConvertSidToStringSidW failed: {}",
                    io::Error::last_os_error()
                );
                let _guard = LocalFreeGuard(ptr_wide as *mut c_void);
                let mut len = 0usize;
                unsafe {
                    while *ptr_wide.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr_wide, len);
                    Ok(String::from_utf16_lossy(slice))
                }
            }
        }

        pub(crate) struct PrivateSd {
            sd: PSECURITY_DESCRIPTOR,
        }

        impl PrivateSd {
            fn from_sddl(sddl: &str) -> Result<Self> {
                let w = wide_str(sddl);
                let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
                let ok = unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        w.as_ptr(),
                        SDDL_REVISION_1,
                        &mut sd,
                        ptr::null_mut(),
                    )
                };
                ensure!(
                    ok != 0 && !sd.is_null(),
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                    io::Error::last_os_error()
                );
                Ok(Self { sd })
            }

            pub(crate) fn for_pipe() -> Result<Self> {
                let sid = TokenUserSid::current_user()?.to_string_sid()?;
                Self::from_sddl(&pipe_sddl(&sid))
            }

            pub(crate) fn for_dir() -> Result<Self> {
                let sid = TokenUserSid::current_user()?.to_string_sid()?;
                Self::from_sddl(&dir_sddl(&sid))
            }

            pub(crate) fn for_file() -> Result<Self> {
                let sid = TokenUserSid::current_user()?.to_string_sid()?;
                Self::from_sddl(&file_sddl(&sid))
            }

            pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
                SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: self.sd,
                    bInheritHandle: 0,
                }
            }
        }

        impl Drop for PrivateSd {
            fn drop(&mut self) {
                if !self.sd.is_null() {
                    unsafe {
                        LocalFree(self.sd);
                    }
                }
            }
        }

        pub(crate) fn verify_private_security(
            handle: HANDLE,
            obj_type: SE_OBJECT_TYPE,
            check_dacl: bool,
        ) -> Result<()> {
            let current = TokenUserSid::current_user()?;
            let mut owner: PSID = ptr::null_mut();
            let mut dacl: *mut ACL = ptr::null_mut();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            let flags = if check_dacl {
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION
            } else {
                OWNER_SECURITY_INFORMATION
            };
            let status = unsafe {
                GetSecurityInfo(
                    handle,
                    obj_type,
                    flags,
                    &mut owner,
                    ptr::null_mut(),
                    if check_dacl {
                        &mut dacl
                    } else {
                        ptr::null_mut()
                    },
                    ptr::null_mut(),
                    &mut sd,
                )
            };
            let _sd_guard = LocalFreeGuard(sd);
            ensure!(
                status == ERROR_SUCCESS,
                "GetSecurityInfo failed: win32 error {status}"
            );
            ensure!(
                !owner.is_null() && unsafe { EqualSid(owner, current.psid()) != 0 },
                "DevTools object is not owned by the current user"
            );
            if check_dacl {
                ensure!(
                    !dacl.is_null(),
                    "DevTools object has a NULL DACL (grants Everyone access)"
                );
                let mut info: ACL_SIZE_INFORMATION = unsafe { zeroed() };
                let ok = unsafe {
                    GetAclInformation(
                        dacl,
                        &mut info as *mut _ as *mut c_void,
                        size_of::<ACL_SIZE_INFORMATION>() as u32,
                        AclSizeInformation,
                    )
                };
                ensure!(
                    ok != 0 && info.AceCount > 0,
                    "DevTools object has an empty or unreadable DACL"
                );
                for idx in 0..info.AceCount {
                    let mut ace_ptr: *mut c_void = ptr::null_mut();
                    let ok = unsafe { GetAce(dacl, idx, &mut ace_ptr) };
                    ensure!(ok != 0 && !ace_ptr.is_null(), "GetAce failed");
                    let header = unsafe { *(ace_ptr as *const ACE_HEADER) };
                    ensure!(
                        header.AceType == ACCESS_ALLOWED_ACE_TYPE as u8,
                        "DevTools object DACL contains unsupported ACE type"
                    );
                    let ace = ace_ptr as *const ACCESS_ALLOWED_ACE;
                    let ace_sid = unsafe { &(*ace).SidStart as *const u32 as PSID };
                    ensure!(
                        unsafe { EqualSid(ace_sid, current.psid()) != 0 },
                        "DevTools object DACL grants access to another principal"
                    );
                }
            }
            Ok(())
        }

        pub(crate) fn file_info(handle: HANDLE) -> Result<BY_HANDLE_FILE_INFORMATION> {
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
            let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
            ensure!(
                ok != 0,
                "GetFileInformationByHandle failed: {}",
                io::Error::last_os_error()
            );
            Ok(info)
        }

        pub(crate) fn info_file_id(info: &BY_HANDLE_FILE_INFORMATION) -> (u64, u64) {
            let volume = info.dwVolumeSerialNumber as u64;
            let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
            (volume, index)
        }

        pub(crate) fn info_file_size(info: &BY_HANDLE_FILE_INFORMATION) -> u64 {
            ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64)
        }

        /// 打开目录句柄并拒绝重解析点（symlink / junction / mount point）。
        pub(crate) fn open_dir_no_reparse(
            path: &Path,
            require_private: bool,
        ) -> Result<(OwnedHandle, BY_HANDLE_FILE_INFORMATION)> {
            let w = wide(path.as_os_str());
            let access = if require_private { READ_CONTROL } else { 0 };
            let handle = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                    ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error().into());
            }
            let owned = unsafe { OwnedHandle::from_raw_handle(handle as _) };
            let info = file_info(owned.as_raw_handle() as HANDLE)?;
            ensure!(
                info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "refusing reparse point directory: {}",
                path.display()
            );
            ensure!(
                info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0,
                "not a directory: {}",
                path.display()
            );
            if require_private {
                verify_private_security(owned.as_raw_handle() as HANDLE, SE_FILE_OBJECT, true)?;
            }
            Ok((owned, info))
        }

        pub(crate) fn create_private_dir(path: &Path) -> Result<()> {
            let sd = PrivateSd::for_dir()?;
            let sa = sd.attributes();
            let w = wide(path.as_os_str());
            let ok = unsafe { CreateDirectoryW(w.as_ptr(), &sa) };
            if ok == 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }

        pub(crate) fn open_file_no_reparse(
            path: &Path,
            access: u32,
            share: u32,
            disposition: u32,
            extra_flags: u32,
            private_sd: Option<&PrivateSd>,
        ) -> Result<File> {
            let w = wide(path.as_os_str());
            let sa = private_sd.map(PrivateSd::attributes);
            let sa_ptr = sa
                .as_ref()
                .map(|a| a as *const SECURITY_ATTRIBUTES)
                .unwrap_or(ptr::null());
            let handle = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    access,
                    share,
                    sa_ptr,
                    disposition,
                    FILE_FLAG_OPEN_REPARSE_POINT | extra_flags,
                    ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error().into());
            }
            let file = unsafe { File::from_raw_handle(handle as _) };
            let raw = file.as_raw_handle() as HANDLE;
            ensure!(
                unsafe { GetFileType(raw) } == FILE_TYPE_DISK,
                "refusing non-disk file: {}",
                path.display()
            );
            let info = file_info(raw)?;
            ensure!(
                info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                "refusing reparse point file: {}",
                path.display()
            );
            ensure!(
                info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0,
                "expected regular file, got directory: {}",
                path.display()
            );
            Ok(file)
        }

        pub(crate) fn read_regular_no_reparse(
            path: &Path,
            limit: usize,
            require_private: bool,
        ) -> Result<(Vec<u8>, BY_HANDLE_FILE_INFORMATION)> {
            let access = if require_private {
                GENERIC_READ | READ_CONTROL
            } else {
                GENERIC_READ
            };
            let file = open_file_no_reparse(path, access, FILE_SHARE_READ, OPEN_EXISTING, 0, None)?;
            let raw = file.as_raw_handle() as HANDLE;
            if require_private {
                verify_private_security(raw, SE_FILE_OBJECT, true)?;
            }
            let info = file_info(raw)?;
            let size = info_file_size(&info);
            ensure!(
                info.nNumberOfLinks == 1 && size <= limit as u64,
                "invalid regular file metadata: {}",
                path.display()
            );
            let mut buf = Vec::new();
            file.take(limit as u64 + 1).read_to_end(&mut buf)?;
            ensure!(buf.len() as u64 == size, "file changed during read");
            Ok((buf, info))
        }

        pub(crate) fn write_new_file(
            path: &Path,
            content: &[u8],
            editable: bool,
            private: bool,
        ) -> Result<()> {
            let sd = if private {
                Some(PrivateSd::for_file()?)
            } else {
                None
            };
            let attrs = if editable {
                FILE_ATTRIBUTE_NORMAL
            } else {
                FILE_ATTRIBUTE_READONLY
            };
            let mut file =
                open_file_no_reparse(path, GENERIC_WRITE, 0, CREATE_NEW, attrs, sd.as_ref())?;
            file.write_all(content)?;
            file.sync_all()?;
            Ok(())
        }

        pub(crate) fn replace_file_atomic(src: &Path, dst: &Path) -> Result<()> {
            let src_w = wide(src.as_os_str());
            let dst_w = wide(dst.as_os_str());
            let ok = unsafe {
                MoveFileExW(
                    src_w.as_ptr(),
                    dst_w.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            ensure!(
                ok != 0,
                "MoveFileExW replace failed: {}",
                io::Error::last_os_error()
            );
            Ok(())
        }

        pub(crate) fn move_no_overwrite(src: &Path, dst: &Path) -> Result<()> {
            let src_w = wide(src.as_os_str());
            let dst_w = wide(dst.as_os_str());
            let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
            ensure!(
                ok != 0,
                "MoveFileExW failed: {}",
                io::Error::last_os_error()
            );
            Ok(())
        }

        pub(crate) fn remove_readonly_file(path: &Path) -> Result<()> {
            let w = wide(path.as_os_str());
            unsafe {
                let _ = SetFileAttributesW(w.as_ptr(), FILE_ATTRIBUTE_NORMAL);
            }
            std::fs::remove_file(path)?;
            Ok(())
        }

        pub(crate) fn open_and_lock_exclusive_nb(path: &Path) -> Result<File> {
            let sd = PrivateSd::for_file()?;
            let file = open_file_no_reparse(
                path,
                GENERIC_READ | GENERIC_WRITE | READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                Some(&sd),
            )?;
            let raw = file.as_raw_handle() as HANDLE;
            verify_private_security(raw, SE_FILE_OBJECT, true)?;
            let mut overlapped: OVERLAPPED = unsafe { zeroed() };
            let ok = unsafe {
                LockFileEx(
                    raw,
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if ok == 0 {
                bail!("配置根目录已有其他启用或恢复操作正在进行");
            }
            Ok(file)
        }

        pub(crate) fn verify_pipe_client_same_user(server: &NamedPipeServer) -> Result<()> {
            let mut pid: u32 = 0;
            let ok =
                unsafe { GetNamedPipeClientProcessId(server.as_raw_handle() as HANDLE, &mut pid) };
            ensure!(
                ok != 0 && pid != 0,
                "GetNamedPipeClientProcessId failed: {}",
                io::Error::last_os_error()
            );
            let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            ensure!(
                !proc.is_null(),
                "OpenProcess({pid}) failed: {}",
                io::Error::last_os_error()
            );
            let _proc_guard = RawHandleGuard(proc);
            let mut token: HANDLE = ptr::null_mut();
            let ok = unsafe { OpenProcessToken(proc, TOKEN_QUERY, &mut token) };
            ensure!(
                ok != 0,
                "OpenProcessToken({pid}) failed: {}",
                io::Error::last_os_error()
            );
            let _token_guard = RawHandleGuard(token);
            let peer = TokenUserSid::from_token(token)?;
            let current = TokenUserSid::current_user()?;
            ensure!(
                unsafe { EqualSid(peer.psid(), current.psid()) != 0 },
                "wrong DevTools peer SID"
            );
            Ok(())
        }
    }

    pub enum PipeStream {
        Server(NamedPipeServer),
        Client(NamedPipeClient),
    }

    pub type Stream = PipeStream;

    impl AsyncRead for PipeStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Server(s) => Pin::new(s).poll_read(cx, buf),
                Self::Client(c) => Pin::new(c).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for PipeStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            match self.get_mut() {
                Self::Server(s) => Pin::new(s).poll_write(cx, buf),
                Self::Client(c) => Pin::new(c).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Server(s) => Pin::new(s).poll_flush(cx),
                Self::Client(c) => Pin::new(c).poll_flush(cx),
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Server(s) => Pin::new(s).poll_shutdown(cx),
                Self::Client(c) => Pin::new(c).poll_shutdown(cx),
            }
        }
    }

    fn create_pipe_instance(pipe_name: &str, first: bool) -> io::Result<NamedPipeServer> {
        let sd = win::PrivateSd::for_pipe().map_err(io::Error::other)?;
        let mut sa = sd.attributes();
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first)
            .reject_remote_clients(true)
            .max_instances(MAX_PIPE_INSTANCES);
        // Safety: `sa` 及其内部 `PrivateSd` 在整个同步创建调用期间有效。
        unsafe {
            opts.create_with_security_attributes_raw(
                pipe_name,
                &mut sa as *mut SECURITY_ATTRIBUTES as *mut c_void,
            )
        }
    }

    pub struct Listener {
        pipe_name: String,
        next: NamedPipeServer,
    }

    impl Listener {
        pub async fn accept(&mut self) -> io::Result<(Stream, ())> {
            if let Err(err) = self.next.connect().await {
                let _ = self.next.disconnect();
                return Err(err);
            }
            let replacement = match create_pipe_instance(&self.pipe_name, false) {
                Ok(pipe) => pipe,
                Err(err) => {
                    let _ = self.next.disconnect();
                    return Err(err);
                }
            };
            let connected = std::mem::replace(&mut self.next, replacement);
            Ok((PipeStream::Server(connected), ()))
        }
    }

    pub struct Endpoint {
        dir: PathBuf,
        name: String,
        file_id: (u64, u64),
    }

    impl Drop for Endpoint {
        fn drop(&mut self) {
            let path = self.dir.join(&self.name);
            if let Ok(file) = win::open_file_no_reparse(
                &path,
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                OPEN_EXISTING,
                0,
                None,
            ) && let Ok(info) = win::file_info(file.as_raw_handle() as HANDLE)
                && win::info_file_id(&info) == self.file_id
            {
                drop(file);
                let _ = win::remove_readonly_file(&path);
            }
        }
    }

    fn is_not_found(err: &anyhow::Error) -> bool {
        err.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.raw_os_error().map(|c| c as u32),
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
            ) || e.kind() == io::ErrorKind::NotFound
        })
    }

    pub fn prepare(path: PathBuf, create: bool) -> Result<PathBuf> {
        if create {
            match win::create_private_dir(&path) {
                Ok(()) => {}
                Err(err)
                    if err
                        .downcast_ref::<io::Error>()
                        .and_then(io::Error::raw_os_error)
                        == Some(ERROR_ALREADY_EXISTS as i32) => {}
                Err(err) => return Err(err),
            }
        } else {
            match win::open_dir_no_reparse(&path, true) {
                Ok(_) => return Ok(path),
                Err(err) if is_not_found(&err) => return Ok(path),
                Err(err) => return Err(err),
            }
        }
        win::open_dir_no_reparse(&path, true)?;
        Ok(path)
    }

    pub fn runtime_dir(create: bool) -> Result<PathBuf> {
        if let Some(root) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
            && root.is_absolute()
            && win::open_dir_no_reparse(&root, false).is_ok()
            && let Ok(dir) = prepare(root.join("ewe"), create)
        {
            return Ok(dir);
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
            && local.is_absolute()
        {
            let parent = local.join("ewe");
            if create {
                let _ = std::fs::create_dir_all(&parent);
            }
            if let Ok(dir) = prepare(parent.join("run"), create) {
                return Ok(dir);
            }
        }
        let sid = win::TokenUserSid::current_user()?.to_string_sid()?;
        let hash = blake3::hash(sid.as_bytes()).to_hex().to_string();
        prepare(
            std::env::temp_dir().join(format!("ewe-dev-{}", &hash[..16])),
            create,
        )
    }

    pub fn instances(dir: &Path) -> Result<Vec<String>> {
        match win::open_dir_no_reparse(dir, true) {
            Ok(_) => {}
            Err(err) if is_not_found(&err) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        }
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let os_name = entry.file_name();
            if let Some(name) = os_name.to_str()
                && let Some(id) = name
                    .strip_prefix("dev-")
                    .and_then(|s| s.strip_suffix(".pipe"))
                && valid_id(id)
                && let Ok((bytes, _)) = win::read_regular_no_reparse(&dir.join(name), 128, true)
                && bytes == pipe_name_for(id).as_bytes()
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    pub fn listen(dir: &Path, instance: &str) -> Result<(Listener, Endpoint)> {
        ensure!(valid_id(instance), "invalid DevTools instance ID");
        win::open_dir_no_reparse(dir, true)?;
        let pipe_name = pipe_name_for(instance);
        let next = create_pipe_instance(&pipe_name, true)
            .with_context(|| format!("create DevTools named pipe {pipe_name}"))?;
        let name = format!("dev-{instance}.pipe");
        let marker = dir.join(&name);
        win::write_new_file(&marker, pipe_name.as_bytes(), false, true)?;
        let (_, info) = win::read_regular_no_reparse(&marker, 128, true)?;
        let endpoint = Endpoint {
            dir: dir.to_path_buf(),
            name,
            file_id: win::info_file_id(&info),
        };
        Ok((Listener { pipe_name, next }, endpoint))
    }

    pub async fn connect(dir: &Path, instance: &str) -> Result<Connection> {
        ensure!(valid_id(instance), "invalid DevTools instance ID");
        win::open_dir_no_reparse(dir, true)?;
        let name = format!("dev-{instance}.pipe");
        let pipe_name = pipe_name_for(instance);
        let (bytes, _) = win::read_regular_no_reparse(&dir.join(name), 128, true)?;
        ensure!(
            bytes == pipe_name.as_bytes(),
            "invalid DevTools pipe discovery marker"
        );
        let client = {
            let mut attempts = 0usize;
            loop {
                let mut opts = ClientOptions::new();
                opts.security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION);
                match opts.open(&pipe_name) {
                    Ok(c) => break c,
                    Err(err)
                        if err.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && attempts < 20 =>
                    {
                        attempts += 1;
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };
        win::verify_private_security(client.as_raw_handle() as HANDLE, SE_KERNEL_OBJECT, false)?;
        Ok(Connection::new(PipeStream::Client(client)))
    }

    pub fn check_peer(stream: &Stream) -> Result<()> {
        match stream {
            PipeStream::Server(server) => win::verify_pipe_client_same_user(server),
            PipeStream::Client(_) => Err(anyhow!("expected server pipe stream")),
        }
    }

    pub(super) fn credential_path(dir: &Path, instance: &str, view: &str) -> Result<PathBuf> {
        ensure!(
            valid_id(instance) && valid_id(view),
            "invalid DevTools instance or view ID"
        );
        win::open_dir_no_reparse(dir, true)?;
        let path = dir.join(format!("dev-{instance}-{view}.token"));
        match win::read_regular_no_reparse(&path, 128, true) {
            Ok(_) => {}
            Err(err) if is_not_found(&err) => {}
            Err(err) => return Err(err),
        }
        Ok(path)
    }

    pub fn save_token(dir: &Path, instance: &str, view: &str, token: &str) -> Result<()> {
        ensure!(token.len() <= 128, "DevTools credential token too large");
        let dst = credential_path(dir, instance, view)?;
        let tmp = dir.join(format!(
            ".dev-{instance}-{view}.token.{}",
            std::process::id()
        ));
        win::write_new_file(&tmp, token.as_bytes(), true, true)?;
        let result = win::replace_file_atomic(&tmp, &dst);
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub fn token(dir: &Path, instance: &str, view: &str) -> Result<String> {
        let path = credential_path(dir, instance, view)?;
        let (bytes, _) = win::read_regular_no_reparse(&path, 128, true)?;
        Ok(String::from_utf8(bytes)?)
    }

    pub fn forget(dir: &Path, instance: &str, view: &str) -> Result<()> {
        let path = credential_path(dir, instance, view)?;
        match win::remove_readonly_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if is_not_found(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub fn save_agent_handle(
        dir: &Path,
        grant_id: &str,
        payload: &serde_json::Value,
    ) -> Result<PathBuf> {
        ensure!(valid_id(grant_id), "invalid DevTools agent grant ID");
        let bytes = serde_json::to_vec(payload)?;
        ensure!(
            bytes.len() <= super::MAX_AGENT_HANDLE_BYTES,
            "DevTools agent handle payload too large"
        );
        win::open_dir_no_reparse(dir, true)?;
        let path = dir.join(format!("dev-agent-{grant_id}.handle"));
        win::write_new_file(&path, &bytes, true, true)?;
        Ok(path)
    }

    pub fn read_agent_handle(path: &Path) -> Result<serde_json::Value> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid DevTools agent handle path"))?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow::anyhow!("invalid DevTools agent handle filename"))?;
        let grant_id = name
            .strip_prefix("dev-agent-")
            .and_then(|s| s.strip_suffix(".handle"))
            .ok_or_else(|| anyhow::anyhow!("invalid DevTools agent handle filename"))?;
        ensure!(valid_id(grant_id), "invalid DevTools agent grant ID");
        win::open_dir_no_reparse(parent, true)?;
        let (bytes, _) = win::read_regular_no_reparse(path, super::MAX_AGENT_HANDLE_BYTES, true)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn remove_agent_handle(path: &Path) {
        let Some(parent) = path.parent() else { return };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let Some(grant_id) = name
            .strip_prefix("dev-agent-")
            .and_then(|s| s.strip_suffix(".handle"))
        else {
            return;
        };
        if !valid_id(grant_id) {
            return;
        }
        if win::open_dir_no_reparse(parent, true).is_ok()
            && win::read_regular_no_reparse(path, super::MAX_AGENT_HANDLE_BYTES, true).is_ok()
        {
            let _ = win::remove_readonly_file(path);
        }
    }
}

#[cfg(unix)]
pub use unix_impl::*;
#[cfg(windows)]
pub use win_impl::*;

pub type Connection = BufReader<Stream>;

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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn windows_pipe_name_and_sddl_restrict_to_owner_sid() {
        let sid = "S-1-5-21-100-200-300-1001";
        assert_eq!(pipe_name_for(A), format!(r"\\.\pipe\ewe-dev-{A}"));
        assert_eq!(pipe_sddl(sid), format!("D:P(A;;GA;;;{sid})"));
        assert_eq!(dir_sddl(sid), format!("D:P(A;OICI;GA;;;{sid})"));
        assert_eq!(file_sddl(sid), format!("D:P(A;;GA;;;{sid})"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_discovery_and_credentials() -> Result<()> {
        use rustix::fs::{self, Mode};
        use std::os::unix::fs::symlink;
        use std::path::PathBuf;

        let dir = PathBuf::from(format!("/tmp/ewe-ipc-test-{}", std::process::id()));
        assert!(instances(&dir)?.is_empty());
        assert!(!dir.exists());
        prepare(dir.clone(), true)?;
        let (_b, guard_b) = listen(&dir, B)?;
        let (mut a, guard_a) = listen(&dir, A)?;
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
        symlink(&path, dir.join(unix_impl::credential(&dir, A, B)?.1))?;
        assert!(save_token(&dir, A, B, "third").is_err());
        assert!(token(&dir, A, B).is_err());
        assert!(forget(&dir, A, B).is_err());
        assert_eq!(std::fs::read_to_string(path)?, "replacement");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserves_pipeline_and_rejects_oversize() -> Result<()> {
        use tokio::net::UnixStream;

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

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_named_pipe_discovery_and_credentials() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("ewe-ipc-win-test-{}", ulid::Ulid::new()));
        assert!(instances(&dir)?.is_empty());
        assert!(!dir.exists());
        prepare(dir.clone(), true)?;
        let (_b, guard_b) = listen(&dir, B)?;
        let (mut a, guard_a) = listen(&dir, A)?;
        assert_eq!(instances(&dir)?, [A, B]);
        assert!(listen(&dir, A).is_err());
        let accept_task = tokio::spawn(async move {
            let (stream, _) = a.accept().await?;
            check_peer(&stream)?;
            let mut conn = Connection::new(stream);
            let req = read(&mut conn).await?;
            write(&mut conn, &req).await?;
            Ok::<_, anyhow::Error>(())
        });
        let mut client = connect(&dir, A).await?;
        write(&mut client, &serde_json::json!({"ping": 1})).await?;
        assert_eq!(read(&mut client).await?, serde_json::json!({"ping": 1}));
        accept_task.await??;
        drop(guard_b);
        assert_eq!(instances(&dir)?, [A]);
        drop(guard_a);
        assert!(instances(&dir)?.is_empty());
        save_token(&dir, A, B, "first")?;
        save_token(&dir, A, B, "second")?;
        assert_eq!(token(&dir, A, B)?, "second");
        forget(&dir, A, B)?;
        assert!(token(&dir, A, B).is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
