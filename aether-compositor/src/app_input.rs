//! 输入映射与文本导航（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 按键 → 字符（预览期英文输入；数字键 1-4 保留给布局）。
#[cfg(not(target_os = "linux"))]
pub(crate) fn key_to_char(k: &minifb::Key) -> Option<char> {
    use minifb::Key::*;
    let c = match k {
        A => 'a',
        B => 'b',
        C => 'c',
        D => 'd',
        E => 'e',
        F => 'f',
        G => 'g',
        H => 'h',
        I => 'i',
        J => 'j',
        K => 'k',
        L => 'l',
        M => 'm',
        N => 'n',
        O => 'o',
        P => 'p',
        Q => 'q',
        R => 'r',
        S => 's',
        T => 't',
        U => 'u',
        V => 'v',
        W => 'w',
        X => 'x',
        Y => 'y',
        Z => 'z',
        Space => ' ',
        Comma => ',',
        Period => '.',
        Minus => '-',
        // 数字与常用符号：曾经整段缺失，导致预览里**连数字都打不出来**（2026-09-29 修复）
        Key0 => '0',
        Key1 => '1',
        Key2 => '2',
        Key3 => '3',
        Key4 => '4',
        Key5 => '5',
        Key6 => '6',
        Key7 => '7',
        Key8 => '8',
        Key9 => '9',
        Semicolon => ';',
        Apostrophe => '\'',
        Slash => '/',
        Backslash => '\\',
        Equal => '=',
        _ => return None,
    };
    Some(c)
}

/// minifb 按键 → 导航键（与 evdev 路径的 `input::nav_key` 语义一一对应）。
#[cfg(not(target_os = "linux"))]
pub(crate) fn minifb_nav(k: &minifb::Key) -> Option<input::NavKey> {
    use minifb::Key::*;
    Some(match k {
        Left => input::NavKey::Left,
        Right => input::NavKey::Right,
        Up => input::NavKey::Up,
        Down => input::NavKey::Down,
        Home => input::NavKey::Home,
        End => input::NavKey::End,
        PageUp => input::NavKey::PageUp,
        PageDown => input::NavKey::PageDown,
        Tab => input::NavKey::Tab,
        Delete => input::NavKey::Delete,
        _ => return None,
    })
}

/// 把一段文本插到光标处（逐字符走 `TextCursor`，中文安全）。
pub(crate) fn push_str(input: &mut String, cursor: &mut textview::TextCursor, s: &str) {
    for ch in s.chars() {
        cursor.insert(input, ch);
    }
}

/// 活动窗口若是文本预览，返回 (滚动视图, 总行数, 一屏行数)。
///
/// 三个值一起返回是因为它们必须来自**同一个**窗口状态 —— 分两次借用拿不到。
pub(crate) fn focused_preview(desktop: &mut Desktop) -> Option<(&mut textview::ScrollView, usize, usize)> {
    let idx = desktop.active;
    let w = desktop.wins.get_mut(idx)?;
    if w.kind != draw::WinKind::Preview || is_minimized(w) {
        return None;
    }
    let visible = draw::preview_visible_lines(w.rect);
    let p = w.preview.as_mut()?;
    Some((&mut p.scroll, p.lines.len(), visible))
}

