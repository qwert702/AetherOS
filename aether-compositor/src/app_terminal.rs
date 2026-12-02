//! 终端窗口维护与按键投喂（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 点击是否落在**活动终端**的内容区里（决定按下是"选择文本"还是别的交互）。
pub(crate) fn active_term_contains(desktop: &Desktop, _tr: Option<&text::TextRenderer>, mx: f32, my: f32) -> bool {
    let Some(win) = desktop.wins.get(desktop.active) else {
        return false;
    };
    let Some(_) = win.term.as_ref() else {
        return false;
    };
    draw::term_content_rect(win.rect).contains(mx, my)
}

/// 终端拖选的每帧推进。`start_new = true` 表示按下那一刻（重设起点）。
///
/// 终端聚焦时，内容区里的按下/拖动是**选择文本**而不是拖动窗口 ——
/// 这与所有终端的行为一致。
pub(crate) fn terminal_drag_select(
    desktop: &mut Desktop,
    tr: Option<&text::TextRenderer>,
    mx: f32,
    my: f32,
    start_new: bool,
) -> bool {
    let cell = match tr {
        Some(t) => t.mono_cell(),
        None => (8.0, 18.0),
    };
    let Some(win) = desktop.wins.get_mut(desktop.active) else {
        return false;
    };
    let Some(t) = win.term.as_mut() else {
        return false;
    };
    let content = draw::term_content_rect(win.rect);
    let (cols, rows) = draw::term_grid_size(win.rect, cell.0, cell.1);
    if !content.contains(mx, my) {
        return false;
    }
    let (c, r) = term::Terminal::cell_at(content, cell.0, cell.1, mx, my, cols, rows);
    t.select_at(c, r, start_new);
    true
}

/// 活动窗口是否是终端 —— 决定键盘归谁。
///
/// 终端是文本界面：它拿到焦点时，按键（尤其是 Ctrl+C/Ctrl+W 这类）
/// 属于 shell 而不属于窗口管理器。否则 `Ctrl+C` 会被当成"关窗"，终端里永远中断不了命令。
///
/// 只认 `TermStatus::Running`：shell 已经 `exit` 的终端窗口仍然画着"会话已结束"，
/// 但此时它没有任何输入对象。若继续让它吃键，Ctrl+K/Ctrl+W/Super 全被吞进
/// 一个死会话，用户只能靠鼠标点别的窗口才能恢复 —— 键盘用户会被困死。
pub(crate) fn focused_terminal(desktop: &Desktop) -> bool {
    desktop
        .wins
        .get(desktop.active)
        .map(|w| {
            w.term
                .as_ref()
                .map(|t| *t.status() == crate::term::TermStatus::Running)
                .unwrap_or(false)
                && !is_minimized(w)
        })
        .unwrap_or(false)
}

/// 每帧维护终端会话：读 PTY、并把窗口尺寸同步成 winsize。
///
/// 两条渲染路径共用一份（否则会出现"真机能刷新、预览不刷新"这类只在一条路径成立的差异）。
pub(crate) fn maintain_terminals(desktop: &mut Desktop, tr: Option<&text::TextRenderer>) {
    let (cw, ch) = match tr {
        Some(t) => t.mono_cell(),
        None => (8.0, 18.0),
    };
    for win in desktop.wins.iter_mut() {
        if let Some(t) = win.term.as_mut() {
            t.pump();
            let (cols, rows) = draw::term_grid_size(win.rect, cw, ch);
            t.resize(cols, rows);
        }
    }
}

/// evdev 事件 → 终端按键（返回 `None` 表示这个事件与终端无关，交给上层照常处理）。
/// 仅真机（Linux）路径使用 —— 预览路径走 minifb 自己的键映射。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn term_key_from_ui(ev: &input::UiEvent) -> Option<term::TermKey> {
    Some(match ev {
        input::UiEvent::Char(c) => term::TermKey::Char(*c),
        // Ctrl+Shift+X 是剪贴板动作（复制/粘贴），不归 shell —— 返回 None 交给上层
        input::UiEvent::Ctrl(c, false) => term::TermKey::Ctrl(*c),
        input::UiEvent::Ctrl(_, true) => return None,
        input::UiEvent::Enter => term::TermKey::Enter,
        input::UiEvent::Backspace => term::TermKey::Backspace,
        input::UiEvent::Escape => term::TermKey::Escape,
        input::UiEvent::Nav(k) => term::TermKey::Nav(*k),
        _ => return None,
    })
}

/// 把终端按键写进活动窗口的会话。返回是否已消费该按键。
/// 把按键送给活动终端。返回是否真的送进去了（活动窗口不是终端则为 false）。
///
/// **中文输入法在这里介入**（2.3）：被 IME 吃掉的字符不进 PTY —— 否则拼音字母会
/// 直接打到 shell 里，用户看到的是 `nihao` 而不是「你好」。
pub(crate) fn feed_terminal(desktop: &mut Desktop, key: term::TermKey, ime: &mut ime::Ime) -> bool {
    let bytes: Option<Vec<u8>> = match key {
        term::TermKey::Char(c) => {
            let mut committed: Option<String> = None;
            if ime.composing() {
                if let Some(d) = c.to_digit(10).filter(|d| *d >= 1) {
                    committed = ime.select_index(d as usize - 1);
                } else if c == ' ' {
                    committed = ime.commit();
                }
            }
            match committed {
                Some(text) => Some(text.into_bytes()),
                // 未被 IME 吃掉的字符才送 PTY
                None => ime.push(c).map(String::into_bytes),
            }
        }
        // 拼字中退格 = 删拼音，不送 PTY
        term::TermKey::Backspace if ime.backspace() => None,
        other => Some(term::bytes_for(other)),
    };

    let Some(t) = desktop
        .wins
        .get_mut(desktop.active)
        .and_then(|w| w.term.as_mut())
    else {
        return false;
    };
    if let Some(b) = bytes {
        t.write(&b);
    }
    // 键入即清选区（与所有终端一致：开始打字就意味着放弃选择）
    t.clear_selection();
    true
}
