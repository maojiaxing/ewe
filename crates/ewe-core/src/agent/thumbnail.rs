//! Only message-owned files are addressable. Never send originals or filesystem errors to the UI.
use super::{AgentManager, MAX_ATTACHMENT_BYTES, MessageRole, validate_conversation_id};
use base64::{Engine, engine::general_purpose::STANDARD};
use cap_primitives::{ambient_authority, fs};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::Semaphore;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    conversation_id: String,
    message_id: String,
    attachment_index: usize,
}

pub(super) async fn load(
    manager: Arc<Mutex<AgentManager>>,
    root: Option<PathBuf>,
    payload: Value,
) -> Option<Value> {
    // Keep queued history requests off the blocking pool; cancellation must not release
    // a permit while its decoder is still running.
    static DECODERS: Semaphore = Semaphore::const_new(2);
    let root = root?;
    let req: Request = serde_json::from_value(payload).ok()?;
    validate_conversation_id(&req.conversation_id).ok()?;
    let permit = DECODERS.acquire().await.ok()?;
    let attachment = {
        let manager = manager.lock().ok()?;
        let conversation = manager.conversations.get(&req.conversation_id)?;
        let message = conversation
            .messages
            .iter()
            .find(|msg| msg.id == req.message_id && msg.role == MessageRole::User)?;
        message.attachments.get(req.attachment_index)?.clone()
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let bytes = read_attachment(&root, &req.conversation_id, Path::new(&attachment.path))?;
        decode(bytes)
    })
    .await
    .ok()?
}

fn read_attachment(root: &Path, conversation_id: &str, path: &Path) -> Option<Vec<u8>> {
    let name = path.file_name()?.to_str()?;
    if path.parent()? != root.join(conversation_id) || name.contains(['\\', ':']) {
        return None;
    }
    // Start at the host's state directory. Open each single component relative to
    // the previous handle, not via a check-then-reopen of the saved absolute path.
    let state = fs::open_ambient_dir(root.parent()?, ambient_authority()).ok()?;
    let attachments = fs::open_dir_nofollow(&state, Path::new(root.file_name()?)).ok()?;
    let dir = fs::open_dir_nofollow(&attachments, Path::new(conversation_id)).ok()?;
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        ._cap_fs_ext_follow(fs::FollowSymlinks::No)
        ._cap_fs_ext_nonblock(true);
    let file = fs::open(&dir, Path::new(name), &options).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ATTACHMENT_BYTES {
        return None;
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&metadata) != 1 {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_ATTACHMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_ATTACHMENT_BYTES).then_some(bytes)
}

