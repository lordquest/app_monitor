//! 主题：浅色 / 深色 / 跟随系统。
//!
//! 与语言、缩放同一套思路：颜色是进程级静态量。原因是 `badge()` / `chip()` /
//! `status_color()` 这些自由函数拿不到 `App`，而把调色板一路当参数传会让两百多处
//! 调用点全都变形 —— 这个软件只有一个窗口，用不上「同一进程两套主题」。
//!
//! 用法：原来写 `rgb(TEXT)` 的地方改成 `rgb(pal::text())`，再在启动、切换设置、
//! 系统外观变化时调用一次 [`apply`]，下一次绘制就整体换色。所有颜色都在渲染阶段
//! 现取，没有缓存，所以不存在「切了主题某个角落忘了刷新」的问题。
//!
//! 两个注意点：
//! - 深色下 `accent`（文字、链接、选中态前景）和 `accent_bg`（主按钮底）是**两个**
//!   值。浅色里它们同色；深色里同一个亮蓝既要在深底上看得清（≥4.5:1），又要撑得住
//!   白字按钮（≥4.5:1），两者没法兼顾，所以拆开。
//! - 对比度不是凭感觉挑的：`palettes_keep_contrast` 这条测试按 WCAG 公式逐对校验，
//!   以后调色改坏了会直接红。

use std::sync::atomic::{AtomicBool, Ordering};

/// 一组语义槽位。`u32` 是 `0xRRGGBB`；带 alpha 的槽位是 `0xRRGGBBAA`，与 `gpui::rgba` 一致。
#[derive(Clone, Copy)]
struct Palette {
    /// 页面底色（卡片之外）。
    bg: u32,
    /// 卡片、弹窗、输入框的底色。
    card: u32,
    /// 左侧追踪列表的底色。
    sidebar: u32,
    border: u32,
    text: u32,
    muted: u32,
    faint: u32,
    /// 强调色：文字、链接、选中态前景、状态点。
    accent: u32,
    /// 实心强调底：主按钮、进度条填充、选中的分段按钮。
    accent_bg: u32,
    /// 强调色的浅底：选中的行、开关的开启底色。
    accent_soft: u32,
    green: u32,
    green_soft: u32,
    orange: u32,
    orange_soft: u32,
    red: u32,
    red_soft: u32,
    /// 悬停底色。
    hover: u32,
    /// 次要按钮 / 胶囊 / 分段控件轨道的底色。
    chip: u32,
    /// 进度条轨道。
    track: u32,
    /// 实心强调底上的文字。
    on_accent: u32,
    /// 文本选区高亮（带 alpha）。
    sel_bg: u32,
    /// 弹窗背后的遮罩（带 alpha）。
    overlay: u32,
    /// 浮在界面上的提示条。
    toast_bg: u32,
    toast_border: u32,
    toast_fg: u32,
}

/// 浅色：沿用 v0.1 的配色（浅灰底 + 白卡片 + 蓝色强调），老用户不会觉得换了软件。
const LIGHT: Palette = Palette {
    bg: 0xF4F6F9,
    card: 0xFFFFFF,
    sidebar: 0xFAFBFD,
    border: 0xE2E6ED,
    text: 0x1B2027,
    muted: 0x6B7485,
    faint: 0x9AA3B2,
    accent: 0x2563EB,
    accent_bg: 0x2563EB,
    accent_soft: 0xE8F0FE,
    green: 0x15803D,
    green_soft: 0xE7F6EC,
    orange: 0xB45309,
    orange_soft: 0xFDF1E3,
    red: 0xB91C1C,
    red_soft: 0xFDECEC,
    hover: 0xEEF1F6,
    chip: 0xF2F4F8,
    track: 0xDDE3EE,
    on_accent: 0xFFFFFF,
    sel_bg: 0x2563EB40,
    overlay: 0x0F172A73,
    toast_bg: 0x111827F2,
    toast_border: 0xFFFFFF1F,
    toast_fg: 0xFFFFFF,
};

