//! Wayland 合成器同步（从 `app_main.rs` 拆出，2026-12-02；2026-12-04 改为多连接）。
//!
//! 只做搬运，不改逻辑。

use super::*;
use wayland::session::Session;

/// 窗口内容区（扣掉 1px 边框与标题栏）。
///
/// 与 `draw::content::window` 里的 `content` 用同一套算式 —— 指针坐标换算
/// 必须与绘制对齐，否则点到的位置和看到的位置差 1px 或差一条标题栏。
// 只被 Linux 的 `sync_wayland_pointer` 用（指针转发是 Linux-only 路径）
#[cfg(target_os = "linux")]
fn content_rect(r: draw::Rect) -> draw::Rect {
    draw::Rect {
        x: r.x + 1,
        y: r.y + draw::theme::metric::TITLE_H + 1,
        w: (r.w - 2).max(1),
        h: (r.h - draw::theme::metric::TITLE_H - 2).max(1),
    }
}

/// 指针位置 → 传给哪个 Wayland 客户端（A2 后续，2026-12-04）。
///
/// **只做转发**，不改合成器自己的命中逻辑：Wayland 窗口的标题栏仍归合成器
/// （拖动、三键），只有内容区归客户端。这条界必须划清 —— 把标题栏也转发过去，
/// 用户就没法拖窗口了（而客户端还以为自己收到的是内容区坐标）。
///
/// 每帧调用一次即可（60fps 的 motion 采样已经比人手细）。`prev` 是"上一次
/// enter 的那个 surface"，`down_prev` 用来把按键变成边沿事件（按住不重复发）。
#[cfg(target_os = "linux")]
pub fn sync_wayland_pointer(
    srv: &crate::wayland::server::WaylandServer,
    desktop: &Desktop,
    mouse: (f32, f32),
    prev: &mut Option<(u32, u32)>,
    down: bool,
    down_prev: &mut bool,
    kbd: &mut Option<(u32, u32)>,
) {
    // 最上层的 Wayland 窗口（从后往前找：后画的在上面）
    let hit = desktop.wins.iter().rev().find_map(|w| {
        if !matches!(w.kind, draw::WinKind::Wayland) || w.minimized_rect.is_some() {
            return None;
        }
        let ws = w.wayland.as_ref()?;
        let content = content_rect(w.rect);
        if !content.contains(mouse.0, mouse.1) {
            return None;
        }
        Some((
            ws.conn,
            ws.surface_id,
            mouse.0 - content.x as f32,
            mouse.1 - content.y as f32,
        ))
    });

    match (hit, *prev) {
        // 还在同一个 surface 上：只发 motion
        (Some((conn, sid, x, y)), Some((pc, ps))) if conn == pc && sid == ps => {
            srv.pointer_motion(conn, x, y);
        }
        // 换了一个（或第一次进入）：先离开旧的，再进入新的
        (Some((conn, sid, x, y)), old) => {
            if let Some((pc, _)) = old {
                srv.pointer_leave(pc);
            }
            srv.pointer_enter(conn, sid, x, y);
            *prev = Some((conn, sid));
        }
        // 移出所有 Wayland 窗口
        (None, Some((pc, _))) => {
            srv.pointer_leave(pc);
            *prev = None;
        }
        (None, None) => {}
    }

    // 按键：只在边沿发一次。按住不发重复，符合 `wl_pointer.button` 的语义
    // （重复是键盘的 auto-repeat 概念，指针没有）。
    if down != *down_prev {
        if down {
            // 键盘焦点只在"按下"那一刻决定归属。鼠标移动不改变它 ——
            // 真桌面就是这样：光标移出窗口，键盘还在那个窗口里。
            match hit {
                Some((conn, sid, _, _)) => {
                    if *kbd != Some((conn, sid)) {
                        srv.keyboard_enter(conn, sid);
                        *kbd = Some((conn, sid));
                    }
                }
                // 点到了不是 Wayland 内容区的地方（终端、Dock、壁纸）：
                // 键盘必须交还合成器，否则打字进了那个"看不见的"窗口
                None => {
                    if let Some((kc, _)) = *kbd {
                        srv.keyboard_leave(kc);
                        *kbd = None;
                    }
                }
            }
        }
        if let Some((conn, _)) = *prev {
            srv.pointer_button(conn, wayland::protocol::btn::LEFT, down);
        }
        *down_prev = down;
    }
}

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
                browser: None,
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
