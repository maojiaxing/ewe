//! A3：受限截图制品存储与生命周期管理（`<cache_dir>/devtools/artifacts/<artifactId>.png`）。
//!
//! 安全边界（见 docs/designs/devtools_design.md §7.4 / §8.2）：
//! - 仅写入私有 0700 目录下的 `<artifactId>.png`（0400 只读、`O_EXCL` 不覆盖），禁止调用者指定路径；
//! - 读取接口按有界分片（≤ 128 KiB 原始字节，base64 后低于 256 KiB IPC 单行上限）返回，复核 `(dev, ino)` 与 BLAKE3 摘要；
//! - 预览关闭、视图断开、撤销配对、宿主关闭、到期或超配额时自动清理磁盘文件。

use super::cdp::Screenshot;
use crate::{
    drafts::files::{
        FileId, digest, file_id_no_follow, private_root, read, remove_file_if_id, write_new,
    },
    preview::PreviewInfo,
};
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use ulid::Ulid;

pub(crate) const MAX_READ_CHUNK: usize = 128 * 1024;
const MAX_ARTIFACT_BYTES: usize = 8 * 1024 * 1024;
const MAX_ARTIFACTS: usize = 32;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_TTL: Duration = Duration::from_secs(1800);

pub(crate) fn valid_artifact_id(id: &str) -> bool {
    let Some(ulid) = id.strip_prefix("art-") else {
        return false;
    };
    ulid.len() == 26
        && ulid.as_bytes()[0] <= b'7'
        && ulid
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

struct ArtifactEntry {
    artifact_id: String,
    view_id: String,
    preview_id: String,
    draft_id: String,
    revision: String,
    load_id: u64,
    run_id: Option<String>,
    mime_type: &'static str,
    width: u32,
    height: u32,
    bytes: usize,
    digest: String,
    path: PathBuf,
    file_id: FileId,
    expires_at: Instant,
}

impl ArtifactEntry {
    fn summary(&self) -> Value {
        let mut obj = json!({
            "artifactId": self.artifact_id,
            "previewId": self.preview_id,
            "draftId": self.draft_id,
            "revision": self.revision,
            "loadId": self.load_id,
            "mimeType": self.mime_type,
            "width": self.width,
            "height": self.height,
            "bytes": self.bytes,
            "digest": self.digest,
            "evidenceSource": "browser",
        });
        if let Some(run_id) = &self.run_id {
            obj["runId"] = json!(run_id);
        }
        obj
    }

    fn unlink_if_owned(&self) {
        remove_file_if_id(&self.path, self.file_id);
    }
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, ArtifactEntry>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl Inner {
    fn remove_entry(&mut self, id: &str) {
        if let Some(entry) = self.entries.remove(id) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            entry.unlink_if_owned();
        }
        self.order.retain(|item| item != id);
    }

    fn purge_expired(&mut self, now: Instant) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in expired {
            self.remove_entry(&id);
        }
    }

    fn evict_to_fit(&mut self, incoming_bytes: usize) {
        while self.entries.len() >= MAX_ARTIFACTS
            || (self.total_bytes.saturating_add(incoming_bytes) > MAX_TOTAL_BYTES
                && !self.order.is_empty())
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
                entry.unlink_if_owned();
            }
        }
    }
}

pub(crate) struct ArtifactStore {
    inner: Mutex<Inner>,
    ttl: Duration,
}

impl Default for ArtifactStore {
    fn default() -> Self {
        Self::with_ttl(DEFAULT_TTL)
    }
}