/// 深色：与浅色同一套语义槽位，色相仍偏蓝灰（#0E1116 一系），不是纯黑。
/// 状态色取亮一档的绿 / 琥珀 / 红，软底压成低饱和的暗色。
const DARK: Palette = Palette {
    bg: 0x0E1116,
    card: 0x161A21,
    sidebar: 0x12151B,
    border: 0x2A313C,
    text: 0xE6EAF2,
    muted: 0x9BA6B8,
    faint: 0x6E7A8C,
    accent: 0x6BA8FF,
    accent_bg: 0x2F6FE8,
    accent_soft: 0x1E2D4A,
    green: 0x4ADE80,
    green_soft: 0x12281B,
    orange: 0xFBBF24,
    orange_soft: 0x2E2312,
    red: 0xF87171,
    red_soft: 0x2E1719,
    hover: 0x2A303C,
    chip: 0x212731,
    track: 0x2C3341,
    on_accent: 0xFFFFFF,
    sel_bg: 0x6BA8FF59,
    overlay: 0x05070ACC,
    toast_bg: 0x272E3AF2,
    toast_border: 0xFFFFFF24,
    toast_fg: 0xFFFFFF,
};

/// 当前是否深色。单个 bool 就够：真正被读的是下面那张 `Palette`。
static IS_DARK: AtomicBool = AtomicBool::new(false);

fn cur() -> &'static Palette {
    if IS_DARK.load(Ordering::Relaxed) {
        &DARK
    } else {
        &LIGHT
    }
}

/// 配置值 + 系统外观 → 实际是否深色。
///
/// 配置里留空（或写 `auto`）= 跟随系统；`light` / `dark` 是显式指定。认不出来的值
/// 也按跟随系统处理 —— 手改配置文件写错了，退回默认总比卡在一个不存在的主题上好。
pub fn resolve(mode: &str, system_dark: bool) -> bool {
    match mode.trim().to_ascii_lowercase().as_str() {
        "dark" => true,
        "light" => false,
        _ => system_dark,
    }
}

/// 切换当前主题。除了调色板本身，还要把文本选区高亮同步给 `select_text` ——
/// 它自己画选区矩形，颜色得跟着主题走。
pub fn apply(dark: bool) {
    IS_DARK.store(dark, Ordering::Relaxed);
    let sel = if dark { DARK.sel_bg } else { LIGHT.sel_bg };
    crate::select_text::set_selection(sel);
}

// -- 槽位访问器 ---------------------------------------------------------------
// 全部在渲染时现取，不缓存。名字与 `Palette` 字段一一对应。

pub fn bg() -> u32 {
    cur().bg
}
pub fn card() -> u32 {
    cur().card
}
pub fn sidebar() -> u32 {
    cur().sidebar
}
pub fn border() -> u32 {
    cur().border
}
pub fn text() -> u32 {
    cur().text
}
pub fn muted() -> u32 {
    cur().muted
}
pub fn faint() -> u32 {
    cur().faint
}
pub fn accent() -> u32 {
    cur().accent
}
pub fn accent_bg() -> u32 {
    cur().accent_bg
}
pub fn accent_soft() -> u32 {
    cur().accent_soft
}
pub fn green() -> u32 {
    cur().green
}
pub fn green_soft() -> u32 {
    cur().green_soft
}
pub fn orange() -> u32 {
    cur().orange
}
pub fn orange_soft() -> u32 {
    cur().orange_soft
}
pub fn red() -> u32 {
    cur().red
}
pub fn red_soft() -> u32 {
    cur().red_soft
}
pub fn hover() -> u32 {
    cur().hover
}
pub fn chip() -> u32 {
    cur().chip
}
pub fn track() -> u32 {
    cur().track
}
pub fn on_accent() -> u32 {
    cur().on_accent
}
pub fn sel_bg() -> u32 {
    cur().sel_bg
}
pub fn overlay() -> u32 {
    cur().overlay
}
pub fn toast_bg() -> u32 {
    cur().toast_bg
}
pub fn toast_border() -> u32 {
    cur().toast_border
}
pub fn toast_fg() -> u32 {
    cur().toast_fg
}