/// 导航键的**三级分流**（2.4）：指令条编辑 → 预览滚动 → 文件列表。
///
/// 优先级是刻意的：
/// 1. 用户正在打字时，左右 / Home / End / Delete 归文本光标（不该被预览或列表抢走）；
/// 2. 活动窗口是文本预览时，翻页键归它的滚动；
/// 3. 其余归文件列表导航。
///
/// 集中在一处而不是散在两个事件循环里 —— 真机（evdev）与预览（minifb）两条路径
/// 各写一套必然漂移。
pub(crate) fn dispatch_nav(
    desktop: &mut Desktop,
    nav: input::NavKey,
    ai_input: &mut String,
    ai_cursor: &mut textview::TextCursor,
    ime: &mut ime::Ime,
    tx: &mpsc::Sender<AiEvent>,
) -> Option<ToastMsg> {
    // IME 正在拼字时，上下键选候选 —— 优先于列表导航与预览滚动
    if ime.composing() {
        match nav {
            input::NavKey::Up => {
                ime.move_selection(-1);
                return None;
            }
            input::NavKey::Down => {
                ime.move_selection(1);
                return None;
            }
            _ => {}
        }
    }
    if !ai_input.is_empty() {
        let len = ai_input.chars().count();
        // 走 `textview::nav_action` 而不是自己 match NavKey ——
        // "哪些键属于文本导航"只应有一处定义，否则迟早和预览/列表的分流漂移
        let handled = match textview::nav_action(nav) {
            Some(textview::TextNav::Left) => {
                ai_cursor.left();
                true
            }
            Some(textview::TextNav::Right) => {
                ai_cursor.right(len);
                true
            }
            Some(textview::TextNav::Home) => {
                ai_cursor.home();
                true
            }
            Some(textview::TextNav::End) => {
                ai_cursor.end(len);
                true
            }
            Some(textview::TextNav::Delete) => {
                ai_cursor.delete(ai_input);
                true
            }
            // PageUp/PageDown 在编辑态留给列表/预览滚动，不归光标
            _ => false,
        };
        if handled {
            return None;
        }
    }
    if let Some((scroll, total, visible)) = focused_preview(desktop) {
        // 窗口尺寸可能变过：先夹取再滚动，否则从越界位置起步会跳一下
        scroll.clamp(total, visible);
        let handled = match nav {
            input::NavKey::PageUp => {
                scroll.page(false, total, visible);
                true
            }
            input::NavKey::PageDown => {
                scroll.page(true, total, visible);
                true
            }
            input::NavKey::Home => {
                scroll.home();
                true
            }
            input::NavKey::End => {
                scroll.end(total, visible);
                true
            }
            _ => false,
        };
        if handled {
            return None;
        }
    }
    // 非编辑态的 Delete：删除文件管理器选中项（走 L2 确认链路，只发起不执行）
    if nav == input::NavKey::Delete {
        return request_delete(desktop, tx);
    }
    apply_nav(desktop, nav)
}

/// 导航键动作：Tab 轮换焦点；方向/翻页/Home/End 在文件网格里移动选择并保持可见。
///
/// `Delete` 不在这里处理 —— 它要么归文本光标（指令条非空），要么走
/// `request_delete`（L2 确认链路）。见 `dispatch_nav`。
pub(crate) fn apply_nav(desktop: &mut Desktop, key: input::NavKey) -> Option<ToastMsg> {
    use input::NavKey::*;
    if key == Tab {
        if desktop.wins.len() < 2 {
            return None;
        }
        let idx = (desktop.active + 1) % desktop.wins.len();
        // 切到**已最小化**的窗口时必须把它恢复 —— 这是 Windows 的 Alt+Tab 语义。
        //
        // 两种错法都要避免：
        // ① 不处理 → 焦点落在一个不可见的窗口上，用户看到的是"按了 Alt+Tab 什么都没发生"；
        // ② 直接跳过最小化的窗口 → 最小化的窗口就**键盘不可达**了（Dock 之外没有入口）。
        if desktop.wins.get(idx).map(is_minimized).unwrap_or(false) {
            restore_if_minimized(desktop, idx);
        }
        // 焦点窗口必须同时是**最上层**窗口。只改 `active` 不改层序的话，
        // 焦点窗口会被别的窗口盖住，而绘制期只给活动窗口登记内容命中区 ——
        // 用户点最上层的可见控件会被后台窗口截胡。
        activate_window(desktop, idx);
        // 用 get 而不是直接索引：默认桌面现在**没有窗口**，索引会越界 panic
        return Some(ToastMsg::new(
            format!("焦点：{}", desktop.wins.get(desktop.active)?.title),
            format!("Focus: {}", desktop.wins.get(desktop.active)?.title),
        ));
    }
    if key == Delete {
        return None;
    }
    let g = active_files_grid(desktop)?;
    let per_page = g.page_size().max(1);
    let total = desktop.entries.len();
    if total == 0 {
        return None;
    }
    let cur = desktop.sel.cursor().unwrap_or(0).min(total - 1);
    let cols = g.cols.max(1);
    let next = match key {
        Down => (cur + cols).min(total - 1),
        Up => cur.saturating_sub(cols),
        Right => (cur + 1).min(total - 1),
        Left => cur.saturating_sub(1),
        PageDown => (cur + per_page).min(total - 1),
        PageUp => cur.saturating_sub(per_page),
        Home => 0,
        End => total - 1,
        _ => cur,
    };
    // Shift+方向：从锚点扩到新落点（不打开、不丢已有区间）
    if crate::input::mods().shift {
        desktop.sel.extend_key(next);
    } else {
        desktop.sel.move_to(next);
    }
    desktop.scroll = draw::scroll_to_show(next, desktop.scroll, per_page);
    None
}
