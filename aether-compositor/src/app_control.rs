//! 控制中心、电源动作与菜单项（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 在后台线程里发起 `system_power` 工具调用。
///
/// 独立线程 + 超时（与 `control_service` 同一套路）：IPC 往返绝不阻塞渲染。
/// `approval` 传 None —— L3 会被闸门拦下并回 `NeedsConfirmation`，
/// 主循环据此弹出确认卡片；用户输入回显后带令牌重发才会真正执行。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn spawn_power_tool(action: aether_ipc::PowerAction, tx: &mpsc::Sender<AiEvent>) {
    let a = action.as_str();
    // confirm 与 action 必须逐字相同：这是 aetherd 侧的回显校验（防误点）
    let args = serde_json::json!({ "action": a, "confirm": a });
    let tx = tx.clone();
    std::thread::spawn(move || {
        if let Err(e) = send_tool_call("system_power".into(), args, None, ConfirmOrigin::Power, &tx) {
            let _ = tx.send(AiEvent::ToolDone {
                ok: false,
                output: format!("电源请求未能发出：{e}"),
                origin: ConfirmOrigin::Power,
            });
        }
    });
}

/// 控制中心（P4）的点击处理。返回 `true` = 这次点击已被浮层消费。
///
/// 抽成函数的原因：主循环那段 `if/else` 链已经很长，插进去会让缩进与所有权更难读；
/// 而且这段逻辑能单独测（见 `control_center_tests`）。
///
/// 三条规则：① 点状态簇 → 开关面板；② 面板内的命中项 → 执行真实动作并消费点击；
/// ③ 点面板以外 → 关闭；**点面板内空白只消费、不关闭**（否则误触会让人烦）。
///
/// 调用点在 Linux 的 fbdev 循环里（Windows 预览尚未接控制中心），故非 Linux 目标允许未使用；
/// 逻辑本身由 `control_center_tests` 覆盖（Windows 上也会跑）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn control_center_click(
    renderer: &mut draw::Renderer,
    desktop: &mut Desktop,
    ime: &mut ime::Ime,
    mx: f32,
    my: f32,
    pressed: bool,
    intent: &mut Option<UiIntent>,
) -> bool {
    use draw::ControlHit;
    if !pressed {
        return false;
    }
    if renderer.status_cluster.contains(mx, my) {
        renderer.control_open = !renderer.control_open;
        return true;
    }
    if !renderer.control_open {
        return false;
    }
    if let Some((rect, hit)) = renderer
        .control_hits
        .iter()
        .find(|(r, _)| r.contains(mx, my))
        .map(|(r, h)| (*r, *h))
    {
        match hit {
            ControlHit::ToggleIme => ime.toggle(),
            ControlHit::ToggleClock24h => {
                renderer.settings.clock_24h = !renderer.settings.clock_24h;
                if let Err(e) = renderer.settings.save(settings::SETTINGS_PATH) {
                    // 与设置中心同一处理：写不进去要让用户知道，不静默失败
                    eprintln!("aether-compositor: 设置未能写入磁盘: {e}");
                }
            }
            ControlHit::ToggleDark => {
                renderer.settings.dark_mode = !renderer.settings.dark_mode;
                // 先取值，避免同时可变借用 renderer
                let dark = renderer.settings.dark_mode;
                let hc = renderer.settings.high_contrast;
                apply_theme(renderer, dark, hc);
                if let Err(e) = renderer.settings.save(settings::SETTINGS_PATH) {
                    eprintln!("aether-compositor: 设置未能写入磁盘: {e}");
                }
            }
            ControlHit::OpenSettings => {
                let _ = open_or_focus_builtin(desktop, 4);
            }
            ControlHit::OpenTerminal => {
                let _ = open_or_focus_builtin(desktop, 1);
            }
            ControlHit::Notifications => {
                // 通知历史在 renderer 上、桌面在 desktop 上：两个不相交的可变借用
                let tz = renderer.settings.tz_offset_min;
                let _ = open_notifications(desktop, &mut renderer.notifs, tz);
            }
            // §5.4 虚拟桌面的增删同属"判定与执行分开"：这里只登记意图
            //（执行要碰 `spaces` 与窗口数组，那些住在事件循环里）。
            ControlHit::AddSpace => {
                *intent = Some(UiIntent::AddSpace);
            }
            ControlHit::RemoveSpace => {
                *intent = Some(UiIntent::RemoveSpace);
            }
            // 电源三个入口**只判定意图**，执行交给主循环（理由见 UiIntent 的说明）：
            // 单测里点一下"关机"绝不该真的去发 IPC 或退出进程。
            ControlHit::PowerOff => {
                *intent = Some(UiIntent::Power(aether_ipc::PowerAction::PowerOff));
            }
            ControlHit::Reboot => {
                *intent = Some(UiIntent::Power(aether_ipc::PowerAction::Reboot));
            }
            ControlHit::Logout => {
                *intent = Some(UiIntent::Logout);
            }
            // 音量轨道：**点击位置**决定音量（0..=100）。
            // 用比例而不是"每次 ±5"：点击是绝对定位操作，用户点哪儿就该是哪儿。
            ControlHit::VolumeTrack => {
                let pct = ((mx - rect.x as f32) / rect.w as f32 * 100.0).round();
                *intent = Some(UiIntent::SetVolume(audio::clamp_volume(pct as i32)));
            }
        }
        return true;
    }
    if renderer.control_panel.contains(mx, my) {
        return true; // 面板内空白
    }
    renderer.control_open = false;
    true
}