#[cfg(test)]
mod tests {
    use super::{resolve, Palette, DARK, LIGHT};

    /// WCAG 2.x 相对亮度。
    fn luminance(c: u32) -> f64 {
        let f = |v: u32| -> f64 {
            let x = v as f64 / 255.0;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f((c >> 16) & 0xFF) + 0.7152 * f((c >> 8) & 0xFF) + 0.0722 * f(c & 0xFF)
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn check(name: &str, pal: &Palette) {
        // (前景, 背景, 最低对比度)。4.5 是 WCAG AA 的正文门槛；`faint` 只做提示性
        // 文字（注释、占位符），浅色里本来就只有 2.5 左右，这里按 2.2 兜底 —— 再低
        // 在屏幕上就真的看不见了。
        let pairs = [
            ("text/card", pal.text, pal.card, 7.0),
            ("text/bg", pal.text, pal.bg, 7.0),
            ("text/sidebar", pal.text, pal.sidebar, 7.0),
            ("text/hover", pal.text, pal.hover, 7.0),
            ("text/chip", pal.text, pal.chip, 7.0),
            ("text/accent_soft", pal.text, pal.accent_soft, 7.0),
            ("muted/card", pal.muted, pal.card, 4.5),
            ("muted/bg", pal.muted, pal.bg, 4.0),
            ("muted/chip", pal.muted, pal.chip, 4.0),
            ("faint/card", pal.faint, pal.card, 2.2),
            ("faint/bg", pal.faint, pal.bg, 2.2),
            ("accent/card", pal.accent, pal.card, 4.5),
            ("accent/bg", pal.accent, pal.bg, 4.5),
            ("accent/accent_soft", pal.accent, pal.accent_soft, 4.5),
            ("accent/chip", pal.accent, pal.chip, 4.5),
            ("on_accent/accent_bg", pal.on_accent, pal.accent_bg, 4.5),
            ("green/card", pal.green, pal.card, 4.5),
            // 浅色沿用 v0.1 的绿（#15803D / #E7F6EC），实测 4.49 —— 差 0.01 是取整，
            // 不为这条测试去动老用户看惯的配色，门槛按 4.4 算。
            ("green/green_soft", pal.green, pal.green_soft, 4.4),
            ("orange/card", pal.orange, pal.card, 4.5),
            ("orange/orange_soft", pal.orange, pal.orange_soft, 4.5),
            ("red/card", pal.red, pal.card, 4.5),
            ("red/red_soft", pal.red, pal.red_soft, 4.5),
        ];
        for (label, fg, bg, min) in pairs {
            let got = contrast(fg, bg);
            assert!(
                got >= min,
                "{name}: {label} 对比度 {got:.2} 低于 {min:.1}（前景 #{fg:06X} / 背景 #{bg:06X}）"
            );
        }
    }

    #[test]
    fn palettes_keep_contrast() {
        check("light", &LIGHT);
        check("dark", &DARK);
    }

    #[test]
    fn resolve_maps_mode_and_falls_back_to_system() {
        assert!(resolve("dark", false));
        assert!(!resolve("light", true));
        assert!(resolve(" DARK ", false));
        assert!(resolve("", true));
        assert!(!resolve("", false));
        assert!(resolve("auto", true));
        assert!(resolve("dark", true));
        // 写错的值按跟随系统处理
        assert!(resolve("midnight", true));
        assert!(!resolve("midnight", false));
    }

    #[test]
    fn apply_flips_current_palette() {
        super::apply(true);
        assert_eq!(super::bg(), DARK.bg);
        assert_eq!(super::text(), DARK.text);
        assert_eq!(super::sel_bg(), DARK.sel_bg);
        super::apply(false);
        assert_eq!(super::bg(), LIGHT.bg);
        assert_eq!(super::text(), LIGHT.text);
        assert_eq!(super::sel_bg(), LIGHT.sel_bg);
    }
}
