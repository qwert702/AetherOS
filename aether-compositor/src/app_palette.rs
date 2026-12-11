//! 命令面板（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 把 `input::UiEvent` 映射成面板认识的按键；不归面板的事件返回 `None`。
///
/// 面板**不直接依赖输入层**（那样它的按键行为就没法脱离 evdev 事件测），
/// 所以这里做一次薄薄的转换。
///
/// 这里曾经把所有未识别事件兜底成 `Escape`。后果不是"面板更安全"，而是
/// **鼠标经过、按下、Shift/F1 之类任意键都会把面板直接关掉** —— 面板打开后
/// 稍微动一下指针就消失，用户以为快捷键失灵。模态期间不认识的事件应当是
/// "吞掉但保持打开"，而不是替用户按 Esc；关闭只由真正的 Escape 触发。
// 纯逻辑（只碰 UiEvent / PaletteKey），不含平台调用；非 Linux 构建里确实没人调用，
// 允许 dead_code 只是为了保住「Windows 侧 0 警告」，不影响跨平台单测。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn palette_key_of(ev: &input::UiEvent) -> Option<crate::palette::PaletteKey> {
    use crate::palette::PaletteKey as K;
    match ev {
        input::UiEvent::Char(c) => Some(K::Char(*c)),
        input::UiEvent::Backspace => Some(K::Backspace),
        input::UiEvent::Enter => Some(K::Enter),
        input::UiEvent::Escape => Some(K::Escape),
        // 上下键在输入层走 Nav
        input::UiEvent::Nav(input::NavKey::Up) => Some(K::Up),
        input::UiEvent::Nav(input::NavKey::Down) => Some(K::Down),
        _ => None,
    }
}

/// 命令面板打开时，哪些指针事件必须继续走鼠标处理才能点到面板。
///
/// 面板的键盘路由是模态，但**指针不能一起被模态吞掉**：
/// `palette_hit` 和"点面板外关闭"都在 MouseUp 分支里，如果 MouseUp 被
/// `KeyRoute::Palette` 提前吞掉，面板将永远点不到、也点不关。
/// 滚轮不在此列：面板没有滚轮语义，应当吞掉，不能滚到背后的文件列表。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn palette_pointer_passthrough(ev: &input::UiEvent) -> bool {
    matches!(
        ev,
        input::UiEvent::MouseMove { .. }
            | input::UiEvent::MouseAbs { .. }
            | input::UiEvent::MouseDown
            | input::UiEvent::MouseUp
    )
}

/// 面板的条目表：**三个来源装配**（应用 / 设置页 / 当前目录条目）。
///
/// 文件只取**当前目录**（`desktop.entries`，来自已有的 read_dir）——
/// 全盘递归搜索要索引与权限模型，是另一个量级；这里不做，也不假装做了。
#[cfg(target_os = "linux")]
pub(crate) fn palette_items(desktop: &Desktop) -> Vec<crate::palette::Item> {
    // 直接借数组当切片：`iter().copied().collect()` 会多分配一个 Vec，
    // 而这里只需要 `&[&str]`（APP_TITLES 是 `[&str; 5]`）
    let apps: &[&str] = &APP_TITLES;
    let pages: Vec<(&str, &str)> = settings::PAGES
        .iter()
        .map(|p| (p.title, p.title_en))
        .collect();
    let entries: Vec<(String, bool)> = desktop
        .entries
        .iter()
        .map(|e| (e.name.clone(), e.is_dir))
        .collect();
    crate::palette::build_items(apps, &pages, &entries)
}

/// 执行面板选中项。
///
/// 三类的落点都是**已有能力**，面板不新造动作：
/// * 应用 → `open_app`（与点图标同一条路）；
/// * 设置页 → 打开/激活设置窗口并切到那一页（与点左栏同一条路）；
/// * 文件 → `open_entry`（与在文件列表里回车同一条路）。
#[cfg(target_os = "linux")]
pub(crate) fn run_palette_target(
    desktop: &mut Desktop,
    renderer: &mut draw::Renderer,
    target: crate::palette::Target,
    toast: &mut Option<(ToastMsg, std::time::Instant)>,
) {
    use crate::palette::Target;
    match target {
        Target::OpenApp(i) => {
            if let Some(msg) = open_or_focus_builtin(desktop, i) {
                push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Info);
            }
        }
        Target::GotoPage(i) => {
            renderer.settings_page = i.min(settings::PAGES.len().saturating_sub(1));
            // 没有设置窗口就开一个；已有则恢复/抬到最前（不能只改 active 索引，
            // 那样窗口可能仍被别的窗口盖住）。
            if let Some(msg) = open_or_focus_builtin(desktop, 4) {
                push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Info);
            }
        }
        Target::OpenFile(i) => {
            if i < desktop.entries.len() {
                // 从命令面板跳进来的动作是"打开这一项"，不是"圈选"，所以走单选
                desktop.sel.click(i);
                if let Some(msg) = open_entry(desktop, i) {
                    push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                }
            }
        }
    }
}
