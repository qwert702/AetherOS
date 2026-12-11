//! 锁屏、DNS 输入与 Ctrl 快捷键（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 锁屏期间的按键处理：**只认解锁需要的键**，其余一律丢弃。
///
/// 放在 Linux 门后：唯一调用点在 fbdev 事件循环里（与锁屏本身同一条路径）。
#[cfg(target_os = "linux")]
pub(crate) fn handle_lock_key(lock: &mut crate::lock::LockScreen, ev: &input::UiEvent) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match ev {
        input::UiEvent::Char(c) => lock.insert(*c),
        input::UiEvent::Backspace => lock.backspace(),
        input::UiEvent::Enter => {
            lock.submit(crate::lock::LOCK_USER, now);
        }
        // Esc 只清空输入、**不解锁**（有人把 Esc 当"取消锁定"，那等于没锁）
        input::UiEvent::Escape => lock.clear(),
        _ => {}
    }
}

/// DNS 输入框的键盘处理。返回 `true` = **已消费**该事件（调用方应跳过其余处理）。
///
/// **只在 Linux 下编译**：唯一调用点在 fbdev 的事件循环里（那是真机路径）。
/// 预览模式（minifb）用的是**另一套输入路径**（直接轮询按键，不走 `UiEvent`），
/// 本轮没有接 —— 也就是说**预览里能看见输入框、但打不进字**。
/// 这一点是缺的，不是"已经能用"；接手的人不要被画出来的框骗到。
///
/// 设计要点：
/// * 回车时**先本地校验**（用共享的纯函数校验器）：不合法的输入**根本不发 IPC** ——
///   没必要为一次注定被拒的请求去连服务端，用户也能立刻看到原因；
/// * 校验通过才发 IPC，并先显示"正在保存…"（写入是异步的，不能假装已经成功）；
/// * 只消费键盘事件，其它一律返回 `false` 交回主循环。
#[cfg(target_os = "linux")]
pub(crate) fn handle_dns_key(
    f: &mut crate::settings::DnsField,
    ev: &input::UiEvent,
    tx: &mpsc::Sender<AiEvent>,
) -> bool {
    match ev {
        input::UiEvent::Char(c) => {
            f.insert(*c);
            true
        }
        input::UiEvent::Backspace => {
            f.backspace();
            true
        }
        input::UiEvent::Enter => {
            match f.validate() {
                Ok(list) => {
                    let v = list
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    crate::app_service::set_dns(tx.clone(), v);
                    // 不写"已保存"：这时只是发出去了，结果由 DnsSaved 事件回来
                    f.feedback = Some("正在保存…".to_string());
                }
                Err(why) => {
                    // 校验不过：本地报错，不发 IPC（也**不退出编辑态**，用户接着改）
                    f.feedback = Some(why);
                }
            }
            true
        }
        input::UiEvent::Escape => {
            f.cancel();
            true
        }
        _ => false,
    }
}

/// Ctrl 组合键动作。
///
/// 规则：`Ctrl+W` 关窗；`Ctrl+Shift+C/V` 复制粘贴。**带 Shift 的才做剪贴板** ——
/// 终端里 `Ctrl+C` 必须留给 shell（中断命令），不区分 shift 就会两件事抢一个键。
/// `Ctrl+键` 的分类。**纯数据**，由 [`ctrl_intent`] 产出。
///
/// 存在的理由（批次 AR-1）："哪个键会关窗"这件事原本在**两处**各写了一遍 ——
/// `apply_ctrl` 里一处、事件循环判断"要不要清拖拽状态"时又手抄了一处。
/// 两处现在一致，但哪天有人只改一处，就会出现
/// **窗口数组变了而拖拽状态还指着旧下标**（批次 P2-3 那次越界的成因）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlIntent {
    /// `Ctrl+Shift+C`：复制（终端里的复制是另一条路，见 `feed_terminal`）
    Copy,
    /// `Ctrl+Shift+V`：粘贴（换行会被压成空格）
    Paste,
    /// `Ctrl+W`：关闭当前窗口 —— **唯一会改动窗口数组的那个**，
    /// 所以调用方必须据此清掉拖拽与吸附预览
    CloseWindow,
    /// `Ctrl+A`：全选文件列表里的条目（2026-12-11 §5.12 多选）。
    /// 只在活动窗口是文件管理器时执行 —— 别处按 Ctrl+A 不该悄悄选中一堆文件。
    SelectAll,
    /// 其余：不做任何事
    Unhandled,
}

/// 判断一个 `Ctrl+键` 想做什么。**判断与执行分开**（同 [`super_intent`] 的理由）。
///
/// 注意这里是**唯一**定义"哪个键做什么"的地方：`apply_ctrl` 按它匹配，
/// 事件循环也用它判断"要不要清拖拽状态"。
pub fn ctrl_intent(c: char, shift: bool) -> CtrlIntent {
    match (c, shift) {
        ('c', true) => CtrlIntent::Copy,
        ('v', true) => CtrlIntent::Paste,
        ('w', false) => CtrlIntent::CloseWindow,
        ('a', false) => CtrlIntent::SelectAll,
        _ => CtrlIntent::Unhandled,
    }
}

/// `apply_ctrl` 的结果。
///
/// 为什么不是一个 `Option<String>`：关窗要额外交出**被关掉的窗口**
///（撤销时要放回来），所以"关窗"必须与"只说了一句话"区分开。
pub(crate) enum CtrlOutcome {
    /// 什么也没做
    Nothing,
    /// 做了一件事，只是一句提示
    Message(ToastMsg),
    /// **关掉了一个窗口** —— 调用方要把 `win` 收进"最近关闭"托盘
    Closed {
        at: usize,
        message: ToastMsg,
        win: Box<draw::Win>,
    },
}

pub(crate) fn apply_ctrl(desktop: &mut Desktop, c: char, shift: bool) -> CtrlOutcome {
    match ctrl_intent(c, shift) {
        // 按 `ctrl_intent` 匹配：**"哪个键做什么"只在这里定义一次**
        // 全选需要条目数（`desktop.entries.len()`），由事件循环直接处理：
        // 这个函数拿不到"当前是哪个列表"，硬塞进去只会让它多一个用不上的分支。
        CtrlIntent::SelectAll => CtrlOutcome::Nothing,
        CtrlIntent::Copy => clipboard_copy(desktop)
            .map(CtrlOutcome::Message)
            .unwrap_or(CtrlOutcome::Nothing),
        CtrlIntent::Paste => clipboard_paste(desktop)
            .map(|t| {
            // 粘贴到单行输入框：换行折成空格，避免出现看不见的换行
            let one_line: String = t.replace(['\r', '\n'], " ");
            let n = one_line.chars().count();
            desktop.clipboard = one_line;
                CtrlOutcome::Message(toast_msg_1("已粘贴 {} 个字符", "Pasted {} characters", n))
            })
            .unwrap_or(CtrlOutcome::Nothing),
        // **唯一**调用 `close_window` 的地方（有源码探针守着）——
        // 调用方据此清拖拽状态，见 `CtrlIntent::CloseWindow` 的说明
        CtrlIntent::CloseWindow => match close_window(desktop, desktop.active) {
            Some((at, message, win)) => CtrlOutcome::Closed {
                at,
                message,
                win: Box::new(win),
            },
            None => CtrlOutcome::Nothing,
        },
        CtrlIntent::Unhandled => CtrlOutcome::Nothing,
    }
}
