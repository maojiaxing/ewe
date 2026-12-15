//! 监听 `layouts/`、`mods/`、`keys.json`、`themes/` 变化，实现保存即热重载。

use anyhow::Result;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::mpsc::Sender;

pub fn start_config_watcher(config_dir: &Path, tx: Sender<Event>) -> Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res
            && matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
        {
            let _ = tx.send(event);
        }
    })?;
    watcher.watch(config_dir, RecursiveMode::Recursive)?;
    Ok(watcher)
}
