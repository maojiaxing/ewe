//! 监听 `layouts/`、`mods/`、`keys.json`、`themes/` 变化，实现保存即热重载。

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

/// 配置目录监听消息：支持文件变更路径与显式停机唤醒。
#[derive(Debug)]
pub enum ConfigWatchMessage {
    Changed(Vec<PathBuf>),
    Shutdown,
}

pub fn start_config_watcher_messages(
    config_dir: &Path,
    tx: Sender<ConfigWatchMessage>,
) -> Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res
            && matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
            && !event.paths.is_empty()
        {
            let _ = tx.send(ConfigWatchMessage::Changed(event.paths));
        }
    })?;
    watcher.watch(config_dir, RecursiveMode::Recursive)?;
    Ok(watcher)
}
