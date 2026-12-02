//! 布局切换与窗口开关（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 切换布局（键盘路径）；返回 toast 文案。
pub(crate) fn set_layout(desktop: &mut Desktop, lay: Layout) -> Option<ToastMsg> {
    if lay == desktop.layout {
        return None;
    }
    desktop.layout = lay;
    for w in &mut desktop.wins {
        // 最小化的窗口必须继续留在屏外：`floating` 是它不被平铺拉回来的唯一保护。
        // 以前这里无条件清零，切一次布局就会把最小化的窗口“复活”进平铺网格。
        if is_minimized(w) {
            continue;
        }
        w.floating = false;
        w.target = None;
        // 切布局等于放弃原来的最大化状态；否则绿灯下一次会“恢复”到一个
        // 早已不存在的旧矩形，而不是重新最大化。
        w.restore = None;
        w.restore_floating = false;
    }
    Some(ToastMsg::new(format!("布局：{}", lay.label_in(crate::i18n::Lang::Zh)), format!("Layout: {}", lay.label_in(crate::i18n::Lang::En))))
}

// ---------------------------------------------------------------------------
// 窗口管理与键盘导航：**两条渲染路径（预览 / fbdev）共用同一份实现**。
// 写在各自的事件循环里迟早会漂移成"预览能关窗、真机不能"这类只在一条路径成立的差异。
// ---------------------------------------------------------------------------

/// 关闭窗口。返回 toast 文案。
///
/// **必须同时修正 `active`**：窗口数组被移除后旧索引会越界。调用方还负责清 `drag`——
/// 拖拽中关掉被拖的窗口正是 P2-3 那类 panic 的来源。
pub(crate) fn close_window(desktop: &mut Desktop, idx: usize) -> Option<(usize, ToastMsg, draw::Win)> {
    if idx >= desktop.wins.len() {
        return None;
    }
    // §5.1：**交出整个窗口**（而不是只要标题）—— 调用方把它放进"最近关闭"托盘，
    // 这样"撤销关闭"能把**同一个窗口连同活会话**放回来。
    let win = desktop.wins.remove(idx);
    let title = win.title.clone();
    if desktop.wins.is_empty() {
        desktop.active = 0;
    } else {
        // 关掉的不在活动项之前时，焦点前移一位；总体再夹一次，防越界
        if desktop.active > idx {
            desktop.active -= 1;
        }
        desktop.active = desktop.active.min(desktop.wins.len() - 1);
        // 若落到一个已最小化的窗口上，焦点继续给最上面的可见窗口 ——
        // 否则键盘会进入看不见的终端，用户以为系统卡死。
        if is_minimized(&desktop.wins[desktop.active]) {
            if let Some(i) = desktop
                .wins
                .iter()
                .enumerate()
                .rev()
                .find(|(_, w)| !is_minimized(w))
                .map(|(i, _)| i)
            {
                desktop.active = i;
            }
        }
        // 保证“焦点窗口 = 最上层窗口”：关掉上方窗口后原活动窗口可能被压到
        // 下层，而绘制期只给活动窗口登记内容命中区。
        focus_topmost_visible(desktop);
        let active = desktop.active;
        activate_window(desktop, active);
    }
    Some((idx, ToastMsg::new(format!("已关闭「{title}」"), format!("Closed \"{title}\"")), win))
}

/// 最大化 / 恢复。用 `restore` 记住原矩形，再点一次回到原位。
pub(crate) fn toggle_zoom(desktop: &mut Desktop, idx: usize, work: draw::Rect) -> Option<ToastMsg> {
    let win = desktop.wins.get_mut(idx)?;
    match win.restore.take() {
        Some(prev) => {
            // 恢复布局归属：平铺窗口最大化前 floating=false，恢复后要回到布局；
            // 浮动窗口恢复后仍浮动。此前一律留 floating=true，最大化再恢复的平铺窗口
            // 会永远漂在网格上。
            win.floating = win.restore_floating;
            win.target = Some(prev);
            Some(ToastMsg::new(format!("已恢复「{}」", win.title), format!("Restored \"{}\"", win.title)))
        }
        None => {
            win.restore = Some(win.rect);
            win.restore_floating = win.floating;
            win.floating = true; // 脱离平铺，否则下一帧会被布局覆盖回去
            win.target = Some(work);
            Some(ToastMsg::new(format!("已最大化「{}」", win.title), format!("Maximized \"{}\"", win.title)))
        }
    }
}

/// 活动窗口若是文件管理器，返回它的网格布局（键盘导航要与画出来的一致）。
pub(crate) fn active_files_grid(desktop: &Desktop) -> Option<draw::GridLayout> {
    let win = desktop.wins.get(desktop.active)?;
    if win.kind != draw::WinKind::Files || is_minimized(win) {
        return None;
    }
    Some(draw::grid_layout(draw::files_grid_rect(win.rect)))
}

/// 截图模式下立即就位（无缓动）。
///
/// **最小化窗口与浮动窗口必须跳过**：这个函数也被“撤销改布局”“撤销关窗”
/// 调用，不是纯截图工具。若无条件按平铺目标写 `rect`，会把屏外的最小化窗口
/// 拉回桌面，也会把用户手动摆好的浮动窗口硬塞回网格。
#[cfg_attr(target_os = "linux", allow(dead_code))] // 仅预览/走查路径使用
pub(crate) fn snap_now(desktop: &mut Desktop, lay: Layout) {
    let work = layout::work_area(WIDTH, HEIGHT);
    let tg = layout::tiled_targets(desktop.wins.len(), lay, work);
    for (i, w) in desktop.wins.iter_mut().enumerate() {
        if is_minimized(w) || w.floating {
            continue;
        }
        if let Some(r) = tg[i] {
            w.rect = r;
            w.target = None;
        }
    }
}
