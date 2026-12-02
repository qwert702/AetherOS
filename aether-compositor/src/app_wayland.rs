//! Wayland 合成器同步（从 `app_main.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 把 Wayland 会话里已 map 的 surface 同步成桌面窗口（3.1 spike W4）。
///
/// **以 surface 的对象 id 为身份**（`WaylandSurface.surface_id`）：
/// - 新 map 的 surface → 新窗口（置为活动）
/// - 已 destroy / unmap 的 surface → 窗口移除
/// - 已有窗口 → 只更新标题与像素（客户端每帧 commit，不能每帧重建窗口 ——
///   那会把用户摆好的窗口位置全部冲掉）
///
/// 每个 commit 都调一次（渲染主循环里），所以这里必须是**幂等**的：
/// 同一个 session 状态同步两遍，结果必须一样。
#[allow(dead_code)] // Wayland spike 尚未接生产路径；目前只有身份同步测试调用它。
pub fn sync_wayland(desktop: &mut Desktop, session: &wayland::session::Session) {
    // 1. 移除不再 map 的 Wayland 窗口
    desktop.wins.retain(|w| match &w.wayland {
        Some(ws) => session.mapped.contains(&ws.surface_id),
        None => true,
    });
    // 2. 新 map 的 → 建窗口
    for sid in &session.mapped {
        let already = desktop
            .wins
            .iter()
            .any(|w| w.wayland.as_ref().map(|x| x.surface_id) == Some(*sid));
        if already {
            continue;
        }
        let Some(st) = session.surfaces.get(sid) else { continue };
        let Some(role) = &st.role else { continue };
        let Some(pixels) = &st.pixels else { continue };
        // 尺寸来自 buffer（客户端自己决定的大小）
        let (bw, bh) = st
            .attached_buffer
            .and_then(|bid| session.buffers.get(&bid))
            .map(|i| (i.width as u32, i.height as u32))
            .unwrap_or((1, 1));
        let win = Win {
            id: new_win_id(),
            rect: Rect {
                x: 120,
                y: 120,
                w: bw as i32 + 2,
                h: bh as i32 + metric::TITLE_H + 2,
            },
            target: None,
            title: if role.title.is_empty() {
                role.app_id.clone()
            } else {
                role.title.clone()
            },
            kind: draw::WinKind::Wayland,
            app: None,
            floating: true,
            restore: None,
            restore_floating: false,
            minimized_rect: None,
            preview: None,
            term: None,
            wayland: Some(draw::WaylandSurface {
                surface_id: *sid,
                app_id: role.app_id.clone(),
                width: bw,
                height: bh,
                pixels: pixels.clone(),
            }),
        };
        desktop.wins.push(win);
        desktop.active = desktop.wins.len() - 1;
    }
    // 3. 更新已有窗口（标题 / 像素 / 尺寸），不动位置
    for w in desktop.wins.iter_mut() {
        let Some(ws) = &mut w.wayland else { continue };
        let Some(st) = session.surfaces.get(&ws.surface_id) else { continue };
        if let Some(role) = &st.role {
            if !role.title.is_empty() {
                w.title = role.title.clone();
            }
        }
        if let (Some(bid), Some(pixels)) = (st.attached_buffer, &st.pixels) {
            if let Some(info) = session.buffers.get(&bid) {
                ws.width = info.width as u32;
                ws.height = info.height as u32;
                ws.pixels = pixels.clone();
            }
        }
    }
}
