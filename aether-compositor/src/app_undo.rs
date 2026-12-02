//! 撤销栈与布局快照（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 撤销栈上限。**有界**是硬要求：无界栈会随运行时长无限增长，
/// 而"撤销到很久以前"本来也没意义（那是快照/回滚 §5.6 的事）。
pub(crate) const UNDO_CAP: usize = 20;

/// 改布局前，一扇窗口的几何与状态快照。
///
/// `target` 也在内：布局切换会 `target=None`，但撤销时若窗口正处在缓动中，
/// 恢复目标矩形才能让动画从原处继续，而不是突然停在半路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LayoutSnapshot {
    pub id: u64,
    pub rect: draw::Rect,
    pub target: Option<draw::Rect>,
    pub floating: bool,
    pub restore: Option<draw::Rect>,
    pub restore_floating: bool,
}

/// 一步可撤销的 AI 动作（§5.1）。
///
/// **不存窗口**：`Win.term` 是活的 PTY 会话（`term::Terminal`），本质不可克隆 ——
/// 所以"撤销关窗"不能靠存整份窗口实现。宁可**如实说撤不了**，也不做假撤销。
pub(crate) enum UndoStep {
    /// 布局被改：记上一份布局 + 每个窗口原来的几何与状态（按稳定 id 记，
    /// 撤销前窗口可能已被抬前/关掉重排；按下标还原会把状态贴到错误的窗口上）。
    ///
    /// **不能只记 `floating`**：从 Float 切到平铺再撤销时，窗口已经被平铺
    /// 挪到网格位置；只有浮动标志回来、矩形不回来，看起来就是“撤了一半”。
    /// 同样，正向 `set_layout` 会清掉最大化前的 `restore`，撤销必须把它带回来，
    /// 否则绿灯下一次会把用户窗口“恢复”成一个撤销前并不存在的旧尺寸。
    Layout { prev: Layout, wins: Vec<LayoutSnapshot> },
    /// 打开了窗口：记稳定 id（撤销 = 关掉它）。
    /// 下标仍保留作诊断/兼容，但**撤销只认 id**——文件窗口进入目录后标题会变，
    /// 下标也会被抬前/关窗重排；按标题或下标都可能关错窗口。
    #[allow(dead_code)] // idx / title 按上面的理由保留，生产路径只读 id
    OpenedWindow { idx: usize, id: u64, title: String },
    /// 关掉了窗口。**可以撤销** —— 窗口（连同它的活会话）被移进了"最近关闭"托盘，
    /// 撤销就是把它放回原位。`id` 是稳定身份，托盘里同名窗口不会串。
    ClosedWindow { at: usize, id: u64, title: String },
}

/// 「最近关闭」托盘的容量。
///
/// 为什么是 3：托盘里的窗口**还活着**（PTY 进程继续跑、继续占内存）。
/// 它能撤销，代价就是这些资源不释放 —— 所以必须小。
/// 满了丢**最旧**的（那时它那一步撤销会因为标题对不上而如实报"无法撤销"）。
pub(crate) const CLOSED_CAP: usize = 3;

/// 往有界托盘里放一个窗口，返回被挤出去的那个（没有就是 `None`）。
///
/// 抽成纯函数是为了**能测**：容量为 0、恰好满、超出一个，
/// 这三种情形用 `u32` 就能验，不必构造真窗口。
pub(crate) fn tray_push<T>(tray: &mut Vec<T>, item: T, cap: usize) -> Option<T> {
    if cap == 0 {
        return Some(item); // 容量为 0 = 不保留
    }
    let evicted = if tray.len() >= cap {
        Some(tray.remove(0))
    } else {
        None
    };
    tray.push(item);
    evicted
}

