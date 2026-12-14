//! `keys.json` 快捷键映射表结构（Desktop 原生事件与 Web `keydown` 共享同一份绑定表）。

use ewe_core::host::CommandInvocation;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KeysConfig {
    #[serde(default)]
    pub global: HashMap<String, KeyBindingTarget>,
}

impl KeysConfig {
    /// 按规范化按键弦（如 `mod+shift+p`、`mod+,`、`mod+b`）查找对应宿主命令。
    pub fn resolve_global(&self, chord: &str) -> Option<CommandInvocation> {
        let normalized = chord.trim().to_ascii_lowercase();
        self.global
            .iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(&normalized))
            .map(|(_, target)| target.into_invocation())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeyBindingTarget {
    Simple(String),
    WithArgs((String, serde_json::Value)),
}

impl KeyBindingTarget {
    pub fn into_invocation(&self) -> CommandInvocation {
        match self {
            Self::Simple(name) => CommandInvocation {
                name: name.clone(),
                args: serde_json::json!({}),
            },
            Self::WithArgs((name, args)) => CommandInvocation {
                name: name.clone(),
                args: args.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_global_chord_case_insensitively() {
        let mut keys = KeysConfig::default();
        keys.global.insert(
            "mod+shift+p".into(),
            KeyBindingTarget::WithArgs(("frame.open".into(), json!({ "screen": "palette" }))),
        );
        let cmd = keys.resolve_global("MOD+Shift+P").unwrap();
        assert_eq!(cmd.name, "frame.open");
        assert_eq!(cmd.args["screen"], "palette");
    }
}