fn decode(bytes: Vec<u8>) -> Option<Value> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format()?,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    // Not every decoder implements the allocation budget. Bound pixels separately.
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > 16_777_216
        || decoder.total_bytes() > 64 * 1024 * 1024
    {
        return None;
    }
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    if image.width() > 160 || image.height() > 120 {
        image = image.thumbnail(160, 120);
    }
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, ImageFormat::Png).ok()?;
    Some(json!({
        "src": format!("data:image/png;base64,{}", STANDARD.encode(png.into_inner())),
        "width": image.width(),
        "height": image.height(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::AgentModule,
        host::{HostModule, HostRegistry, host_methods},
    };
    use image::{Rgb, RgbImage};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ewe-thumbnail-{id}"));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut data = Cursor::new(Vec::new());
        RgbImage::from_pixel(w, h, Rgb([230, 50, 37]))
            .write_to(&mut data, ImageFormat::Png)
            .unwrap();
        data.into_inner()
    }

    fn registry(dir: &Path) -> HostRegistry {
        let mut registry = HostRegistry::new();
        AgentModule::new(
            Arc::new(Mutex::new(AgentManager::load_or_new(
                dir.join("conversations.json"),
            ))),
            Default::default(),
            Default::default(),
            Default::default(),
            None,
            Arc::new(|| {}),
        )
        .with_attachments_root(dir.join("attachments"))
        .register(&mut registry);
        registry
    }

    #[tokio::test]
    async fn thumbnail_is_bound_to_sent_and_persisted_message() {
        let dir = temp_dir();
        let reg = registry(&dir);
        let image = png(480, 240);
        let sent = reg
            .call(
                host_methods::AGENT_SEND,
                json!({
                    "conversationId": "chat", "text": "hi",
                    "attachments": [
                        {"name": "a.png", "mimeType": "image/png", "data": STANDARD.encode(&image)},
                        {"name": "b.png", "mimeType": "image/png", "data": "aGVsbG8="},
                    ]
                }),
            )
            .await
            .unwrap();
        let msg = &sent["conversation"]["messages"][0];
        assert_eq!(msg["attachments"][0]["size"], image.len());
        assert!(!msg.to_string().contains("data:image"));
        let request = json!({"conversationId":"chat", "messageId":msg["id"], "attachmentIndex":0});
        let method = host_methods::AGENT_ATTACHMENT_THUMBNAIL;
        let result = reg.call(method, request.clone()).await.unwrap();
        assert_eq!(result["width"], 160);
        assert_eq!(result["height"], 80);
        assert!(!result.to_string().contains("attachments"));
        let data = result["src"]
            .as_str()
            .unwrap()
            .strip_prefix("data:image/png;base64,")
            .unwrap();
        let decoded = image::load_from_memory(&STANDARD.decode(data).unwrap())
            .unwrap()
            .to_rgb8();
        assert_eq!(decoded.dimensions(), (160, 80));
        assert_eq!(decoded.get_pixel(80, 40), &Rgb([230, 50, 37]));
        let history = registry(&dir);
        assert_eq!(history.call(method, request.clone()).await.unwrap(), result);
        for (key, value) in [
            ("conversationId", json!("elsewhere")),
            ("conversationId", json!("../chat")),
            ("messageId", json!("other")),
            ("attachmentIndex", json!(1)),
            ("attachmentIndex", json!(2)),
            ("attachmentIndex", json!(-1)),
            ("path", msg["attachments"][0]["path"].clone()),
        ] {
            let mut bad = request.clone();
            bad[key] = value;
            assert!(history.call(method, bad).await.unwrap().is_null(), "{key}");
        }
        std::fs::remove_file(msg["attachments"][0]["path"].as_str().unwrap()).unwrap();
        assert!(history.call(method, request).await.unwrap().is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn thumbnail_limits_and_aspect_ratio() {
        let portrait = decode(png(250, 500)).unwrap();
        assert_eq!(
            (portrait["width"].as_u64(), portrait["height"].as_u64()),
            (Some(60), Some(120))
        );
        assert_eq!(decode(png(32, 24)).unwrap()["width"], 32);
        assert!(decode(png(8193, 1)).is_none());
        assert!(decode(b"<svg/>".to_vec()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn thumbnail_rejects_outside_paths_links_and_oversized_files() {
        use std::{fs, os::unix::fs::symlink};
        let state = temp_dir();
        let root = state.join("attachments");
        let dir = root.join("chat");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.png");
        fs::write(&file, png(10, 10)).unwrap();
        assert!(read_attachment(&root, "chat", &file).is_some());
        assert!(read_attachment(&root, "other", &file).is_none());
        assert!(read_attachment(&root, "chat", &dir.join("../chat/a.png")).is_none());
        symlink(&file, dir.join("link")).unwrap();
        assert!(read_attachment(&root, "chat", &dir.join("link")).is_none());
        symlink(&dir, root.join("alias")).unwrap();
        assert!(read_attachment(&root, "alias", &root.join("alias/a.png")).is_none());
        let linked_root = state.join("linked");
        symlink(&root, &linked_root).unwrap();
        assert!(read_attachment(&linked_root, "chat", &linked_root.join("chat/a.png")).is_none());
        fs::File::create(&file)
            .unwrap()
            .set_len(MAX_ATTACHMENT_BYTES + 1)
            .unwrap();
        assert!(read_attachment(&root, "chat", &file).is_none());
        fs::remove_dir_all(state).unwrap();
    }
}
