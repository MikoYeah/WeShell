use gpui::{rgba, Hsla};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeId {
    MacOsLight,
    SlateDark,
    TokyoNight,
    Nord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    Beam,
    Block,
    Underline,
}

/// How remote host IPs are shown in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpDisplayMode {
    Full,
    Masked,
    NameOnly,
}

#[derive(Clone, Copy)]
pub struct AppTheme {
    pub id: ThemeId,
    pub name: &'static str,
    pub subtitle: &'static str,
    pub is_light: bool,
    pub bg_base: Hsla,
    pub bg_sidebar: Hsla,
    pub bg_titlebar: Hsla,
    pub bg_surface: Hsla,
    pub bg_elevated: Hsla,
    pub bg_hover: Hsla,
    #[allow(dead_code)]
    pub bg_active: Hsla,
    pub border_subtle: Hsla,
    pub border_strong: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub on_accent: Hsla,
    #[allow(dead_code)]
    pub term_bg_u32: u32,
}

fn c(hex_rgba: u32) -> Hsla {
    rgba(hex_rgba).into()
}

pub fn all_themes() -> Vec<AppTheme> {
    vec![
        theme_for(ThemeId::MacOsLight),
        theme_for(ThemeId::SlateDark),
        theme_for(ThemeId::TokyoNight),
        theme_for(ThemeId::Nord),
    ]
}

pub fn theme_for(id: ThemeId) -> AppTheme {
    match id {
        ThemeId::MacOsLight => AppTheme {
            id,
            name: "浅色 · macOS",
            subtitle: "原生清透浅色",
            is_light: true,
            bg_base: c(0xffffffff),
            bg_sidebar: c(0xf3f4f6ff),
            bg_titlebar: c(0xf3f4f6ff),
            bg_surface: c(0xffffffff),
            bg_elevated: c(0xe8eaeef0),
            bg_hover: c(0x0000000c),
            bg_active: c(0x007aff1c),
            border_subtle: c(0x00000014),
            border_strong: c(0x00000024),
            text_primary: c(0x1d1d1fff),
            text_secondary: c(0x52525bff),
            text_muted: c(0x86868bff),
            accent: c(0x007affff),
            accent_soft: c(0x007aff1a),
            accent_border: c(0x007aff4d),
            on_accent: c(0xffffffff),
            term_bg_u32: 0xffffff,
        },
        ThemeId::SlateDark => AppTheme {
            id,
            name: "深色 · 石墨",
            subtitle: "柔和炭灰暗色",
            is_light: false,
            // Round-10 dark audit: the old ramp (base #2e3138, sidebar
            // #26282e, surface #343841, elevated #373b44) was five
            // near-identical grays with the base LIGHTER than the
            // sidebar, so cards and background blurred together. New
            // macOS-like ramp: deeper base, each layer a clear step
            // apart (base < sidebar < surface < elevated), titlebar
            // unified with the base.
            bg_base: c(0x1e1f24ff),
            bg_sidebar: c(0x26282dff),
            bg_titlebar: c(0x1e1f24ff),
            bg_surface: c(0x2c2f36ff),
            bg_elevated: c(0x363a42ff),
            bg_hover: c(0xffffff13),
            bg_active: c(0xffffff21),
            border_subtle: c(0xffffff1a),
            border_strong: c(0xffffff29),
            text_primary: c(0xf4f5f8ff),
            text_secondary: c(0xc4c8d6ff),
            text_muted: c(0x9aa0b3ff),
            // Sky #38bdf8 was over-saturated for dark mode; macOS dark
            // system blue #0a84ff, white text on it.
            accent: c(0x0a84ffff),
            accent_soft: c(0x0a84ff24),
            accent_border: c(0x0a84ff59),
            on_accent: c(0xffffffff),
            term_bg_u32: 0x1e1f24,
        },
        ThemeId::TokyoNight => AppTheme {
            id,
            name: "Tokyo Night",
            subtitle: "东京夜色蓝紫",
            is_light: false,
            bg_base: c(0x1a1b26ff),
            bg_sidebar: c(0x16161eff),
            bg_titlebar: c(0x14151dff),
            bg_surface: c(0x24283bff),
            bg_elevated: c(0x2c324aff),
            bg_hover: c(0x7aa2f718),
            bg_active: c(0x7aa2f728),
            border_subtle: c(0x7aa2f720),
            border_strong: c(0x7aa2f740),
            text_primary: c(0xc0caf5ff),
            text_secondary: c(0x9aa5ceff),
            // #636da6 was ~2.5:1 on the base — too dim for 10.5px
            // labels. #7a86b8 reads at a glance.
            text_muted: c(0x7a86b8ff),
            accent: c(0x7aa2f7ff),
            accent_soft: c(0x7aa2f724),
            accent_border: c(0x7aa2f759),
            on_accent: c(0x15161eff),
            term_bg_u32: 0x1a1b26,
        },
        ThemeId::Nord => AppTheme {
            id,
            name: "Nord",
            subtitle: "北欧极光灰蓝",
            is_light: false,
            bg_base: c(0x2e3440ff),
            bg_sidebar: c(0x272c36ff),
            bg_titlebar: c(0x242933ff),
            bg_surface: c(0x3b4252ff),
            bg_elevated: c(0x434c5eff),
            bg_hover: c(0x88c0d01a),
            bg_active: c(0x88c0d02b),
            border_subtle: c(0xd8dee91a),
            border_strong: c(0xd8dee933),
            text_primary: c(0xeceff4ff),
            text_secondary: c(0xd8dee9ff),
            // #8893a6 was ~3.5:1 on the base — dim for small labels.
            text_muted: c(0x9aa5b5ff),
            accent: c(0x88c0d0ff),
            accent_soft: c(0x88c0d024),
            accent_border: c(0x88c0d059),
            on_accent: c(0x242933ff),
            term_bg_u32: 0x2e3440,
        },
    }
}
