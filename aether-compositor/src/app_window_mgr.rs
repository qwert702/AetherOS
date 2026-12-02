//! 窗口最小化、聚焦与应用唤起（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 最小化窗口时把 `rect` 挪到的 x 坐标（屏外）。
///
/// 为什么用"挪出屏外"而不是给 `Win` 加 `minimized` 字段：
/// 挪出屏外后，**渲染、命中测试（标题栏/边缘/内容区）、平铺全都自然跳过它**，
/// 不需要改 9 处 `Win` 构造点，也不会漏掉某个循环。恢复时从 `minimized_rect` 取回原矩形。
/// 用一个具名常量而不是散落的魔数。
pub(crate) const MINIMIZED_X: i32 = -10_000;

/// 判断窗口是否处于最小化（屏外）。
pub(crate) fn is_minimized(win: &Win) -> bool {
    win.rect.x <= MINIMIZED_X
}

/// 把指定窗口抬到最上层并设为活动窗口。返回 `false` = 索引已失效。
///
/// Dock 点击已有窗口时必须调用它：只改 `desktop.active` 不会改变绘制顺序，
/// 窗口可能仍然被别的窗口盖住，看起来像“点了没反应”。
pub(crate) fn activate_window(desktop: &mut Desktop, idx: usize) -> bool {
    if idx >= desktop.wins.len() {
        return false;
    }
    let win = desktop.wins.remove(idx);
    desktop.wins.push(win);
    desktop.active = desktop.wins.len() - 1;
    true
}

/// 找到属于某个稳定应用身份的窗口（后开的优先）。
///
/// **不能按标题查**：文件管理器进入目录后标题会变成目录名，英文界面下标题
/// 也不是 `APP_TITLES` 的中文常量。这个问题会让 Dock 每次点击都误以为
/// “没有同类窗口”，从而不断叠窗。
pub(crate) fn find_app_window(desktop: &Desktop, app: &draw::AppId) -> Option<usize> {
    desktop.wins.iter().rposition(|w| w.app.as_ref() == Some(app))
}

/// 打开内建应用：已有同类窗口就恢复并抬到最前，否则新建。
///
/// Dock / 控制中心 / 命令面板都该用这个，而不是无条件 `open_app`；
/// 只有菜单「新建窗口」和桌面图标是明确的“再开一个”入口。
pub(crate) fn open_or_focus_builtin(desktop: &mut Desktop, icon: usize) -> Option<ToastMsg> {
    let app = draw::AppId::Builtin(icon);
    if let Some(idx) = find_app_window(desktop, &app) {
        restore_if_minimized(desktop, idx);
        activate_window(desktop, idx);
        None
    } else {
        open_app(desktop, icon)
    }
}

/// 标题栏三键里的哪一颗被点中。
///
/// 两条渲染路径（预览 / fbdev）都必须走这一条判定：曾经预览路径里
/// `else if close.contains(...)` 被复制成了两次，第一份执行的是最小化，
/// 于是红灯永远关不了窗、还静默把窗口挪出屏幕。把判定抽出来之后，
/// 顺序（最小化 → 关闭 → 最大化）只有一份，两个循环不再各写一套。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowLightAction {
    Minimize,
    Zoom,
    Close,
}

pub(crate) fn window_light_action(
    min: &Rect,
    zoom: &Rect,
    close: &Rect,
    mx: f32,
    my: f32,
) -> Option<WindowLightAction> {
    if min.contains(mx, my) {
        Some(WindowLightAction::Minimize)
    } else if close.contains(mx, my) {
        Some(WindowLightAction::Close)
    } else if zoom.contains(mx, my) {
        Some(WindowLightAction::Zoom)
    } else {
        None
    }
}

/// 最小化：移出屏外 + 脱离平铺（`floating`），并记住原矩形以便恢复。
///
/// 若最小化的是当前活动窗口，焦点要落到**最上面的可见窗口**；
/// 否则键盘会继续送进一个已经看不见的终端，用户会以为系统卡死。
pub(crate) fn minimize_window(desktop: &mut Desktop, idx: usize) -> Option<ToastMsg> {
    let was_active = desktop.active == idx;
    let title = desktop.wins.get(idx)?.title.clone();
    let win = desktop.wins.get_mut(idx)?;
    if is_minimized(win) {
        return None;
    }
    win.minimized_rect = Some(win.rect);
    win.rect = Rect { x: MINIMIZED_X, y: win.rect.y, w: win.rect.w, h: win.rect.h };
    win.target = None;
    // 保留原来的 floating 归属：平铺窗口恢复后应回到布局，浮动窗口仍浮动。
    // 布局循环现在会跳过最小化窗口，所以不再需要靠 floating=true 挡住它。
    if was_active {
        // 后画的窗口在上层：从尾部向前找第一个仍然可见的窗口
        desktop.active = desktop
            .wins
            .iter()
            .enumerate()
            .rev()
            .find(|(_, w)| !is_minimized(w))
            .map(|(i, _)| i)
            .unwrap_or(idx);
    }
    Some(ToastMsg::new(format!("{title} 已最小化（点 Dock 图标恢复）"), format!("\"{title}\" minimized (click its Dock icon to restore)")))
}

/// 若窗口已最小化则恢复（Dock 图标点击走这里）。返回 `true` = 确实恢复了。
///
/// 两条渲染循环都会用到：Dock 点击已有窗口时先恢复最小化，再抬到最前。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn restore_if_minimized(desktop: &mut Desktop, idx: usize) -> bool {
    let Some(win) = desktop.wins.get_mut(idx) else {
        return false;
    };
    if !is_minimized(win) {
        return false;
    }
    let r = win.minimized_rect.take().unwrap_or(Rect { x: 200, y: 90, w: 560, h: 400 });
    win.rect = r;
    win.target = Some(r);
    // 保持原来的布局归属：平铺窗口下一次布局会重新落位，浮动窗口留在原处。
    true
}

/// 焦点若落在最小化窗口上，转移给最上面的可见窗口。
///
/// 切虚拟桌面回来后 `active` 可能指向一个仍被最小化的窗口 —— 键盘会继续
/// 送进看不见的终端。返回 `true` 表示焦点被改过。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn focus_topmost_visible(desktop: &mut Desktop) -> bool {
    if desktop.wins.is_empty() {
        return false;
    }
    let active_minimized = desktop
        .wins
        .get(desktop.active)
        .map(is_minimized)
        .unwrap_or(true);
    if !active_minimized {
        return false;
    }
    if let Some(i) = desktop
        .wins
        .iter()
        .enumerate()
        .rev()
        .find(|(_, w)| !is_minimized(w))
        .map(|(i, _)| i)
    {
        if i != desktop.active {
            desktop.active = i;
            return true;
        }
    }
    false
}
