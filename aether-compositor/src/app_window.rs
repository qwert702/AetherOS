//! 窗口命中测试与拖拽缩放（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 可拖拽的窗口边缘。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Edge {
    Left,
    Right,
    Bottom,
    BottomLeft,
    BottomRight,
}

/// 鼠标落在哪条边上（纯函数，便于单测）。
///
/// 只有左/右/下/两角：上边是标题栏，它的语义是"拖动窗口"，
/// 抢过来当缩放区会让用户没法拖窗口。
pub(crate) fn edge_at(win: &Win, mx: f32, my: f32) -> Option<Edge> {
    const T: f32 = 6.0; // 抓取厚度：太薄点不中，太厚会挡住内容
    let (l, r, b) = (
        win.rect.x as f32,
        win.rect.x as f32 + win.rect.w as f32,
        win.rect.y as f32 + win.rect.h as f32,
    );
    let inside_y = my >= win.rect.y as f32 - T && my <= b + T;
    let inside_x = mx >= l - T && mx <= r + T;
    if !inside_x || !inside_y {
        return None;
    }
    let near_left = (mx - l).abs() <= T;
    let near_right = (mx - r).abs() <= T;
    let near_bottom = (my - b).abs() <= T;
    match (near_left, near_right, near_bottom) {
        (true, _, true) => Some(Edge::BottomLeft),
        (_, true, true) => Some(Edge::BottomRight),
        (true, _, _) => Some(Edge::Left),
        (_, true, _) => Some(Edge::Right),
        (_, _, true) => Some(Edge::Bottom),
        _ => None,
    }
}

/// 最上层那条边（后画的窗口在上层，命中优先）。
pub(crate) fn topmost_edge(desktop: &Desktop, mx: f32, my: f32) -> Option<(usize, Edge)> {
    for i in (0..desktop.wins.len()).rev() {
        // 被更高层窗口盖住的窗口不能从下面“伸手”改尺寸：点在活动窗口内部，
        // 即使正好落在一个后台窗口的边带里，也应该由活动窗口处理。
        if desktop.wins[i + 1..].iter().any(|w| w.rect.contains(mx, my)) {
            continue;
        }
        let win = &desktop.wins[i];
        if win.rect.w <= 0 {
            continue;
        }
        if let Some(e) = edge_at(win, mx, my) {
            return Some((i, e));
        }
    }
    None
}

/// 指针下最上层的窗口（后画的在上层）。窗口三键的命中要用它校验归属——
/// 否则后台窗口的红黄绿若正好在指针下，会穿过上层窗口被点到。
pub(crate) fn topmost_window_at(desktop: &Desktop, mx: f32, my: f32) -> Option<usize> {
    desktop
        .wins
        .iter()
        .enumerate()
        .rev()
        .find(|(_, w)| w.rect.contains(mx, my))
        .map(|(i, _)| i)
}

/// 边缘缩放是否已经越过“真的在拖”的阈值。
///
/// `begin_resize` 只负责把窗口抬到最前并返回原始矩形，它本身**不改**布局归属。
/// 但事件循环在按住期间每帧都会走到 `apply_resize`：没有这道门，用户只是
/// 在边缘点一下（按下后原地松手），也会被判成一次拖动 —— 窗口脱离平铺、
/// 最大化恢复矩形被清掉，下次绿灯就恢复到一个已经不存在的位置。
pub(crate) const RESIZE_DRAG_THRESHOLD: f32 = 4.0;

pub(crate) fn resize_should_apply(origin: (f32, f32), now: (f32, f32)) -> bool {
    (now.0 - origin.0).abs() + (now.1 - origin.1).abs() > RESIZE_DRAG_THRESHOLD
}

/// 按鼠标位置改窗口矩形。以**按下时的原始矩形**为基准计算，
/// 否则每次移动都在上一次结果上叠加，会产生累积漂移。
///
/// 语义是"被拖的那条边跟着鼠标走"，而不是"在旧尺寸上加减"：
/// 直接由鼠标坐标算出新尺寸/位置，重复应用同一坐标结果恒等。
pub(crate) fn apply_resize(win: &mut Win, edge: Edge, orig: draw::Rect, mx: f32, my: f32) {
    // 只有真的拖动边缘（MouseMove 调用到这里）才脱离平铺；单纯点一下边缘不改变布局归属。
    win.floating = true;
    win.target = None;
    // 已经最大化过的窗口一旦被手动改尺寸，就不再是“最大化态”。
    // 否则绿灯下一次会把用户刚调好的尺寸“恢复”成最大化之前的旧矩形。
    win.restore = None;
    win.restore_floating = false;
    win.minimized_rect = None;
    const MIN_W: i32 = 320;
    const MIN_H: i32 = 200;
    let mx = mx.round() as i32;
    let my = my.round() as i32;
    let right = orig.x + orig.w;
    match edge {
        Edge::Right => win.rect.w = (mx - orig.x).max(MIN_W),
        Edge::Bottom => win.rect.h = (my - orig.y).max(MIN_H),
        Edge::Left => {
            // 右边固定：新宽度与原右边一起决定新的 x
            let w = (right - mx).max(MIN_W);
            win.rect.x = right - w;
            win.rect.w = w;
        }
        Edge::BottomRight => {
            win.rect.w = (mx - orig.x).max(MIN_W);
            win.rect.h = (my - orig.y).max(MIN_H);
        }
        Edge::BottomLeft => {
            let w = (right - mx).max(MIN_W);
            win.rect.x = right - w;
            win.rect.w = w;
            win.rect.h = (my - orig.y).max(MIN_H);
        }
    }
    win.rect.w = win.rect.w.max(MIN_W);
    win.rect.h = win.rect.h.max(MIN_H);
    win.rect.y = win.rect.y.max(crate::layout::TOP_BAR);
}

/// 开始缩放：脱离平铺并清掉动画目标（否则下一帧被布局改回去）。
pub(crate) fn begin_resize(desktop: &mut Desktop, idx: usize, edge: Edge) -> Option<(usize, Edge, draw::Rect)> {
    // 缩放对象必须同时被抬到最前：只改 active 不改层序，会让一个被别的窗口
    // 盖住的窗口变成活动窗口（键盘焦点在幕后，后续点击判断也会失配）。
    if idx >= desktop.wins.len() {
        return None;
    }
    let win = desktop.wins.remove(idx);
    let orig = win.rect;
    desktop.wins.push(win);
    let idx = desktop.wins.len() - 1;
    desktop.active = idx;
    Some((idx, edge, orig))
}
