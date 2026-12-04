//! Wayland 合成器同步（从 `app_main.rs` 拆出，2026-12-02；2026-12-04 改为多连接）。
//!
//! 只做搬运，不改逻辑。

use super::*;
use wayland::session::Session;

/// 把 Wayland 会话里已 map 的 surface 同步成桌面窗口（3.1 spike W4；A2 接线后是生产路径）。
///
/// **身份是 `(连接号, surface 对象 id)`**：对象 id 只在一条连接内唯一 ——
/// 两个客户端的 surface 都从 1 开始编号，只用 id 会让后开的窗口把先开的顶掉。
///
/// 参数是**所有连接**的切片（不是一个会话）：retain 的语义是"这些连接里还有谁 map 着"，
/// 只传一个会话会把别的客户端的窗口全删掉。这正是接线时踩到的第一个问题。
// 唯一的生产调用点在 `fbdev_app` 的主循环里，那个文件只在 Linux 编译 ——
// 开发机（Windows）上它只被测试调用，于是会报"从未使用"。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn sync_wayland(desktop: &mut Desktop, sessions: &[(u32, Session)]) {
    // 1. 移除已 destroy / unmap / 断开的窗口
    desktop.wins.retain(|w| match &w.wayland {
        Some(ws) => sessions
            .iter()
            .any(|(c, s)| *c == ws.conn && s.mapped.contains(&ws.surface_id)),
        None => true,
    });
    // 2. 新 map 的 → 建窗口
    for (conn, session) in sessions {
        for sid in &session.mapped {
            let already = desktop.wins.iter().any(|w| {
                w.wayland
                    .as_ref()
                    .map(|x| x.conn == *conn && x.surface_id == *sid)
                    == Some(true)
            });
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
                    conn: *conn,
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
    }
    // 3. 更新已有窗口（标题 / 像素 / 尺寸），不动位置
    for w in desktop.wins.iter_mut() {
        let Some(ws) = &mut w.wayland else { continue };
        let Some(session) = sessions.iter().find(|(c, _)| *c == ws.conn).map(|(_, s)| s) else {
            continue;
        };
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