impl ArtifactStore {
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            ttl,
        }
    }

    pub(crate) fn store(
        &self,
        cache_dir: &Path,
        view_id: &str,
        preview: &PreviewInfo,
        run_id: Option<String>,
        shot: Screenshot,
    ) -> Result<Value, &'static str> {
        self.store_at(cache_dir, view_id, preview, run_id, shot, Instant::now())
    }

    pub(crate) fn store_workbench(
        &self,
        cache_dir: &Path,
        view_id: &str,
        shot: Screenshot,
    ) -> Result<Value, &'static str> {
        let synthetic = PreviewInfo {
            preview_id: "workbench".into(),
            draft_id: "dev-defaults".into(),
            revision: "defaults".into(),
            load_id: 1,
            state: "mounted".into(),
            visible: true,
            width: shot.width as f64,
            height: shot.height as f64,
            fixture: "live".into(),
            fixture_seq: 0,
            theme_mode: "live".into(),
            headless: true,
            closed: false,
        };
        self.store_at(cache_dir, view_id, &synthetic, None, shot, Instant::now())
    }

    fn store_at(
        &self,
        cache_dir: &Path,
        view_id: &str,
        preview: &PreviewInfo,
        run_id: Option<String>,
        shot: Screenshot,
        now: Instant,
    ) -> Result<Value, &'static str> {
        if shot.png.is_empty() || shot.png.len() > MAX_ARTIFACT_BYTES {
            return Err("invalid_params");
        }
        let dir = private_root(cache_dir, "artifacts").map_err(|_| "recovery_required")?;
        let artifact_id = format!("art-{}", Ulid::new());
        let path = dir.join(format!("{artifact_id}.png"));
        write_new(&path, &shot.png, false).map_err(|_| "recovery_required")?;
        let Ok(file_id) = file_id_no_follow(&path) else {
            let _ = std::fs::remove_file(&path);
            return Err("recovery_required");
        };
        let entry = ArtifactEntry {
            artifact_id: artifact_id.clone(),
            view_id: view_id.to_owned(),
            preview_id: preview.preview_id.clone(),
            draft_id: preview.draft_id.clone(),
            revision: preview.revision.clone(),
            load_id: preview.load_id,
            run_id,
            mime_type: "image/png",
            width: shot.width,
            height: shot.height,
            bytes: shot.png.len(),
            digest: digest(&shot.png),
            path,
            file_id,
            expires_at: now + self.ttl,
        };
        let summary = entry.summary();
        let mut inner = self.inner.lock().unwrap();
        inner.purge_expired(now);
        inner.evict_to_fit(entry.bytes);
        inner.total_bytes = inner.total_bytes.saturating_add(entry.bytes);
        inner.order.push_back(artifact_id.clone());
        inner.entries.insert(artifact_id, entry);
        Ok(summary)
    }

    pub(crate) fn read_chunk(
        &self,
        view_id: &str,
        artifact_id: &str,
        offset: u64,
        limit: u64,
    ) -> Result<Value, &'static str> {
        self.read_chunk_at(view_id, artifact_id, offset, limit, Instant::now())
    }

    fn read_chunk_at(
        &self,
        view_id: &str,
        artifact_id: &str,
        offset: u64,
        limit: u64,
        now: Instant,
    ) -> Result<Value, &'static str> {
        if !valid_artifact_id(artifact_id) || limit == 0 || limit > MAX_READ_CHUNK as u64 {
            return Err("invalid_params");
        }
        let (path, file_id, expected_digest, summary, total_bytes) = {
            let mut inner = self.inner.lock().unwrap();
            inner.purge_expired(now);
            let entry = inner
                .entries
                .get(artifact_id)
                .filter(|e| e.view_id == view_id)
                .ok_or("target_unavailable")?;
            (
                entry.path.clone(),
                entry.file_id,
                entry.digest.clone(),
                entry.summary(),
                entry.bytes,
            )
        };

        if file_id_no_follow(&path).ok() != Some(file_id) {
            self.inner.lock().unwrap().remove_entry(artifact_id);
            return Err("stale");
        }
        let Ok(raw) = read(&path, MAX_ARTIFACT_BYTES) else {
            self.inner.lock().unwrap().remove_entry(artifact_id);
            return Err("stale");
        };
        if raw.len() != total_bytes || digest(&raw) != expected_digest {
            self.inner.lock().unwrap().remove_entry(artifact_id);
            return Err("stale");
        }

        let start = usize::try_from(offset).map_err(|_| "invalid_params")?;
        if start > raw.len() {
            return Err("invalid_params");
        }
        let end = start.saturating_add(limit as usize).min(raw.len());
        let chunk = &raw[start..end];
        let encoded = base64::engine::general_purpose::STANDARD.encode(chunk);

        let mut out = summary;
        out["offset"] = json!(start);
        out["chunkBytes"] = json!(chunk.len());
        out["nextOffset"] = json!(end);
        out["eof"] = json!(end == raw.len());
        out["encoding"] = json!("base64");
        out["data"] = json!(encoded);
        Ok(out)
    }

    pub(crate) fn remove_for_preview(&self, preview_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.preview_id == preview_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            inner.remove_entry(&id);
        }
    }

    pub(crate) fn remove_for_previews(&self, preview_ids: &[String]) {
        if preview_ids.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| preview_ids.iter().any(|p| p == &e.preview_id))
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            inner.remove_entry(&id);
        }
    }

    pub(crate) fn remove_for_view(&self, view_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.view_id == view_id)
            .map(|(k, _)| k.clone())
            .collect();
        for id in ids {
            inner.remove_entry(&id);
        }
    }

    pub(crate) fn clear_all(&self) {
        let mut inner = self.inner.lock().unwrap();
        let ids: Vec<String> = inner.entries.keys().cloned().collect();
        for id in ids {
            inner.remove_entry(&id);
        }
    }

    #[cfg(test)]
    fn purge_expired_at(&self, now: Instant) {
        self.inner.lock().unwrap().purge_expired(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_png(payload_len: usize) -> Screenshot {
        let mut png = Vec::with_capacity(24 + payload_len);
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&240u32.to_be_bytes());
        png.resize(24 + payload_len, 0xAB);
        Screenshot {
            png,
            width: 320,
            height: 240,
        }
    }

    fn sample_preview(preview_id: &str) -> PreviewInfo {
        PreviewInfo {
            preview_id: preview_id.into(),
            draft_id: "d-1".into(),
            revision: "r-1".into(),
            load_id: 2,
            state: "mounted".into(),
            visible: true,
            width: 320.0,
            height: 240.0,
            fixture: "two-sessions".into(),
            fixture_seq: 1,
            theme_mode: "theme-dark".into(),
            headless: false,
            closed: false,
        }
    }

    #[test]
    fn store_chunked_read_and_preview_cleanup() {
        let cache = std::env::temp_dir().join(format!("ewe-art-test-{}", Ulid::new()));
        std::fs::create_dir_all(&cache).unwrap();
        let store = ArtifactStore::default();
        let shot = fake_png(MAX_READ_CHUNK + 512);
        let expected_bytes = shot.png.clone();

        let summary = store
            .store(&cache, "view-1", &sample_preview("p-1"), None, shot)
            .unwrap();
        let art_id = summary["artifactId"].as_str().unwrap().to_owned();
        assert!(valid_artifact_id(&art_id));
        assert!(summary.get("path").is_none());
        assert_eq!(summary["width"], 320);
        assert_eq!(summary["height"], 240);
        assert_eq!(summary["bytes"], expected_bytes.len());
        assert_eq!(summary["digest"], digest(&expected_bytes));

        let file_path = cache
            .join("devtools/artifacts")
            .join(format!("{art_id}.png"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::symlink_metadata(&file_path).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o400);
        }

        // 跨视图与非法 ID 拒绝读取
        assert_eq!(
            store.read_chunk("view-2", &art_id, 0, 1024),
            Err("target_unavailable")
        );
        assert_eq!(
            store.read_chunk("view-1", "../escape", 0, 1024),
            Err("invalid_params")
        );
        assert_eq!(
            store.read_chunk("view-1", &art_id, 0, MAX_READ_CHUNK as u64 + 1),
            Err("invalid_params")
        );

        // 分片读取并拼回完整字节
        let first = store
            .read_chunk("view-1", &art_id, 0, MAX_READ_CHUNK as u64)
            .unwrap();
        assert_eq!(first["eof"], false);
        assert_eq!(first["chunkBytes"], MAX_READ_CHUNK);
        let next = first["nextOffset"].as_u64().unwrap();
        let second = store
            .read_chunk("view-1", &art_id, next, MAX_READ_CHUNK as u64)
            .unwrap();
        assert_eq!(second["eof"], true);

        let mut reassembled = base64::engine::general_purpose::STANDARD
            .decode(first["data"].as_str().unwrap())
            .unwrap();
        reassembled.extend(
            base64::engine::general_purpose::STANDARD
                .decode(second["data"].as_str().unwrap())
                .unwrap(),
        );
        assert_eq!(reassembled, expected_bytes);

        // 关闭预览后自动删除磁盘文件并失效
        store.remove_for_preview("p-1");
        assert!(!file_path.exists());
        assert_eq!(
            store.read_chunk("view-1", &art_id, 0, 1024),
            Err("target_unavailable")
        );

        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn expiry_tamper_and_symlink_safe_unlink() {
        let cache = std::env::temp_dir().join(format!("ewe-art-exp-{}", Ulid::new()));
        std::fs::create_dir_all(&cache).unwrap();
        let store = ArtifactStore::with_ttl(Duration::from_secs(60));
        let now = Instant::now();

        let s1 = store
            .store_at(
                &cache,
                "view-1",
                &sample_preview("p-1"),
                None,
                fake_png(32),
                now,
            )
            .unwrap();
        let id1 = s1["artifactId"].as_str().unwrap().to_owned();
        let path1 = cache.join("devtools/artifacts").join(format!("{id1}.png"));
        assert!(path1.exists());

        // 到期自动清理
        store.purge_expired_at(now + Duration::from_secs(61));
        assert!(!path1.exists());
        assert_eq!(
            store.read_chunk_at("view-1", &id1, 0, 1024, now + Duration::from_secs(61)),
            Err("target_unavailable")
        );

        // 若文件被替换为符号链接，读取报 stale 且不误删链接目标
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let s2 = store
                .store_at(
                    &cache,
                    "view-1",
                    &sample_preview("p-2"),
                    None,
                    fake_png(32),
                    now,
                )
                .unwrap();
            let id2 = s2["artifactId"].as_str().unwrap().to_owned();
            let path2 = cache.join("devtools/artifacts").join(format!("{id2}.png"));
            let victim = cache.join("victim.txt");
            std::fs::write(&victim, b"keep-me").unwrap();
            std::fs::remove_file(&path2).unwrap();
            symlink(&victim, &path2).unwrap();

            assert_eq!(
                store.read_chunk_at("view-1", &id2, 0, 1024, now),
                Err("stale")
            );
            assert!(victim.exists());
            assert!(path2.symlink_metadata().is_ok());
        }

        let _ = std::fs::remove_dir_all(&cache);
    }
}