/// 撤销栈（有界，新的在后）。
pub(crate) struct UndoStack {
    /// 每一步都记录**发生在哪个虚拟桌面**。撤销是全局 Ctrl+Z，而窗口
    /// 属于各自的桌面；没有这层归属，在桌面 2 按 Ctrl+Z 会把桌面 1 关掉的
    /// 窗口塞进桌面 2，或者把桌面 2 的布局改成桌面 1 的旧布局。
    steps: std::collections::VecDeque<UndoEntry>,
    /// 「最近关闭」托盘（§5.1）：关窗时窗口被移到这里**而不是释放**，
    /// 所以撤销能把**同一个窗口连同活会话**放回来。
    ///
    /// 放在 `UndoStack` 而不是 `Desktop`：两条关窗路径（用户的 `Ctrl+W` 与
    /// AI 的 `close_active` 工具）都拿得到 `UndoStack`，而它们**都必须**把窗口
    /// 交到这里 —— 否则会出现"能撤销却没有窗口可放回"的不一致。
    pub(crate) closed: Vec<draw::Win>,
    /// 当前桌面号；事件循环在每次切换/删除桌面后同步。
    /// 压栈时用它给 `UndoEntry` 盖归属章，撤销时用它拒绝跨桌面执行。
    pub(crate) current_space: usize,
}

pub(crate) struct UndoEntry {
    space: usize,
    step: UndoStep,
}

impl UndoStack {
    pub(crate) fn new() -> Self {
        Self {
            steps: std::collections::VecDeque::new(),
            closed: Vec::new(),
            current_space: 0,
        }
    }
    /// 收下一个刚关掉的窗口（超出容量时丢最旧的，返回被丢的那个）。
    pub(crate) fn keep_closed(&mut self, win: draw::Win) -> Option<draw::Win> {
        tray_push(&mut self.closed, win, CLOSED_CAP)
    }
    pub(crate) fn push(&mut self, step: UndoStep) {
        if self.steps.len() >= UNDO_CAP {
            self.steps.pop_front(); // 栈满后"最近 20 步"仍可撤销
        }
        self.steps.push_back(UndoEntry { space: self.current_space, step });
    }
    #[allow(dead_code)] // 仅单测按步数逐条弹出用；生产走 undo 的按 id 分支
    pub(crate) fn pop(&mut self) -> Option<UndoStep> {
        self.steps.pop_back().map(|e| e.step)
    }
    fn pop_entry(&mut self) -> Option<(usize, UndoStep)> {
        self.steps.pop_back().map(|e| (e.space, e.step))
    }
    /// 栈深度（**仅测试与诊断**）。生产路径不需要它 —— 撤销只管"能不能弹出"。
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.steps.len()
    }
}

