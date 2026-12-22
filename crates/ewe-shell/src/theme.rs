//! 仿 herdr-app 的主题系统、全局 `settings.json` 与语义 Token 自动推导引擎。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    Light,
    Dark,
    #[default]
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ThemeSpec {
    Single(String),
    Adaptive { light: String, dark: String },
}

impl ThemeSpec {
    pub fn pick_for_appearance(&self, is_dark: bool) -> &str {
        match self {
            ThemeSpec::Single(name) => name.as_str(),
            ThemeSpec::Adaptive { light, dark } => {
                if is_dark {
                    dark.as_str()
                } else {
                    light.as_str()
                }
            }
        }
    }

    pub fn with_picked_side(&self, name: String, target_is_dark: bool) -> Self {
        match self {
            ThemeSpec::Adaptive { light, dark } => {
                if target_is_dark {
                    ThemeSpec::Adaptive {
                        light: light.clone(),
                        dark: name,
                    }
                } else {
                    ThemeSpec::Adaptive {
                        light: name,
                        dark: dark.clone(),
                    }
                }
            }
            ThemeSpec::Single(_) => ThemeSpec::Single(name),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeFile {
    pub background: String,
    pub foreground: String,
    pub selection: String,
    #[serde(default)]
    pub cursor: Option<String>,
    pub ansi: [String; 16],
    #[serde(default)]
    pub colors: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeTokens {
    pub background: String,
    pub canvas: String,
    pub chrome: String,
    pub surface: String,
    pub popover: String,
    pub raised: String,
    pub hover: String,
    pub selected: String,
    pub border: String,
    pub input: String,
    pub foreground: String,
    pub muted: String,
    pub dim: String,
    pub accent: String,
    pub accent_foreground: String,
    pub solid: String,
    pub solid_foreground: String,
    pub selection: String,
    pub working: String,
    pub blocked: String,
    pub done: String,
    pub idle: String,
    pub unknown: String,
    pub ansi: [String; 16],
}

impl ThemeTokens {
    pub fn resolve_color(&self, token_or_hex: &str) -> String {
        if token_or_hex.starts_with('#') {
            return token_or_hex.to_string();
        }
        if let Some(idx) = token_or_hex
            .strip_prefix("ansi")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if idx < 16 {
                return self.ansi[idx].clone();
            }
        }
        match token_or_hex {
            "background" => self.background.clone(),
            "canvas" => self.canvas.clone(),
            "chrome" => self.chrome.clone(),
            "surface" => self.surface.clone(),
            "popover" => self.popover.clone(),
            "raised" => self.raised.clone(),
            "hover" => self.hover.clone(),
            "selected" => self.selected.clone(),
            "border" => self.border.clone(),
            "input" => self.input.clone(),
            "foreground" => self.foreground.clone(),
            "muted" => self.muted.clone(),
            "dim" => self.dim.clone(),
            "accent" => self.accent.clone(),
            "accent_foreground" => self.accent_foreground.clone(),
            "solid" => self.solid.clone(),
            "solid_foreground" => self.solid_foreground.clone(),
            "selection" => self.selection.clone(),
            "working" => self.working.clone(),
            "blocked" => self.blocked.clone(),
            "done" => self.done.clone(),
            "idle" => self.idle.clone(),
            "unknown" => self.unknown.clone(),
            _ => self.background.clone(),
        }
    }

    pub fn apply_overrides(&mut self, overrides: &HashMap<String, String>) {
        let snapshot = self.clone();
        for (k, v) in overrides {
            let resolved = snapshot.resolve_color(v);
            match k.as_str() {
                "background" => self.background = resolved,
                "canvas" => self.canvas = resolved,
                "chrome" => self.chrome = resolved,
                "surface" => self.surface = resolved,
                "popover" => self.popover = resolved,
                "raised" => self.raised = resolved,
                "hover" => self.hover = resolved,
                "selected" => self.selected = resolved,
                "border" => self.border = resolved,
                "input" => self.input = resolved,
                "foreground" => self.foreground = resolved,
                "muted" => self.muted = resolved,
                "dim" => self.dim = resolved,
                "accent" => self.accent = resolved,
                "accent_foreground" => self.accent_foreground = resolved,
                "solid" => self.solid = resolved,
                "solid_foreground" => self.solid_foreground = resolved,
                "selection" => self.selection = resolved,
                "working" => self.working = resolved,
                "blocked" => self.blocked = resolved,
                "done" => self.done = resolved,
                "idle" => self.idle = resolved,
                "unknown" => self.unknown = resolved,
                _ => {}
            }
        }
    }

    /// 导出扁平化的颜色字典（23 个语义 Token + `ansi0`..`ansi15`），
    /// 与 `herdr-app` / `ewe` Mod SDK 中 `theme(): Record<string, string>` 形状完全一致。
    pub fn to_flat_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("background".into(), self.background.clone());
        map.insert("canvas".into(), self.canvas.clone());
        map.insert("chrome".into(), self.chrome.clone());
        map.insert("surface".into(), self.surface.clone());
        map.insert("popover".into(), self.popover.clone());
        map.insert("raised".into(), self.raised.clone());
        map.insert("hover".into(), self.hover.clone());
        map.insert("selected".into(), self.selected.clone());
        map.insert("border".into(), self.border.clone());
        map.insert("input".into(), self.input.clone());
        map.insert("foreground".into(), self.foreground.clone());
        map.insert("muted".into(), self.muted.clone());
        map.insert("dim".into(), self.dim.clone());
        map.insert("accent".into(), self.accent.clone());
        map.insert("accent_foreground".into(), self.accent_foreground.clone());
        map.insert("solid".into(), self.solid.clone());
        map.insert("solid_foreground".into(), self.solid_foreground.clone());
        map.insert("selection".into(), self.selection.clone());
        map.insert("working".into(), self.working.clone());
        map.insert("blocked".into(), self.blocked.clone());
        map.insert("done".into(), self.done.clone());
        map.insert("idle".into(), self.idle.clone());
        map.insert("unknown".into(), self.unknown.clone());
        for (idx, hex) in self.ansi.iter().enumerate() {
            map.insert(format!("ansi{idx}"), hex.clone());
        }
        map
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedTheme {
    pub name: String,
    pub is_dark: bool,
    pub source: String,
    pub tokens: ThemeTokens,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsConfig {
    #[serde(default)]
    pub theme: Option<ThemeSpec>,
    #[serde(default)]
    pub appearance: Appearance,
    #[serde(default)]
    pub colors: HashMap<String, String>,
    #[serde(default = "default_font")]
    pub font: String,
    #[serde(default = "default_font_size")]
    pub font_size: f32,
    #[serde(default = "default_line_height")]
    pub line_height: f32,
    #[serde(default = "default_ui_font")]
    pub ui_font: String,
    #[serde(default = "default_true")]
    pub copy_on_select: bool,
    /// 启动时默认激活的布局名称（若缺省或不存在则自动回退 `main`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_layout: Option<String>,
    /// 对应 herdr `settings.json` 中的 `layouts.<layout_name>.<option_key>`
    #[serde(default)]
    pub layouts: HashMap<String, HashMap<String, serde_json::Value>>,
    /// 无损透传 `settings.json` 中由其他模块维护的字段（如 `modelFamilies`、`projects`）。
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for SettingsConfig {
    fn default() -> Self {
        Self {
            theme: None,
            appearance: Appearance::System,
            colors: HashMap::new(),
            font: default_font(),
            font_size: default_font_size(),
            line_height: default_line_height(),
            ui_font: default_ui_font(),
            copy_on_select: true,
            default_layout: None,
            layouts: HashMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

fn default_font() -> String {
    "JetBrains Mono".to_string()
}
fn default_font_size() -> f32 {
    13.0
}
fn default_line_height() -> f32 {
    1.15
}
fn default_ui_font() -> String {
    "system-ui".to_string()
}
fn default_true() -> bool {
    true
}

impl ThemeFile {
    pub fn is_dark(&self) -> bool {
        is_dark_hex(&self.background)
    }

    pub fn derive(
        &self,
        name: &str,
        source: &str,
        extra_overrides: &[&HashMap<String, String>],
    ) -> ResolvedTheme {
        let dark = self.is_dark();
        let bg = &self.background;
        let fg = &self.foreground;

        let (canvas, chrome, surface, popover, raised, hover, border, input) = if dark {
            (
                mix_hex(bg, "#000000", 0.22),
                mix_hex(bg, fg, 0.045),
                mix_hex(bg, fg, 0.065),
                mix_hex(bg, fg, 0.095),
                mix_hex(bg, fg, 0.12),
                mix_hex(bg, fg, 0.10),
                mix_hex(bg, fg, 0.15),
                mix_hex(bg, fg, 0.20),
            )
        } else {
            (
                mix_hex(bg, fg, 0.045),
                mix_hex(bg, fg, 0.03),
                mix_hex(bg, "#ffffff", 0.55),
                mix_hex(bg, "#ffffff", 0.80),
                mix_hex(bg, fg, 0.06),
                mix_hex(bg, fg, 0.075),
                mix_hex(bg, fg, 0.14),
                mix_hex(bg, fg, 0.22),
            )
        };

        let accent = self.ansi[4].clone();
        let accent_foreground = if is_dark_hex(&accent) {
            "#ffffff".to_string()
        } else {
            "#111827".to_string()
        };
        let solid = if dark {
            mix_hex(fg, bg, 0.08)
        } else {
            mix_hex(fg, bg, 0.10)
        };
        let solid_foreground = bg.clone();

        let mut tokens = ThemeTokens {
            background: bg.clone(),
            canvas,
            chrome,
            surface,
            popover,
            raised,
            hover,
            selected: self.selection.clone(),
            border,
            input,
            foreground: fg.clone(),
            muted: mix_hex(fg, bg, 0.38),
            dim: mix_hex(fg, bg, 0.56),
            accent,
            accent_foreground,
            solid,
            solid_foreground,
            selection: self.selection.clone(),
            working: self.ansi[3].clone(),
            blocked: self.ansi[1].clone(),
            done: self.ansi[2].clone(),
            idle: mix_hex(fg, bg, 0.45),
            unknown: self.ansi[5].clone(),
            ansi: self.ansi.clone(),
        };

        tokens.apply_overrides(&self.colors);
        for ov in extra_overrides {
            tokens.apply_overrides(ov);
        }

        ResolvedTheme {
            name: name.to_string(),
            is_dark: dark,
            source: source.to_string(),
            tokens,
        }
    }
}

pub fn builtin_themes() -> HashMap<String, ThemeFile> {
    let mut map = HashMap::new();
    // 参考 open-claude-ui (Claude Design System) 的温润人文浅色主题
    map.insert(
        "light".to_string(),
        ThemeFile {
            background: "#fcfcfb".into(),
            foreground: "#0b0b0b".into(),
            selection: "#f7e5dd".into(),
            cursor: Some("#c6613f".into()),
            ansi: [
                "#20201f".into(),
                "#d03b3b".into(),
                "#199e70".into(),
                "#b8730a".into(),
                "#2a78d6".into(),
                "#7161e0".into(),
                "#1d8a7a".into(),
                "#6d6b67".into(),
                "#898781".into(),
                "#e05252".into(),
                "#22b07d".into(),
                "#d97757".into(),
                "#4a90e2".into(),
                "#907ee8".into(),
                "#2ca894".into(),
                "#0b0b0b".into(),
            ],
            colors: HashMap::from([
                ("canvas".into(), "#f3f3f0".into()),
                ("chrome".into(), "#f9f9f7".into()),
                ("surface".into(), "#ffffff".into()),
                ("popover".into(), "#ffffff".into()),
                ("raised".into(), "#f0efec".into()),
                ("hover".into(), "#edece8".into()),
                ("selected".into(), "#f7e5dd".into()),
                ("border".into(), "#e4e3dd".into()),
                ("input".into(), "#d2d1c7".into()),
                ("muted".into(), "#52514e".into()),
                ("dim".into(), "#898781".into()),
                ("accent".into(), "#c6613f".into()),
                ("accent_foreground".into(), "#ffffff".into()),
                ("solid".into(), "#0b0b0b".into()),
                ("solid_foreground".into(), "#fcfcfb".into()),
                ("working".into(), "#d97757".into()),
                ("blocked".into(), "#d03b3b".into()),
                ("done".into(), "#199e70".into()),
                ("idle".into(), "#898781".into()),
                ("unknown".into(), "#7161e0".into()),
            ]),
        },
    );
    // 参考 open-claude-ui (Claude Design System) 的暖炭黑暗色主题
    map.insert(
        "night".to_string(),
        ThemeFile {
            background: "#151515".into(),
            foreground: "#f0efec".into(),
            selection: "#3a261f".into(),
            cursor: Some("#d97757".into()),
            ansi: [
                "#1a1a19".into(),
                "#e05a5a".into(),
                "#34b887".into(),
                "#e8a848".into(),
                "#6da7ec".into(),
                "#9688eb".into(),
                "#4ec4b2".into(),
                "#c3c2b7".into(),
                "#6d6b67".into(),
                "#f08080".into(),
                "#5fd4a7".into(),
                "#f09978".into(),
                "#86b6ef".into(),
                "#b4a9f5".into(),
                "#76dcd0".into(),
                "#f0efec".into(),
            ],
            colors: HashMap::from([
                ("canvas".into(), "#0b0b0b".into()),
                ("chrome".into(), "#131313".into()),
                ("surface".into(), "#1a1a19".into()),
                ("popover".into(), "#2c2c2a".into()),
                ("raised".into(), "#20201f".into()),
                ("hover".into(), "#262624".into()),
                ("selected".into(), "#3a261f".into()),
                ("border".into(), "#2c2c2a".into()),
                ("input".into(), "#454442".into()),
                ("muted".into(), "#c3c2b7".into()),
                ("dim".into(), "#898781".into()),
                ("accent".into(), "#d97757".into()),
                ("accent_foreground".into(), "#ffffff".into()),
                ("solid".into(), "#f0efec".into()),
                ("solid_foreground".into(), "#0b0b0b".into()),
                ("working".into(), "#d97757".into()),
                ("blocked".into(), "#e05a5a".into()),
                ("done".into(), "#34b887".into()),
                ("idle".into(), "#898781".into()),
                ("unknown".into(), "#9688eb".into()),
            ]),
        },
    );
    map
}

fn parse_hex_rgb(hex: &str) -> (u8, u8, u8) {
    let s = hex.trim_start_matches('#');
    if s.len() >= 6 && s.is_ascii() {
        let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(128);
        let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(128);
        let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(128);
        (r, g, b)
    } else {
        (128, 128, 128)
    }
}

pub fn is_dark_hex(hex: &str) -> bool {
    let (r, g, b) = parse_hex_rgb(hex);
    let luma = 0.2126 * (r as f32) + 0.7152 * (g as f32) + 0.0722 * (b as f32);
    luma < 128.0
}

pub fn mix_hex(a: &str, b: &str, t: f32) -> String {
    let t = t.clamp(0.0, 1.0);
    let (r1, g1, b1) = parse_hex_rgb(a);
    let (r2, g2, b2) = parse_hex_rgb(b);
    let r = (r1 as f32 + (r2 as f32 - r1 as f32) * t).round() as u8;
    let g = (g1 as f32 + (g2 as f32 - g1 as f32) * t).round() as u8;
    let b = (b1 as f32 + (b2 as f32 - b1 as f32) * t).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_rgb_does_not_panic_on_non_ascii_input() {
        assert_eq!(parse_hex_rgb("#黑色"), (128, 128, 128));
        assert_eq!(parse_hex_rgb("#112233"), (0x11, 0x22, 0x33));
    }
}