/// 一次按住-松开是否算真正的拖拽手势。
///
/// 只看“拖拽状态存在过”会把**原地点击标题栏**也当成拖拽，导致松手时不产生
/// `click_pending`：真机上窗口三键/标题栏上的点击会全部失灵（预览路径不走这条）。
/// 必须同时满足“存在拖拽”且“指针确实移动超过阈值”。
// 生产调用点在 fbdev_app（Linux 专用）；Windows 预览只有单测会调用它。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn drag_counts_as_gesture(had_drag: bool, drag_moved: bool) -> bool {
    had_drag && drag_moved
}

/// 执行菜单项；返回 (toast, reply-bubble) 反馈。
///
/// 菜单里的“新建窗口/关闭窗口”与红绿灯、Ctrl+W 走**同一条**可撤销路径：
/// 菜单关窗曾经直接丢掉整个 `Win`（终端会话一并释放），而红绿灯/Ctrl+W 会把
/// 它放进“最近关闭”托盘；同一个“关闭窗口”换个入口就变成不可撤销且杀进程，
/// 属于用户可见的语义分裂。现在统一记录撤销步，窗口由托盘保留。
pub(crate) fn run_menu_item(desktop: &mut Desktop, undo: &mut UndoStack, menu: usize, item: usize) -> (Option<ToastMsg>, Option<String>) {
    match (menu, item) {
        (0, 0) => {
            let before = desktop.wins.len();
            let msg = open_app(desktop, 0);
            if msg.is_none() && desktop.wins.len() > before {
                let idx = desktop.wins.len() - 1;
                let id = desktop.wins[idx].id;
                let title = desktop.wins[idx].title.clone();
                undo.push(UndoStep::OpenedWindow { idx, id, title });
            }
            (msg.or(Some(toast_msg("已新建窗口", "New window created"))), None)
        }
        (0, 1) => {
            // 与 Ctrl+W/红绿灯一致：关掉当前活动窗口（含最后一个），并保留活会话。
            let idx = desktop.active;
            match close_window(desktop, idx) {
                Some((at, message, win)) => {
                    let title = win.title.clone();
                    let id = win.id;
                    let _ = undo.keep_closed(win);
                    undo.push(UndoStep::ClosedWindow { at, id, title });
                    (Some(message), None)
                }
                None => (None, None),
            }
        }
        (0, 2) => (Some(toast_msg("预览版请用 Esc 退出", "Preview build: press Esc to quit")), None),
        (1, _) => (Some(toast_msg("编辑操作将在应用内生效（M2）", "Editing takes effect in-app (M2)")), None),
        (2, 0) => (
            if record_layout_change(undo, desktop, Layout::TwoCol) {
                set_layout(desktop, Layout::TwoCol)
            } else {
                None
            },
            None,
        ),
        (2, 1) => (
            if record_layout_change(undo, desktop, Layout::ThreeCol) {
                set_layout(desktop, Layout::ThreeCol)
            } else {
                None
            },
            None,
        ),
        (2, 2) => (
            if record_layout_change(undo, desktop, Layout::Monocle) {
                set_layout(desktop, Layout::Monocle)
            } else {
                None
            },
            None,
        ),
        (2, 3) => (
            if record_layout_change(undo, desktop, Layout::Float) {
                set_layout(desktop, Layout::Float)
            } else {
                None
            },
            None,
        ),
        (3, 0) => (None, Some("AetherOS 0.1.0 预览版 · Linux 内核 + 全自研用户态 + AI 中枢".into())),
        _ => (None, None),
    }
}