/// 执行一次撤销。返回给用户的说明；`None` = 没有可撤销的动作。
pub(crate) fn undo_last(desktop: &mut Desktop, stack: &mut UndoStack) -> Option<ToastMsg> {
    let (space, step) = stack.pop_entry()?;
    if space != stack.current_space {
        // 不能把另一个桌面的窗口/布局搬进当前桌面。把这一步**原样放回栈顶**，
        // 用户切回原桌面后仍能撤销；不要静默跳过，否则会去撤更早的无关动作。
        stack.steps.push_back(UndoEntry { space, step });
        return Some(toast_msg(
            "这一步属于另一个桌面，先切回那个桌面再撤销",
            "This step belongs to another desktop; switch back to undo it",
        ));
    }
    match step {
        UndoStep::Layout { prev, wins } => {
            desktop.layout = prev;
            for snap in wins.iter() {
                if let Some(w) = desktop.wins.iter_mut().find(|w| w.id == snap.id) {
                    w.rect = snap.rect;
                    w.target = snap.target;
                    w.floating = snap.floating;
                    w.restore = snap.restore;
                    w.restore_floating = snap.restore_floating;
                }
            }
            // 撤销后重新平铺：否则窗口还停在"改布局之后"的位置上，看起来没撤干净。
            // 浮动窗口与最小化窗口会被 `snap_now` 跳过，保留上面刚还原的矩形。
            snap_now(desktop, prev);
            Some(ToastMsg::new(format!("已撤销：布局回到 {}", prev.label_in(crate::i18n::Lang::Zh)), format!("Undone: layout back to {}", prev.label_in(crate::i18n::Lang::En))))
        }
        UndoStep::OpenedWindow { id, .. } => {
            // **只认稳定 id**：标题会被目录/语言改掉，下标会被抬前/关窗重排；
            // 两者都不能作为“关掉哪个窗口”的依据。id 找不到就如实说没了，
            // 绝不退回同名窗口——那可能关掉用户后来打开的另一个文件窗口。
            let pos = desktop.wins.iter().rposition(|w| w.id == id);
            if let Some(pos) = pos {
                close_window(desktop, pos);
                Some(toast_msg("已撤销：关掉刚打开的窗口", "Undone: closed the window that was just opened"))
            } else {
                Some(toast_msg("已撤销：那个窗口已经不在了", "Undone: that window is no longer there"))
            }
        }
        UndoStep::ClosedWindow { at, id, title } => {
            // 同样只认稳定 id：托盘里可能同时有多个同标题窗口
            //（两个文件管理器、两个终端）。找不到就是已被更晚的关闭顶掉。
            let pos = stack.closed.iter().rposition(|w| w.id == id);
            let Some(pos) = pos else {
                return Some(toast_msg(
                    "这一步无法撤销：该窗口已被更晚的关闭顶掉",
                    "Cannot undo: that window was pushed out by a later close",
                ));
            };
            let w = stack.closed.remove(pos);
            if desktop.wins.len() >= 8 {
                // 关掉之后又开满 8 个窗口：撤销不能把窗口数顶到 9。
                // **这一步不能丢**：窗口已经放回托盘，撤销步也要一起放回栈顶，
                // 否则用户关掉一扇窗腾位置后，再按 Ctrl+Z 会跳过这次关闭去撤销更早的动作。
                stack.closed.push(w);
                stack.push(UndoStep::ClosedWindow { at, id, title });
                return Some(toast_msg(
                    "窗口数量已达上限（8），无法撤销这次关闭",
                    "Window limit reached (8); cannot undo this close",
                ));
            }
            let at = at.min(desktop.wins.len());
            desktop.wins.insert(at, w);
            // 插在中间会让原来的活动窗口下标失效 —— 与关窗同一处理；
            // 同时把恢复的窗口抬到最前，保证焦点窗口就是可见的最上层窗口。
            // 如果它关之前是最小化状态，也一并恢复出来，否则“撤销”只复活了一扇屏外窗。
            restore_if_minimized(desktop, at);
            activate_window(desktop, at);
            snap_now(desktop, desktop.layout);
            Some(ToastMsg::new(format!("已撤销：重新打开「{title}」（会话仍在）"), format!("Undone: reopened \"{title}\" (session intact)")))
        }
    }
}

/// 记录一次布局切换的逆操作；**目标布局与当前相同就不记**。
///
/// 所有布局入口（AI 的 `layout_set`、菜单、Alt+1..4）都必须走同一份：
/// 以前 AI 会为“切到当前布局”压一个空撤销步，而菜单/键盘又完全不记 ——
/// 同样是改布局，Ctrl+Z 能不能撤取决于用户从哪个入口点的。
pub(crate) fn record_layout_change(undo: &mut UndoStack, desktop: &Desktop, lay: Layout) -> bool {
    if lay == desktop.layout {
        return false;
    }
    undo.push(UndoStep::Layout {
        prev: desktop.layout,
        wins: desktop
            .wins
            .iter()
            .map(|w| LayoutSnapshot {
                id: w.id,
                rect: w.rect,
                target: w.target,
                floating: w.floating,
                restore: w.restore,
                restore_floating: w.restore_floating,
            })
            .collect(),
    });
    true
}
