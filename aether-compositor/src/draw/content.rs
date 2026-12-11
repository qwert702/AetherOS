//! 窗口与内容绘制：窗口骨架（标题栏/边框/缩放提示）、终端/音乐/文件/预览/Wayland 内容面、图标网格与布局几何。
use super::*;

/// 窗口几何与激活态的指纹（FNV-1a，无依赖）：变了才重算投影烘焙层。
pub fn desktop_key(d: &Desktop) -> u64 {
    const FNV: u64 = 0x0000_0100_0000_01b3;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let push = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(FNV);
    };
    push(&mut h, d.active as u64);
    push(&mut h, d.wins.len() as u64);
    for w in &d.wins {
        push(&mut h, w.rect.x as u64);
        push(&mut h, w.rect.y as u64);
        push(&mut h, w.rect.w as u64);
        push(&mut h, w.rect.h as u64);
    }
    h
}

#[allow(clippy::too_many_arguments)]
pub fn draw_window(
    buf: &mut [u32],
    w: usize,
    h: usize,
    win: &Win,
    active: bool,
    ctx: PageCtx,
    t: f32,
    fv: &FileView,
    cells: &mut Vec<(Rect, usize)>,
    up: &mut Rect,
    lights_out: &mut Vec<(u64, Rect, Rect, Rect)>,
    sidebar_hits: &mut Vec<(Rect, usize)>,
    crumb_hits: &mut Vec<(Rect, String)>,
    music_hits: &mut Vec<(Rect, usize)>,
    settings_page: usize,
    settings_hits: &mut Vec<(Rect, crate::settings::SettingsHit)>,
) -> i32 {
    // 设置窗口需要把正文**真实总高**带回渲染器：只靠"命中区底边"估算会漏掉
    // 没有控件的页面（快捷键页整页是只读列表，一个命中都没有），滚轮便永远
    // 到不了底部。其他窗口返回 0。
    let mut settings_content_h = 0i32;
    // 这里只解构窗口自身要用的两个：其余字段（设置/四个视图）是**原样转发**给
    // `draw_settings_content` 的，解出来只会得到五个"未使用变量"警告。
    let PageCtx { mouse, tr, backdrop, ime, text_focus, .. } = ctx;
    let r = win.rect;
    let title = win.title.as_str();
    let kind = win.kind;
    let body = color::surface_1();
    let terminal = matches!(kind, WinKind::Terminal);
    // Apple 的窗口不靠"黑渐变"做层次：主体近不透明，标题栏换一档材质，
    // 再靠 1px 描边 + 三层柔影浮起来。半透明只留给菜单栏/Dock/浮层。
    let body_alpha = theme::material::window(active);
    let title_rgb = if terminal { [30, 32, 39] } else { color::titlebar() };
    let t_stop = metric::TITLE_H as f32 / r.h.max(1) as f32;
    let stops = [
        (0.0, mix(title_rgb, color::HIGHLIGHT, if terminal { 0.05 } else { 0.035 })),
        ((t_stop - 0.002).max(0.0), title_rgb),
        (t_stop, if terminal { TERM_BG } else { body }),
        (1.0, if terminal { TERM_BG } else { body }),
    ];

    // 投影不在这里画：render_frame 已把它烘焙进背景层（窗口几何不变时复用），
    // 这里只负责窗口主体本身。
    //
    // Finder / 系统设置是"侧栏通顶"结构：左半是透出壁纸的材质，右半是独立纸面。
    // 整窗渐变会把这层结构抹平，所以这两种窗口只铺右半边，侧栏交给内容函数做
    // 半透明材质；红绿灯和边框最后再压在侧栏上。
    let sidebar_w = match kind {
        WinKind::Files => files_sidebar_w(r),
        WinKind::Settings => theme::size::px(metric::SETTINGS_SIDEBAR_W).min(r.w / 2),
        _ => 0,
    };
    if sidebar_w > 0 {
        let pane = Rect {
            x: r.x + sidebar_w,
            y: r.y + 1,
            w: r.w - sidebar_w - 1,
            h: r.h - 2,
        };
        fill_clipped(buf, w, h, pane, r, radius::LG, body, body_alpha);
        // 纸面上端一道极轻的冷白：只在右半边，侧栏仍保留玻璃的透光
        fill_clipped(
            buf,
            w,
            h,
            Rect { x: pane.x, y: r.y + 1, w: pane.w, h: 42 },
            r,
            radius::LG,
            color::HIGHLIGHT,
            0.035,
        );
    } else {
        gradient_stops(buf, w, r, radius::LG, &stops, body_alpha);
    }

    let content = Rect { x: r.x + 1, y: r.y + metric::TITLE_H + 1, w: r.w - 2, h: r.h - metric::TITLE_H - 2 };
    match kind {
        WinKind::Terminal => draw_term_content(buf, w, h, r, win.term.as_ref(), active, t, tr),
        WinKind::Music => draw_music_content(buf, w, h, content, r, mouse, tr, music_hits),
        // Preview 暂时复用文件管理器的纸面底，真正的预览渲染在后续阶段接入
        WinKind::Files => draw_files_content(
            buf, w, h, r, r, mouse, tr, fv, cells, up, sidebar_hits, crumb_hits, backdrop,
            // 只有文件编辑框在吃键盘时才把 IME 传下去：候选框只能画一次，
            // 传成 Option 而不是"传进去再判断"，让"谁该画"只在一处决定
            (text_focus == crate::app_input::TextField::FileEdit).then_some(ime),
        ),
        WinKind::Preview => draw_preview_content(buf, w, h, content, win.preview.as_ref(), win.browser.as_ref(), tr),
        WinKind::Wayland => draw_wayland_content(buf, w, h, content, win.wayland.as_ref()),
        WinKind::Settings => {
            // 设置正文可能比窗口高（页面有滚动）。画到整屏暂存层，再把窗口内容矩形
            // 拷回来 —— 这样滚出窗口的图元不会画到别的窗口/Dock 上，也不需要
            // 跨函数的全局裁剪状态（那种隐式状态在脏区路径上会漏清理）。
            let mut scratch = buf.to_vec();
            settings_content_h =
                draw_settings_content(&mut scratch, w, h, r, ctx, settings_page, settings_hits);
            copy_rect_rounded(buf, w, h, &scratch, r, r, radius::LG);
        }
    }
    // 正文画完立刻清裁剪：否则后面画的菜单栏/AI 气泡/Dock 会被一起裁掉（附录 DI）。
    // 外层 tr 是 Option，所以要 if let。
    if let Some(t) = tr {
        t.set_clip(None);
    }

    // 顶部内高光（玻璃厚度）。标准窗口在标题栏下；通顶侧栏的窗口横跨整窗，
    // 因为侧栏的材质要到内容函数里才铺，必须最后补。
    fill_rect(buf, w, h, Rect { x: r.x + 12, y: r.y + 1, w: r.w - 24, h: 1 }, color::HIGHLIGHT, if terminal { 0.10 } else { 0.18 });
    // 标题栏底部发丝线：只有标准窗口有整宽标题栏。Finder 的分隔线由内容面自己画。
    if sidebar_w == 0 && !terminal {
        fill_rect(buf, w, h, Rect { x: r.x + 1, y: r.y + metric::TITLE_H, w: r.w - 2, h: 1 }, color::hairline(), 0.06);
    }

    // 红绿灯与标题放在内容之后：否则通顶侧栏会把它们盖住（这正是旧版最"Windows"
    // 的地方——内容永远从标题栏下方开始）。
    let cy = r.y + metric::TITLE_H / 2;
    let d = metric::TRAFFIC_D;
    let gap = metric::TRAFFIC_GAP;
    let x0 = r.x + metric::TRAFFIC_LEFT;
    let centers = [
        (x0 + d / 2, color::traffic_close()),
        (x0 + d + gap + d / 2, color::traffic_min()),
        (x0 + (d + gap) * 2 + d / 2, color::traffic_zoom()),
    ];
    let mut close_rect = Rect { x: 0, y: 0, w: 0, h: 0 };
    let mut min_rect = Rect { x: 0, y: 0, w: 0, h: 0 };
    let mut zoom_rect = Rect { x: 0, y: 0, w: 0, h: 0 };
    for (i, (cx, col)) in centers.iter().enumerate() {
        let hit = Rect {
            x: *cx - metric::TRAFFIC_HIT / 2,
            y: cy - metric::TRAFFIC_HIT / 2,
            w: metric::TRAFFIC_HIT,
            h: metric::TRAFFIC_HIT,
        };
        match i {
            0 => close_rect = hit,
            1 => min_rect = hit,
            _ => zoom_rect = hit,
        }
        let hovered = active && hit.contains(mouse.0, mouse.1);
        let rgb = if active { *col } else { color::traffic_off() };
        rounded_rect(buf, w, h, Rect { x: *cx - d / 2, y: cy - d / 2, w: d, h: d }, d as f32 / 2.0, rgb, if active { 1.0 } else { 0.85 });
        // 顶部的 1px 反光：纯色圆片在深色标题栏上会像贴纸，Apple 的红绿灯是玻璃珠。
        if active {
            fill_rect(
                buf,
                w,
                h,
                Rect { x: *cx - d / 2 + 3, y: cy - d / 2 + 2, w: (d - 6).max(1), h: 1 },
                color::HIGHLIGHT,
                0.32,
            );
        }
        rounded_outline(buf, w, h, Rect { x: *cx - d / 2, y: cy - d / 2, w: d, h: d }, d as f32 / 2.0, color::hairline(), 0.22);
        if hovered {
            light_symbol(buf, w, h, *cx, cy, i);
        }
    }
    lights_out.push((win.id, min_rect, zoom_rect, close_rect));

    // 标题：macOS 标题是 13px Medium，不是大号粗体。
    // Settings 没有整窗标题；Files 的标题在右侧工具栏（由 draw_files_content 负责）。
    if let Some(tr) = tr {
        if kind != WinKind::Settings && kind != WinKind::Files {
            let tw = tr.measure_bold(title, font::BODY);
            let tx = r.x as f32 + r.w as f32 / 2.0 - tw / 2.0;
            let ty = tr.vcenter(r.y as f32, metric::TITLE_H as f32, font::BODY);
            if terminal {
                tr.draw_bold(buf, w, h, tx, ty, title, font::BODY, [240, 242, 246], if active { 0.96 } else { 0.68 });
            } else if active {
                tr.draw_bold(buf, w, h, tx, ty, title, font::BODY, color::text(), 0.96);
            } else {
                tr.draw_bold(buf, w, h, tx, ty, title, font::BODY, color::text_dim(), 0.72);
            }
        }
    }

    // 描边：0.5px 的观感用 1px 低 alpha 近似；非活动窗口明显退后。
    // 深色下黑色描边等于没画 —— 窗口会直接溶进壁纸；改用一层 0.1 的白边，
    // 这是 macOS 深色窗口"浮在黑夜上"的那条细线。
    let dark_edge = !color::is_light() || terminal;
    let edge_rgb = if dark_edge { color::HIGHLIGHT } else { color::hairline() };
    let edge_a = if active {
        if dark_edge { 0.14 } else { 0.24 }
    } else if dark_edge {
        0.07
    } else {
        0.10
    };
    rounded_outline(buf, w, h, r, radius::LG, edge_rgb, edge_a);

    // 2026-09-29 P2：**边缘缩放提示**。缩放逻辑一直有（main.rs::topmost_edge 的 6px 抓取带），
    // 但屏幕上没有任何反馈、光标也不变 —— 用户根本不知道窗口边缘能拖。
    // 判定带与命中逻辑同宽（6px），刻意不门控 `active`：非活动窗口边缘同样可拖（命中逻辑如此），
    // 提示必须与行为一致。被上层窗口盖住的部分由绘制顺序自然裁剪。
    {
        const GRAB: i32 = 6;
        let (mx, my) = (mouse.0 as i32, mouse.1 as i32);
        let (l, rr) = (r.x, r.x + r.w);
        let (t, b) = (r.y, r.y + r.h);
        let in_y = my >= t && my <= b;
        let in_x = mx >= l && mx <= rr;
        let round = radius::LG as i32;
        if in_y && (mx - l).abs() <= GRAB {
            fill_rect(buf, w, h, Rect { x: l, y: t + round, w: 2, h: (r.h - 2 * round).max(0) }, color::accent(), 0.55);
        } else if in_y && (mx - rr).abs() <= GRAB {
            fill_rect(buf, w, h, Rect { x: rr - 2, y: t + round, w: 2, h: (r.h - 2 * round).max(0) }, color::accent(), 0.55);
        } else if in_x && (my - t).abs() <= GRAB {
            fill_rect(buf, w, h, Rect { x: l + round, y: t, w: (r.w - 2 * round).max(0), h: 2 }, color::accent(), 0.55);
        } else if in_x && (my - b).abs() <= GRAB {
            fill_rect(buf, w, h, Rect { x: l + round, y: b - 2, w: (r.w - 2 * round).max(0), h: 2 }, color::accent(), 0.55);
        }
    }
    settings_content_h
}

/// 音乐窗口内容：左侧曲目列表 + 右侧"正在播放"面板。
///
/// 存在的意义是"内容形态跟着窗口语义走"——满窗一模一样的文件夹图标，
/// 是"演示占位"最刺眼的信号。窗口够宽时右挂播放面板，窄时退化为纯列表。
pub fn draw_music_content(buf: &mut [u32], w: usize, h: usize, r: Rect, win: Rect, mouse: (f32, f32), tr: Option<&TextRenderer>,
    music_hits: &mut Vec<(Rect, usize)>) {
    const ROW_H: i32 = 46;
    const ART: i32 = 30;
    const PANEL_W: i32 = 250;
    const PANEL_MIN_W: i32 = 540;

    let panel_on = r.w >= PANEL_MIN_W;
    let list_w = if panel_on { r.w - PANEL_W - 20 } else { r.w };

    let list = Rect { x: r.x, y: r.y, w: list_w, h: r.h };
    fill_clipped(buf, w, h, list, win, radius::LG, color::surface_2(), 0.5);

    let Some(tr) = tr else { return };
    // 封面底色（循环取用；低饱和，只做区分不做装饰）
    let arts: [([u8; 3], [u8; 3]); 3] = [
        ([96, 150, 196], [48, 88, 138]),
        ([132, 116, 190], [78, 66, 138]),
        ([92, 164, 176], [46, 104, 122]),
    ];

    let mut y = list.y + theme::size::px(8);
    let mut i = 0usize;
    loop {
        // 按可用高度铺满：曲目用完后循环取用（演示内容，不是真实曲库）
        if y + theme::size::px(ROW_H) > list.y + list.h - theme::size::px(6) {
            break;
        }
        let (title, artist, dur) = strings::TRACKS[i % strings::TRACKS.len()];
        let row = Rect { x: list.x + theme::size::px(theme::size::PAD_SM), y, w: list.w - 16, h: theme::size::px(ROW_H) - theme::size::px(4) };
        // 登记行矩形：几何断言据此检查行与行是否重叠（本批只取证，不接点击）
        music_hits.push((row, i));
        let hovered = row.contains(mouse.0, mouse.1);
        let playing = i == 0;
        if playing {
            // 正在播放：整行淡蓝填充（Apple Music 的选择态），不再用左侧色条
            rounded_rect(buf, w, h, row, radius::MD, color::accent(), 0.10);
        } else if hovered {
            rounded_rect(buf, w, h, row, radius::MD, color::hairline(), state::hover());
        }
        let (at, ab) = arts[i % arts.len()];
        let art = Rect { x: row.x + theme::size::px(theme::size::TIGHT), y: row.y + theme::size::px(5), w: theme::size::px(ART), h: ART };
        gradient_tile(buf, w, art, 7.0, at, ab, 0.95);
        rounded_outline(buf, w, h, art, 7.0, color::HIGHLIGHT, 0.12);
        fill_rect(buf, w, h, Rect { x: art.x + 3, y: art.y + 1, w: art.w - 6, h: 1 }, color::HIGHLIGHT, 0.20);

        let tx = (row.x + theme::size::px(theme::size::TIGHT) + theme::size::px(ART) + theme::size::px(12)) as f32;
        // 给时长让出位置，标题/艺人按剩余宽度截断（窄窗口下不会压到时长上）
        let dur_w = tr.measure(dur, font::LABEL) + 20.0;
        let text_w = (row.x + row.w) as f32 - tx - dur_w;
        let title_s = ellipsize(tr, title, font::BODY, text_w);
        let artist_s = ellipsize(tr, artist, font::LABEL, text_w);
        tr.draw_bold(
            buf, w, h, tx, tr.vcenter(row.y as f32 + theme::size::px(2) as f32, theme::size::px(20) as f32, font::BODY),
            &title_s, font::BODY,
            if playing { color::accent() } else { color::text() },
            0.96,
        );
        draw_text(
            tr, buf, w, h, tx, tr.vcenter(row.y as f32 + theme::size::px(22) as f32, theme::size::px(16) as f32, font::LABEL),
            &artist_s, font::LABEL, color::text_dim(), 0.92,
        );
        let dw = tr.measure(dur, font::LABEL);
        draw_text(
            tr, buf, w, h, (row.x + row.w - 12) as f32 - dw,
            tr.vcenter(row.y as f32 + theme::size::px(2) as f32, theme::size::px(ROW_H) as f32 - theme::size::px(4) as f32, font::LABEL),
            dur, font::LABEL, color::text_faint(), 0.85,
        );
        y += theme::size::px(ROW_H);
        i += 1;
    }

    if !panel_on {
        return;
    }

    // 右侧"正在播放"面板：大封面 + 曲目信息 + 进度 + 传输控件
    let panel = Rect { x: r.x + r.w - PANEL_W + 2, y: r.y, w: PANEL_W - 2, h: r.h };
    fill_clipped(buf, w, h, panel, win, radius::LG, color::inset(), 0.62);
    fill_rect(buf, w, h, Rect { x: panel.x, y: r.y + 1, w: 1, h: r.h - 2 }, color::hairline(), 0.08);

    let cover_s = (PANEL_W - 76).min(r.h / 2);
    // 面板小标题
    let lab_w = tr.measure(crate::i18n::pick(crate::i18n::lang(), strings::NOW_PLAYING, strings::NOW_PLAYING_EN), font::LABEL);
    draw_text(
        tr, buf, w, h,
        panel.x as f32 + (panel.w as f32 - lab_w) / 2.0,
        tr.vcenter(panel.y as f32 + theme::size::px(6) as f32, theme::size::px(18) as f32, font::LABEL),
        crate::i18n::pick(crate::i18n::lang(), strings::NOW_PLAYING, strings::NOW_PLAYING_EN), font::LABEL, color::text_faint(), 0.9,
    );
    let cover = Rect {
        x: panel.x + (panel.w - cover_s) / 2,
        y: panel.y + theme::size::px(30),
        w: cover_s,
        h: cover_s,
    };
    shadow(buf, w, h, cover, radius::MD, elevation::elev_1());
    gradient_tile(buf, w, cover, radius::MD, [46, 118, 202], [8, 22, 60], 0.98);
    // 封面不是一块蓝渐变。斜向极光带 + 左上冷光 + 暗角 + 颗粒：
    // 远看是一张有方向的抽象封面，近看有胶片噪点，而不是"未加载"的色块。
    for yy in 0..cover_s {
        let t = (yy as f32 + 0.5) / cover_s.max(1) as f32;
        for xx in 0..cover_s {
            let nx = (xx as f32 + 0.5) / cover_s.max(1) as f32;
            let idx = (cover.y + yy) as usize * w + (cover.x + xx) as usize;
            // 主极光带：从左下扫到右上，宽度 0.14，边缘是高斯不是硬线
            let band1 = (-((t - (0.92 - 0.58 * nx)) / 0.15).powi(2)).exp();
            // 副带：更窄、更紫，在中部交叉
            let band2 = (-((t - (0.18 + 0.55 * nx)) / 0.11).powi(2)).exp();
            let bloom = (-(((nx - 0.22) / 0.30).powi(2) + ((t - 0.16) / 0.28).powi(2))).exp();
            blend_pixel(buf, idx, [78, 224, 246], band1 * 0.26);
            blend_pixel(buf, idx, [138, 104, 244], band2 * 0.20);
            blend_pixel(buf, idx, [255, 255, 255], bloom * 0.12);
            let vig = (((nx - 0.5) * 1.25).powi(2) + ((t - 0.5) * 1.15).powi(2)).clamp(0.0, 1.2) * 0.28;
            blend_pixel(buf, idx, [0, 0, 0], vig);
            let hash = (xx as u32)
                .wrapping_mul(0x9E37_79B1)
                .wrapping_add((yy as u32).wrapping_mul(0x85EB_CA77));
            let n = (((hash >> 9) & 0xff) as f32 / 255.0 - 0.5) * 6.0;
            blend_pixel(buf, idx, if n >= 0.0 { [255, 255, 255] } else { [0, 0, 0] }, n.abs() / 255.0);
        }
    }
    rounded_outline(buf, w, h, cover, radius::MD, color::HIGHLIGHT, 0.16);
    fill_rect(buf, w, h, Rect { x: cover.x + 6, y: cover.y + 1, w: cover_s - 12, h: 1 }, color::HIGHLIGHT, 0.22);

    let cx = panel.x as f32 + panel.w as f32 / 2.0;
    let mut ty = (cover.y + cover_s + 22) as f32;
    let t0 = strings::TRACKS[0].0;
    let tw = tr.measure_bold(t0, font::BODY);
    tr.draw_bold(buf, w, h, cx - tw / 2.0, ty, t0, font::BODY, color::text(), 0.98);
    ty += theme::size::px(22) as f32;
    let a0 = strings::TRACKS[0].1;
    let aw = tr.measure(a0, font::LABEL);
    draw_text(tr, buf, w, h, cx - aw / 2.0, ty, a0, font::LABEL, color::text_dim(), 0.88);

    // 进度条 + 时间（面板底部）
    let bar_w = panel.w - 48;
    let bx = panel.x + theme::size::px(theme::size::CONTENT_PAD);
    let by = panel.y + panel.h - 58;
    rounded_rect(buf, w, h, Rect { x: bx, y: by, w: bar_w, h: 4 }, 2.0, color::hairline(), 0.14);
    rounded_rect(buf, w, h, Rect { x: bx, y: by, w: (bar_w as f32 * 0.35) as i32, h: 4 }, 2.0, color::accent(), 0.92);
    draw_text(tr, buf, w, h, bx as f32, (by + 12) as f32, "1:28", font::LABEL, color::text_faint(), 0.9);
    let t1 = strings::TRACKS[0].2;
    let t1w = tr.measure(t1, font::LABEL);
    draw_text(tr, buf, w, h, (bx + bar_w) as f32 - t1w, (by + 12) as f32, t1, font::LABEL, color::text_faint(), 0.9);

    // 传输控件：上一个 / 播放 / 下一个（纯几何）
    let cy = panel.y + panel.h - 26;
    let mid = panel.x + panel.w / 2;
    rounded_rect(buf, w, h, Rect { x: mid - 14, y: cy - 14, w: 28, h: 28 }, 14.0, color::accent(), 0.92);
    // 暂停符号（两条竖杠）
    fill_rect(buf, w, h, Rect { x: mid - 5, y: cy - 6, w: 3, h: 12 }, color::text(), 0.95);
    fill_rect(buf, w, h, Rect { x: mid + 2, y: cy - 6, w: 3, h: 12 }, color::text(), 0.95);
    arrow_glyph(buf, w, h, mid - 42, cy, 5, -1, color::text_dim(), 0.9);
    arrow_glyph(buf, w, h, mid + 40, cy, 5, 1, color::text_dim(), 0.9);
}

/// 终端内容：提示符分色 + 命令与输出 + 末尾光标。
/// 密度做足——空荡的终端窗口看起来像没做完。
pub fn draw_term_content(
    buf: &mut [u32],
    w: usize,
    h: usize,
    win_rect: Rect,
    term: Option<&crate::term::Terminal>,
    active: bool,
    t: f32,
    tr: Option<&TextRenderer>,
) {
    // §3.5：本函数的文案双语
    let lang = crate::i18n::lang();
    let r = term_content_rect(win_rect);
    // 终端底色固定深色（理由见 term::ansi_rgb）：内容区之外也要铺满，
    // 否则窗口体（浅色）会从内边距里透出来，看起来像没画完
    fill_clipped(buf, w, h, r, win_rect, radius::LG, TERM_BG, 1.0);

    let Some(tr) = tr else { return };
    let Some(term) = term else {
        draw_text(
            tr, buf, w, h, (r.x + 6) as f32, (r.y + 4) as f32,
            crate::i18n::pick(lang, "（终端会话未建立）", "(no terminal session)"), font::MONO, color::text_faint(), 0.9,
        );
        return;
    };
    let (cell_w, cell_h) = tr.mono_cell();
    let (cols, rows) = term_grid_size(win_rect, cell_w, cell_h);

    // 拖选高亮：铺在字形**下面**（不是加在文字上），颜色与选中态一致
    if let Some(sel) = term.sel.as_ref() {
        let ((ax, ay), (bx, by)) = {
            let (sx, sy, ex, ey) = (sel.sx, sel.sy, sel.ex, sel.ey);
            let (ax, ay, bx, by) = if (sy, sx) <= (ey, ex) { (sx, sy, ex, ey) } else { (ex, ey, sx, sy) };
            ((ax.min(bx), ay.min(by)), (bx.max(ax), by.max(ay)))
        };
        for y in ay..=by.min(rows.saturating_sub(1)) {
            for x in ax.min(cols.saturating_sub(1))..=bx.min(cols.saturating_sub(1)) {
                let px = r.x as f32 + x as f32 * cell_w;
                let py = r.y as f32 + y as f32 * cell_h;
                fill_rect(
                    buf, w, h,
                    Rect { x: px as i32, y: py as i32, w: cell_w.ceil() as i32, h: cell_h as i32 },
                    color::accent(),
                    0.35,
                );
            }
        }
    }

    for y in 0..rows.min(term.screen.rows) {
        let py = r.y as f32 + y as f32 * cell_h;
        for x in 0..cols.min(term.screen.cols) {
            let cell = term.screen.cell(x, y);
            // 宽字符的第二格是占位：画了就重复，跳过才是对齐的
            if cell.wide_tail {
                continue;
            }
            let px = r.x as f32 + x as f32 * cell_w;
            if crate::term::cell_has_custom_bg(&cell) {
                fill_rect(
                    buf, w, h,
                    Rect { x: px as i32, y: py as i32, w: cell_w.ceil() as i32, h: cell_h as i32 },
                    crate::term::ansi_rgb(cell.bg, false),
                    1.0,
                );
            }
            if cell.ch == ' ' {
                continue; // 空格不画字形：整屏大半是空的，这一条省掉绝大部分绘制
            }
            let rgb = crate::term::ansi_rgb(cell.fg, cell.bold);
            let mut buf4 = [0u8; 4];
            let glyph = cell.ch.encode_utf8(&mut buf4);
            draw_text(tr, buf, w, h, px, py, glyph, font::MONO, rgb, 1.0);
        }
    }

    // 光标：只有活动窗口才闪（非活动窗口闪烁是干扰）
    if active {
        let cx = term.screen.cur_x.min(cols.saturating_sub(1));
        let cy = term.screen.cur_y.min(rows.saturating_sub(1));
        if (t * 2.0) as i32 % 2 == 0 {
            let px = r.x as f32 + cx as f32 * cell_w;
            let py = r.y as f32 + cy as f32 * cell_h;
            fill_rect(
                buf, w, h,
                Rect { x: px as i32, y: py as i32, w: cell_w.ceil() as i32, h: cell_h as i32 },
                crate::term::ansi_rgb(7, false),
                0.65,
            );
        }
    }

    // 会话状态角标：退出/不可用时必须说清楚，否则用户会以为"卡住了"
    match term.status() {
        crate::term::TermStatus::Running => {}
        crate::term::TermStatus::Exited(code) => {
            let msg = if crate::i18n::is_en() {
                    format!("Session ended (status {code}) · click Terminal in the Dock to open a new one")
                } else {
                    format!("会话已结束（状态 {code}）· 点 Dock 里的终端可再开一个")
                };
            draw_text(
                tr, buf, w, h, (r.x + 6) as f32, (r.y + r.h - 18) as f32,
                &msg, font::LABEL, color::text_faint(), 0.95,
            );
        }
        crate::term::TermStatus::Unavailable(why) => {
            let shown = ellipsize(tr, why, font::LABEL, (r.w - 12) as f32);
            draw_text(
                tr, buf, w, h, (r.x + 6) as f32, (r.y + r.h - 18) as f32,
                &shown, font::LABEL, color::warning_text(), 0.95,
            );
        }
    }
}

/// 文件窗口内容：Finder 式通顶侧栏 → 右侧工具栏 → 内容纸面 → 路径条。
#[allow(clippy::too_many_arguments)]
pub fn draw_files_content(
    buf: &mut [u32],
    w: usize,
    h: usize,
    r: Rect,
    win: Rect,
    mouse: (f32, f32),
    tr: Option<&TextRenderer>,
    fv: &FileView,
    cells: &mut Vec<(Rect, usize)>,
    up: &mut Rect,
    sidebar_hits: &mut Vec<(Rect, usize)>,
    crumb_hits: &mut Vec<(Rect, String)>,
    backdrop: Option<&[u32]>,
    // 输入法状态 —— **仅当**文件名编辑框正在吃键盘时为 `Some`（候选框只画一次）
    ime: Option<&crate::ime::Ime>,
) {
    // §3.5：本函数的文案双语
    let lang = crate::i18n::lang();
    *up = Rect { x: 0, y: 0, w: 0, h: 0 };
    let sidebar_w = files_sidebar_w(win);
    let sidebar = Rect { x: r.x, y: r.y, w: sidebar_w, h: r.h };
    let pane_x = r.x + sidebar_w;

    // 侧栏：真正的半透明材质，壁纸颜色从底下透出来；右侧一整条发丝线，
    // 这是 Finder 的结构，不是"在窗口里挖一块灰区"。
    if let Some(src) = backdrop {
        fill_clipped_glass(
            buf, w, h, sidebar, win, radius::LG, src,
            theme::material::sidebar_base(), theme::material::sidebar_tint(),
        );
    } else {
        fill_clipped(buf, w, h, sidebar, win, radius::LG, theme::material::sidebar_base(), theme::material::sidebar());
    }
    // 顶部 1px 玻璃高光：材质需要一个"上边缘"，否则侧栏和窗口底是同一种灰。
    fill_rect(buf, w, h, Rect { x: sidebar.x + 10, y: r.y + 1, w: (sidebar.w - 20).max(0), h: 1 }, color::HIGHLIGHT, 0.14);
    fill_clipped(
        buf,
        w,
        h,
        Rect { x: sidebar.x, y: sidebar.y + 1, w: sidebar.w, h: (sidebar.h * 2 / 3).max(0) },
        win,
        radius::LG,
        color::HIGHLIGHT,
        0.04,
    );
    fill_rect(buf, w, h, Rect { x: pane_x - 1, y: r.y + 1, w: 1, h: r.h - 2 }, color::hairline(), 0.13);

    // 右侧工具栏：Finder 的标题、返回/前进、搜索都在右半边，侧栏没有横条切断
    let toolbar_h = theme::size::px(metric::FILE_TOOLBAR_H);
    let status_h = theme::size::px(metric::FILE_STATUS_H);
    let toolbar = Rect { x: pane_x, y: r.y + 1, w: r.w - sidebar_w - 1, h: toolbar_h - 1 };
    fill_clipped(buf, w, h, toolbar, win, radius::LG, color::surface_1(), 0.10);
    fill_rect(buf, w, h, Rect { x: pane_x, y: toolbar.y + toolbar.h - 1, w: toolbar.w, h: 1 }, color::hairline(), 0.07);

    if let Some(tr) = tr {
        // 返回/前进：Finder 工具栏最左边，非当前可用状态压低透明度
        let cy = toolbar.y + toolbar.h / 2;
        chevron_glyph(buf, w, h, pane_x + 20, cy, 5, -1, color::text_dim(), 0.72);
        chevron_glyph(buf, w, h, pane_x + 44, cy, 5, 1, color::text_faint(), 0.45);

        // 标题居中于内容面（不是整窗），13px semibold
        let folder = fv
            .cwd
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(if crate::i18n::is_en() { "Files" } else { "文件" })
            .to_string();
        // 编辑态（F2 / Ctrl+Shift+N）：标题位置换成"动作：正在输入的名字"。
        // 选标题栏而不是浮层：它就在窗口最上面一行，不遮内容，也不需要额外的命中区。
        // 光标用竖线画在**字符之间**（按 `caret` 的字符索引切开字符串），
        // 不然用户按 ← 时看不出光标在哪、以为没生效。
        let (title_text, title_color) = match fv.edit {
            Some(e) => {
                let verb = match e.mode {
                    crate::draw::desk::FileEditMode::Rename => {
                        crate::i18n::pick(lang, "重命名", "Rename")
                    }
                    crate::draw::desk::FileEditMode::NewFolder => {
                        crate::i18n::pick(lang, "新建文件夹", "New folder")
                    }
                };
                let at = e.caret.pos().min(e.text.chars().count());
                let mut shown: String = e.text.chars().take(at).collect();
                shown.push('▏');
                shown.extend(e.text.chars().skip(at));
                (format!("{verb}：{shown}"), color::accent())
            }
            None => (folder, color::text()),
        };
        let tw = tr.measure_bold(&title_text, font::BODY);
        let title_x = (pane_x as f32 + ((r.w - sidebar_w) as f32 - tw) / 2.0).max((pane_x + 64) as f32);
        tr.draw_bold(
            buf, w, h, title_x,
            tr.vcenter(toolbar.y as f32, toolbar.h as f32, font::BODY),
            &title_text, font::BODY, title_color, 0.92,
        );

        // 输入法候选框：贴在标题栏正下方。
        // 中文文件名是常态，而"候选画在屏幕最底下的指令条上方"意味着改个名
        // 眼睛要在屏幕上下两端来回跳 —— 所以它跟着**正在编辑的那一格**走。
        if let Some(ime) = ime {
            if fv.edit.is_some() && ime.show_candidates() {
                crate::draw::draw_ime_strip(
                    buf,
                    w,
                    h,
                    title_x as i32,
                    toolbar.y + toolbar.h + 4,
                    ime,
                    tr,
                );
            }
        }

        // 搜索框：Finder 工具栏右端。没有输入逻辑时只做视觉锚点，不抢内容区。
        let sw = 160.min((toolbar.w / 3).max(0));
        if sw >= 80 {
            let search = Rect { x: toolbar.x + toolbar.w - sw - 12, y: cy - 13, w: sw, h: 26 };
            rounded_rect(buf, w, h, search, radius::SM + 2.0, color::inset(), 0.86);
            rounded_outline(buf, w, h, search, radius::SM + 2.0, color::hairline(), 0.12);
            let mx = search.x + 12;
            rounded_outline(buf, w, h, Rect { x: mx - 4, y: cy - 4, w: 8, h: 8 }, 4.0, color::text_faint(), 0.55);
            fill_rect(buf, w, h, Rect { x: mx + 3, y: cy + 3, w: 5, h: 1 }, color::text_faint(), 0.55);
            draw_text(
                tr, buf, w, h, (search.x + 22) as f32,
                tr.vcenter(search.y as f32, search.h as f32, font::LABEL),
                crate::i18n::pick(lang, "搜索", "Search"), font::LABEL, color::text_faint(), 0.8,
            );
        }

        // 搜索框下方的个人收藏标题
        let header_y = r.y + metric::TITLE_H + theme::size::px(8);
        draw_text(
            tr, buf, w, h,
            (r.x + theme::size::px(14)) as f32,
            header_y as f32,
            crate::i18n::pick(lang, "个人收藏", "Favorites"), font::LABEL,
            color::text_faint(), 0.78,
        );

        // 顶部"← 上级目录"：没有它就只能进不能出，导航不成立
        let mut base = header_y + theme::size::px(22);
        if !path_is_root(fv.cwd) {
            let row = Rect { x: r.x + theme::size::px(theme::size::PAD_SM), y: base, w: sidebar.w - 16, h: theme::size::px(theme::size::CTRL_H_XS) };
            let hovered = row.contains(mouse.0, mouse.1);
            if hovered {
                rounded_rect(buf, w, h, row, radius::SM - 2.0, color::hairline(), state::hover());
            }
            draw_text(
                tr, buf, w, h,
                (row.x + 14) as f32,
                tr.vcenter(row.y as f32, row.h as f32, font::BODY),
                crate::i18n::pick(lang, "← 上级目录", "← Parent folder"), font::BODY,
                if hovered { color::text() } else { color::text_dim() },
                if hovered { 0.98 } else { 0.88 },
            );
            *up = row;
            base += theme::size::px(30);
        }
        for (i, (label, path)) in fv.sidebar.iter().enumerate() {
            let y = base + i as i32 * theme::size::px(30);
            // 当前所在位置高亮：用户随时知道"我在哪一栏"（此前恒为 false，等于没有反馈）
            let selected = path == fv.cwd || fv.cwd.starts_with(&format!("{path}{}", std::path::MAIN_SEPARATOR));
            let row = Rect { x: r.x + theme::size::px(theme::size::PAD_SM), y, w: sidebar.w - 16, h: theme::size::px(theme::size::CTRL_H_XS) };
            sidebar_hits.push((row, i));
            if selected {
                rounded_rect(buf, w, h, row, radius::MD, color::accent(), 0.16);
            } else if row.contains(mouse.0, mouse.1) {
                rounded_rect(buf, w, h, row, radius::MD, color::hairline(), state::hover());
            }
            // Finder 侧栏不是"一串纯文字"：每行有蓝色小文件夹图标
            draw_folder_icon(buf, w, h, row.x + 10, row.y + (row.h - 18) / 2, 18);
            draw_text(
                tr, buf, w, h,
                (row.x + 34) as f32,
                tr.vcenter(row.y as f32, row.h as f32, font::BODY),
                label, font::BODY,
                if selected { color::text() } else { color::text_dim() },
                if selected { 0.96 } else { 0.88 },
            );
        }
    }

    let surface = files_grid_rect(win);
    // 纸面已由 draw_window 铺好；这里只加极轻的冷白，让网格区与工具栏有层次，
    // 不再用一整块 0.42 的白把侧栏和纸面糊成同一层。
    fill_clipped(
        buf,
        w,
        h,
        Rect { x: surface.x, y: surface.y, w: surface.w, h: surface.h },
        win,
        radius::LG,
        color::HIGHLIGHT,
        0.02,
    );
    let shown = draw_icon_grid(buf, w, h, surface, win, mouse, tr, fv.entries, fv.sel, fv.scroll, cells);

    // 状态条 = 路径条：只属于右侧内容面，底部右圆角由窗口形状裁出
    let status = Rect { x: pane_x, y: r.y + r.h - status_h, w: r.w - sidebar_w - 1, h: status_h };
    fill_clipped(buf, w, h, status, win, radius::LG, color::inset(), 0.52);
    fill_rect(buf, w, h, Rect { x: pane_x, y: status.y, w: status.w, h: 1 }, color::hairline(), 0.09);
    if let Some(tr) = tr {
        // 读目录失败时优先显示原因 —— 否则用户看到的是"空目录"，与"没权限"无法区分
        let left = match fv.error {
            Some(e) => {
            if crate::i18n::is_en() {
                format!("Cannot read directory: {e}")
            } else {
                format!("无法读取目录：{e}")
            }
        }
            None => {
                // 有滚动时给出**可见区间**（"1–8 / 76"），而不是只说"显示 8"——
                // 后者让用户不知道下面还有没有内容、也不知道自己看到哪儿了
                if fv.entries.len() > shown && shown > 0 {
                    if crate::i18n::is_en() {
                        format!(
                            "{}–{} / {} items",
                            fv.scroll + 1,
                            fv.scroll + shown,
                            fv.entries.len()
                        )
                    } else {
                        format!("{}–{} / {} 项", fv.scroll + 1, fv.scroll + shown, fv.entries.len())
                    }
                } else {
                    if crate::i18n::is_en() {
                        format!("{} items", fv.entries.len())
                    } else {
                        format!("{} 项", fv.entries.len())
                    }
                }
            }
        };
        // §5.12：多选时把"选中了多少"写在左边，否则用户按 Delete 之前
        // 根本不知道会删掉 1 个还是 20 个。单项不写 —— 那一格本来就有描边。
        let left = if fv.sel.count() > 1 {
            if crate::i18n::is_en() {
                format!("{} selected · {left}", fv.sel.count())
            } else {
                format!("已选 {} 项 · {left}", fv.sel.count())
            }
        } else {
            left
        };
        let left_rgb = if fv.error.is_some() { color::danger_text() } else { color::text_faint() };
        draw_text(tr, buf, w, h, (status.x + theme::size::px(theme::size::TIGHT)) as f32, tr.vcenter(status.y as f32, status.h as f32, font::LABEL), &left, font::LABEL, left_rgb, 0.9);
        // 右侧：**可点击的面包屑**（整条路径不再是一串只能看的字）。
        // 只保留能放下的末几段：从右侧往左累加宽度，放不下就停，并在前面补一个"…"。
        let segs = crumbs(fv.cwd);
        let sep_w = tr.measure(" › ", font::LABEL);
        let budget = (status.w / 2) as f32;
        let mut used = 0.0f32;
        let mut keep: Vec<usize> = Vec::new();
        for (i, (name, _)) in segs.iter().enumerate().rev() {
            let wseg = tr.measure(name, font::LABEL) + if keep.is_empty() { 0.0 } else { sep_w };
            if used + wseg > budget {
                break;
            }
            used += wseg;
            keep.push(i);
        }
        keep.reverse();
        let mut x = (status.x + status.w - 12) as f32 - used;
        for (n, &i) in keep.iter().enumerate() {
            let (name, path) = &segs[i];
            if n > 0 {
                draw_text(tr, buf, w, h, x, tr.vcenter(status.y as f32, status.h as f32, font::LABEL), " › ", font::LABEL, color::text_faint(), 0.7);
                x += sep_w;
            }
            let last = i + 1 == segs.len();
            let wname = tr.measure(name, font::LABEL);
            // 末段（当前目录）用主色强调，其余是次要色
            let rgb = if last { color::text_dim() } else { color::text_faint() };
            draw_text(tr, buf, w, h, x, tr.vcenter(status.y as f32, status.h as f32, font::LABEL), name, font::LABEL, rgb, if last { 0.95 } else { 0.9 });
            crumb_hits.push((
                Rect { x: x as i32, y: status.y, w: wname.ceil() as i32, h: status.h },
                path.clone(),
            ));
            x += wname;
        }

    }
}

/// 图标网格：图标 + 标签（无卡片外框——"框里再放块"是廉价感的来源之一）。
/// 行列数按可用空间自适应，把窗口填满，不留下大片死灰。返回实际画出的项数。
pub(crate) const GRID_ICON: i32 = 62;
pub(crate) const GRID_CELL_W: i32 = 108;
pub(crate) const GRID_CELL_H: i32 = 90;
pub(crate) const GRID_GAP_X: i32 = 2;
pub(crate) const GRID_GAP_Y: i32 = 6;
pub(crate) const GRID_PAD: i32 = 8;

/// 图标网格的几何。渲染与键盘导航**共用同一份计算** —— 否则"方向键移动几列"
/// 和"画出来几列"迟早会对不上（两处各写一套几何是这类 bug 的温床）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridLayout {
    pub cols: usize,
    pub rows: usize,
    pub cell_w: i32,
    pub cell_h: i32,
    /// 网格左上角
    pub ox: i32,
    pub oy: i32,
}

impl GridLayout {
    /// 一屏能放多少条
    pub fn page_size(&self) -> usize {
        self.cols * self.rows
    }

    /// 第 `i` 个格子（`i` 为页内序号）的矩形
    pub fn cell(&self, i: usize) -> Rect {
        let col = (i % self.cols.max(1)) as i32;
        let row = (i / self.cols.max(1)) as i32;
        Rect {
            x: self.ox + col * (GRID_CELL_W + GRID_GAP_X),
            y: self.oy + row * (GRID_CELL_H + GRID_GAP_Y),
            w: GRID_CELL_W,
            h: GRID_CELL_H,
        }
    }
}

/// 文件窗口的网格区（= 内容面，去掉侧栏与状态条）。
/// main.rs 的键盘导航要拿它算页大小，所以必须与绘制共用。
/// Finder 侧栏宽度。绘制、网格布局、键盘翻页必须共用这一份，
/// 否则"看得见的区域"和"能选中的区域"会错位。
pub fn files_sidebar_w(win: Rect) -> i32 {
    theme::size::px(metric::FILES_SIDEBAR_W).min(win.w / 2)
}

/// 文件窗口右侧内容面的纸面区域（不含 Finder 工具栏和底部状态条）。
///
/// 键盘导航按这个矩形算每页可见多少项；绘制网格也用它。侧栏通顶后，
/// 内容不再从整窗 titlebar 下方开始，而是从右侧工具栏下方开始。
pub fn files_grid_rect(win: Rect) -> Rect {
    let toolbar_h = theme::size::px(metric::FILE_TOOLBAR_H);
    let status_h = theme::size::px(metric::FILE_STATUS_H);
    let x0 = win.x + files_sidebar_w(win);
    Rect {
        x: x0,
        y: win.y + toolbar_h,
        w: (win.x + win.w - x0).max(0),
        h: (win.h - toolbar_h - status_h).max(0),
    }
}

/// 终端窗口里能放下的列/行数。
///
/// 渲染与"同步给 PTY 的 winsize"必须用**同一个**结果 —— 否则 `vim` 会按
/// 一个尺寸排版、而画面按另一个尺寸裁剪，出现谁也说不清的对不齐。
pub fn term_grid_size(win: Rect, cell_w: f32, cell_h: f32) -> (usize, usize) {
    let r = term_content_rect(win);
    let cols = (r.w as f32 / cell_w.max(1.0)).floor().max(1.0) as usize;
    let rows = (r.h as f32 / cell_h.max(1.0)).floor().max(1.0) as usize;
    (cols, rows)
}

/// 终端内容区（窗口体去掉标题栏与内边距）。
pub fn term_content_rect(win: Rect) -> Rect {
    let pad = 8;
    Rect {
        x: win.x + 1 + pad,
        y: win.y + metric::TITLE_H + 1 + pad,
        w: (win.w - 2 - pad * 2).max(1),
        h: (win.h - metric::TITLE_H - 2 - pad * 2).max(1),
    }
}

/// 终端底色（两种主题都用深底，理由见 `term::ansi_rgb` 的注释）。
pub(crate) const TERM_BG: [u8; 3] = [18, 20, 26];

/// 计算网格布局；空间不足时返回 0 列（调用方据此不画任何格子）。
pub fn grid_layout(area: Rect) -> GridLayout {
    let mut g = GridLayout { cols: 0, rows: 0, cell_w: GRID_CELL_W, cell_h: GRID_CELL_H, ox: area.x, oy: area.y };
    let avail_w = area.w - GRID_PAD * 2;
    let avail_h = area.h - GRID_PAD * 2;
    if avail_w < GRID_CELL_W || avail_h < GRID_CELL_H {
        return g;
    }
    g.cols = (avail_w / (GRID_CELL_W + GRID_GAP_X)).clamp(1, 5) as usize;
    g.rows = (avail_h / (GRID_CELL_H + GRID_GAP_Y)).clamp(1, 5) as usize;
    let grid_w = g.cols as i32 * GRID_CELL_W + (g.cols as i32 - 1) * GRID_GAP_X;
    let grid_h = g.rows as i32 * GRID_CELL_H + (g.rows as i32 - 1) * GRID_GAP_Y;
    g.ox = area.x + (area.w - grid_w) / 2;
    g.oy = area.y + (area.h - grid_h) / 2;
    g
}

/// 让 `selected` 落在以 `scroll` 为首页的可视范围内，返回修正后的 `scroll`。
///
/// 纯函数：方向键移动、翻页、Home/End 之后都过它归一化，
/// 保证"选中项永远可见"这条规则只有一处实现（也便于单测）。
pub fn scroll_to_show(selected: usize, scroll: usize, per_page: usize) -> usize {
    if per_page == 0 {
        return 0;
    }
    if selected < scroll {
        selected
    } else if selected >= scroll + per_page {
        selected + 1 - per_page
    } else {
        scroll
    }
}

/// 文件名网格：图标 + 标签（无卡片外框——"框里再放个块"是廉价感的来源之一）。
/// 从 `scroll` 开始铺满可视页，返回实际画出的项数。
pub fn draw_icon_grid(buf: &mut [u32], w: usize, h: usize, area: Rect, win: Rect, mouse: (f32, f32), tr: Option<&TextRenderer>, entries: &[FsEntry], sel: &crate::sel::Selection, scroll: usize, cells: &mut Vec<(Rect, usize)>) -> usize {
    let Some(tr) = tr else { return 0 };
    let g = grid_layout(area);
    let per_page = g.page_size();
    if per_page == 0 {
        return 0;
    }
    // 只铺可视页：从 scroll 开始，画满一页为止
    let start = scroll.min(entries.len());
    let end = (start + per_page).min(entries.len());

    for (slot, i) in (start..end).enumerate() {
        let cell = g.cell(slot);
        let is_sel = sel.is_selected(i);
        // 光标是"当前这一格"，多选的其余项只是被圈住 —— 两者画得**不一样**：
        // 光标带描边（键盘下一步落在哪），被圈的只有底色（其中哪些会被批量操作）。
        // 画成一样的话，按 Delete 之前用户分不清"会删掉 1 个还是 5 个"。
        let is_cursor = sel.cursor() == Some(i);
        let hovered = cell.contains(mouse.0, mouse.1);
        // 记下命中区：main.rs 的点击处理据此判断"点了哪个条目"
        cells.push((cell, i));
        // 选中比 hover 更"实"：底色 + 描边都用强调色，一眼区分"只是路过"和"已选中"
        if is_sel {
            fill_clipped(
                buf, w, h, cell, win, radius::LG, color::accent(),
                if is_cursor { 0.20 } else { 0.12 },
            );
            if is_cursor {
                rounded_outline(buf, w, h, cell, radius::LG, color::accent(), 0.55);
            }
        } else if hovered {
            fill_clipped(buf, w, h, cell, win, radius::LG, color::hairline(), state::hover());
        }
        let icon_x = cell.x + (GRID_CELL_W - GRID_ICON) / 2;
        let icon_y = cell.y + 6;
        if entries[i].is_dir {
            draw_folder_icon(buf, w, h, icon_x, icon_y, GRID_ICON);
        } else {
            draw_file_icon(buf, w, h, icon_x, icon_y, GRID_ICON);
        }

        let label_y = icon_y + GRID_ICON + 4;
        let shown = ellipsize(tr, &entries[i].name, font::CAPTION, (GRID_CELL_W - 10) as f32);
        let lw = tr.measure(&shown, font::CAPTION);
        draw_text(
            tr, buf, w, h,
            cell.x as f32 + (GRID_CELL_W as f32 - lw) / 2.0,
            tr.vcenter(label_y as f32, theme::size::px(15) as f32, font::CAPTION),
            &shown, font::CAPTION,
            if is_sel || hovered { color::text() } else { color::text_dim() },
            if is_sel { 1.0 } else if hovered { 0.98 } else { 0.94 },
        );
    }

    // 细滚动条：内容超过一页时出现。位置即"看到哪儿了"——
    // 没有它用户不知道下面还有东西（此前状态栏只写「显示 N」，等于让用户自己猜）。
    if entries.len() > per_page && area.h > 60 {
        let track_h = area.h - 26;
        let thumb_h = ((track_h as usize * per_page / entries.len()) as i32).max(20);
        let max_scroll = entries.len() - per_page;
        let t = if max_scroll == 0 { 0.0 } else { scroll as f32 / max_scroll as f32 };
        let ty = area.y + 13 + ((track_h - thumb_h) as f32 * t) as i32;
        let x = area.x + area.w - 6;
        rounded_rect(buf, w, h, Rect { x, y: area.y + 13, w: 3, h: track_h }, 1.5, color::hairline(), 0.07);
        rounded_rect(buf, w, h, Rect { x, y: ty, w: 3, h: thumb_h }, 1.5, color::hairline(), 0.26);
    }
    end - start
}

/// 文本预览窗口：行号栏 + 内容行。
///
/// 网页窗口的**正文区**：扣掉标题栏、地址栏（34px）、状态行（有才扣）。
///
/// 抽出来是给鼠标点链接用的 —— 点击处不能再抄一遍 34/18/2 这些数字，
/// 否则改一次地址栏高度，键盘与鼠标就认两个不同的正文区，点空一行。
/// 只做换算、不画东西，也不读 `Renderer`，所以可以脱离绘制帧单测。
pub fn browser_body_rect(win: Rect, has_status: bool) -> Rect {
    let content = Rect {
        x: win.x + 1,
        y: win.y + metric::TITLE_H + 1,
        w: win.w - 2,
        h: win.h - metric::TITLE_H - 2,
    };
    let bar_h = theme::size::px(34);
    let status_h = if has_status { theme::size::px(18) + 2 } else { 0 };
    let y = content.y + bar_h + 2 + status_h;
    Rect {
        x: content.x,
        y,
        w: content.w,
        h: (content.y + content.h - y).max(0),
    }
}

/// 正文里**第几个可见槽位**被点中 —— 与 `draw_preview_content` 的"顶距 8px、行高 18px"同一套。
///
/// 返回的是 `PreviewData::lines` 的**下标**（已加上滚动起点），不是槽位：
/// 调用方拿它直接查 `line_url`，不用再算一次偏移。点在正文外/顶边留白里返回 `None`。
pub fn preview_line_at(body: Rect, start: usize, visible: usize, p: (f32, f32)) -> Option<usize> {
    const LINE_H: i32 = 18;
    if !body.contains(p.0, p.1) {
        return None;
    }
    let top = body.y + 8;
    let py = p.1 as i32;
    if py < top {
        return None;
    }
    let slot = (py - top) / LINE_H;
    if slot < 0 || slot as usize >= visible {
        return None;
    }
    let line = start + slot as usize;
    Some(line)
}

/// 网页窗口的头顶：地址栏（`Ctrl+L` 后可编辑）+ 状态行（加载中 / 失败原因）。
///
/// 返回**正文区** —— 扣掉地址栏与状态行之后剩下的部分。地址栏高度写死 34px
/// 而不是跟着字号算：它是固定家具，跟着换主题跳动会让同一个窗口的布局乱晃。
fn draw_browser_head(buf: &mut [u32], w: usize, h: usize, r: Rect, b: &crate::app_browser::BrowserState, tr: &TextRenderer) -> Rect {
    let lang = crate::i18n::lang();
    let bar_h = theme::size::px(34);
    fill_clipped(buf, w, h, Rect { x: r.x, y: r.y, w: r.w, h: bar_h }, r, radius::LG, color::inset(), 0.62);
    // 可后退/可前进各画一个箭头；没有历史就不画 —— 画个按了没反应的灰箭头更糟
    let mut marks = String::new();
    if !b.back.is_empty() {
        marks.push('←');
    }
    if !b.fwd.is_empty() {
        marks.push('→');
    }
    let mw = if marks.is_empty() { 0.0 } else { tr.measure(&marks, font::CAPTION) + theme::size::px(10) as f32 };
    let inner_w = (r.w - theme::size::px(24)) as f32;
    let hint = if b.url.is_empty() {
        crate::i18n::pick(lang, "按 Ctrl+L 输入网址", "Ctrl+L to type a URL").to_string()
    } else if b.editing {
        // 光标：竖线贴在这一行文字末尾，而不是把整段选中 —— 用户多半想接着改
        format!("{}▏", b.url)
    } else {
        b.url.clone()
    };
    // 超长时保留**头 24 + 尾 40**：域名在前、页面路径在后，两头都比中间有用
    let shown = if tr.measure(&hint, font::BODY) > inner_w - mw {
        let n = hint.chars().count();
        let tail_n = n.saturating_sub(64);
        let head: String = hint.chars().take(24).collect();
        let tail: String = hint.chars().skip(n - tail_n.min(n - 24)).collect();
        format!("{head}…{tail}")
    } else {
        hint
    };
    let ink = if b.editing { color::text() } else { color::text_dim() };
    let ty = (r.y + (bar_h - theme::size::px(18)) / 2) as f32;
    draw_text(tr, buf, w, h, (r.x + theme::size::px(12)) as f32, ty, &shown, font::BODY, ink, 0.96);
    if !marks.is_empty() {
        draw_text(tr, buf, w, h, (r.x + r.w) as f32 - mw, ty, &marks, font::CAPTION, color::text_faint(), 0.9);
    }
    let mut y = r.y + bar_h + 2;
    if b.status.is_empty() {
        return Rect { x: r.x, y, w: r.w, h: r.y + r.h - y };
    }
    // 失败/加载说明留在窗口里，而不是只发一条三秒就消失的通知 ——
    // 用户回头再看时，窗口本身必须还能说清"这页为什么还是旧的"
    let msg = ellipsize(tr, &b.status, font::CAPTION, inner_w);
    draw_text(tr, buf, w, h, (r.x + theme::size::px(12)) as f32, (y + 2) as f32, &msg, font::CAPTION, color::danger_text(), 0.95);
    y += theme::size::px(18);
    Rect { x: r.x, y: y + 2, w: r.w, h: (r.y + r.h - y - 2).max(theme::size::px(20)) }
}

/// 出错时**在窗口内显示原因**（而不是空白）—— "打不开"和"文件是空的"必须能区分，
/// 否则用户只会看到一个空窗口，不知道该重试还是该换个文件。
#[allow(clippy::too_many_arguments)]
pub fn draw_preview_content(buf: &mut [u32], w: usize, h: usize, r: Rect, data: Option<&PreviewData>, browser: Option<&crate::app_browser::BrowserState>, tr: Option<&TextRenderer>) {
    // §3.5：本函数的文案双语
    let lang = crate::i18n::lang();
    const LINE_H: i32 = 18;
    const GUTTER_W: i32 = 52;
    fill_clipped(buf, w, h, r, r, radius::LG, color::surface_2(), 0.42);
    let Some(tr) = tr else { return };
    // 网页窗口：地址栏与状态行占掉顶部，正文区下移，并且**不要行号栏** ——
    // 网页正文已经按宽度折好行，行号既不指向源文件也不指向页面，留着只是噪音。
    let (r, gutter) = match browser {
        Some(b) => (draw_browser_head(buf, w, h, r, b, tr), 0),
        None => (r, GUTTER_W),
    };

    let Some(d) = data else {
        draw_text(tr, buf, w, h, (r.x + theme::size::px(theme::size::INSET_SM)) as f32, (r.y + 14) as f32, crate::i18n::pick(lang, "（无内容）", "(empty)"), font::BODY, color::text_faint(), 0.9);
        return;
    };

    if let Some(err) = &d.error {
        draw_text(tr, buf, w, h, (r.x + theme::size::px(theme::size::INSET_SM)) as f32, (r.y + 14) as f32, crate::i18n::pick(lang, "无法预览", "Cannot preview"), font::BODY, color::danger_text(), 0.95);
        // §3.5：错误原因来自数据层的枚举，文案在这里按语言渲染
        let msg = crate::draw::preview_error_text(crate::i18n::lang(), err);
        draw_text(tr, buf, w, h, (r.x + theme::size::px(theme::size::INSET_SM)) as f32, (r.y + 40) as f32, &msg, font::CAPTION, color::text_dim(), 0.9);
        return;
    }

    let max_lines = preview_visible_lines(r);
    // 滚动偏移在这里**只读地**夹取：窗口缩放后原偏移可能越界，
    // 而渲染函数拿的是 `&PreviewData`，不该改状态（状态由主循环改）
    let total = d.lines.len();
    let max_off = total.saturating_sub(max_lines);
    let start = d.scroll.offset().min(max_off);
    let end = (start + max_lines).min(total);

    // 行号栏（网页窗口 gutter == 0，整栏连同分隔线一起省掉）
    if gutter > 0 {
        fill_clipped(buf, w, h, Rect { x: r.x, y: r.y, w: gutter, h: r.h }, r, radius::LG, color::inset(), 0.5);
        fill_rect(buf, w, h, Rect { x: r.x + gutter, y: r.y + 1, w: 1, h: r.h - 2 }, color::hairline(), 0.08);
    }

    let focus_line = browser.and_then(|b| b.focus_line());
    for (slot, i) in (start..end).enumerate() {
        let ly = (r.y + 8 + slot as i32 * LINE_H) as f32;
        // 行号用**真实行号**（滚动后仍与源文件一一对应）
        if gutter > 0 {
            let num = format!("{}", i + 1);
            let nw = tr.measure(&num, font::LABEL);
            draw_text(tr, buf, w, h, (r.x + gutter - 10) as f32 - nw, ly, &num, font::LABEL, color::text_faint(), 0.7);
        }
        // 预览不换行：行号必须与源文件行号一一对应，换行会打乱这个对应关系
        let shown = ellipsize(tr, &d.lines[i], font::LABEL, (r.w - gutter - 20) as f32);
        // 链接行：整行强调色 + 聚焦行再加一道底纹。**不用下划线** ——
        // 底色上一根细线在 1px 网格里经常断成一格一格的虚线，看起来像渲染坏了。
        let is_link = browser.and_then(|b| b.line_url(i)).is_some();
        let ink = if focus_line == Some(i) {
            color::accent_strong()
        } else if is_link {
            color::accent()
        } else {
            color::text()
        };
        if focus_line == Some(i) {
            fill_rect(
                buf,
                w,
                h,
                Rect { x: r.x + gutter + 4, y: ly as i32 - 3, w: r.w - gutter - 12, h: LINE_H },
                color::accent(),
                0.12,
            );
        }
        draw_text(tr, buf, w, h, (r.x + gutter + 10) as f32, ly, &shown, font::LABEL, ink, 0.92);
    }

    // 三种情况都要给提示：向上滚过、还有下文、**文件被截断**
    if start > 0 || end < total || d.truncated {
        let msg = if total == 0 {
            crate::i18n::pick(lang, "… 空文件", "… empty file").to_string()
        } else if d.truncated {
            // 截断时 "共 N 行" 是**已载入的**行数，不是文件的真实行数 ——
            // 不加这句，用户会以为文件就这么长（改滚动时差点丢掉这个区分）
            if crate::i18n::is_en() {
                format!(
                    "… lines {}-{} / {total} loaded (file too long, not fully loaded)",
                    start + 1,
                    end
                )
            } else {
                format!(
                    "… 第 {}-{} 行 / 已载入 {total} 行（文件过长，未全部载入）",
                    start + 1,
                    end
                )
            }
        } else {
            if crate::i18n::is_en() {
            format!("… lines {}-{} / {total} total", start + 1, end)
        } else {
            format!("… 第 {}-{} 行 / 共 {total} 行", start + 1, end)
        }
        };
        draw_text(tr, buf, w, h, (r.x + gutter + 10) as f32, (r.y + r.h - 24) as f32, &msg, font::LABEL, color::text_faint(), 0.85);
    }

    // 右下角显示完整路径：标题栏只放得下文件名，"这文件到底在哪"是打开后第一个疑问
    let pw = tr.measure(&d.path, font::LABEL);
    let px = (r.x + r.w - 12) as f32 - pw;
    if px > (r.x + gutter + 10) as f32 {
        draw_text(tr, buf, w, h, px, (r.y + r.h - 24) as f32, &d.path, font::LABEL, color::text_faint(), 0.8);
    }
}

/// Wayland 客户端窗口：把客户端提供的 RGBA 像素画进内容区。
///
/// **不缩放**：客户端的 buffer 多大就画多大，超出窗口的裁掉，小于窗口的露底色
/// —— 拉伸会让客户端以为自己的尺寸判断是对的，而"窗口比 buffer 小"恰恰是
/// 合成器应该让客户端通过 configure 事件知道的事，不是靠悄悄变形来遮掩。
///
/// alpha 走 `blend_pixel`：客户端可以画半透明（ARGB8888），XRGB 的 alpha 恒 255。
/// framebuffer 越界由 `blend_pixel` 的 `idx >= buf.len()` 兜底（窗口贴边时 dy/dx
/// 可能算出负数行，先在循环里裁掉）。
pub fn draw_wayland_content(
    buf: &mut [u32],
    w: usize,
    h: usize,
    clip: Rect,
    surface: Option<&WaylandSurface>,
) {
    fill_clipped(buf, w, h, clip, clip, radius::LG, color::surface_1(), 0.96);
    let Some(s) = surface else { return };
    let need = (s.width as usize) * (s.height as usize) * 4;
    if s.width == 0 || s.height == 0 || s.pixels.len() < need {
        return; // 没内容或数据不完整：露底色（Pending pool 的 commit 也走这里）
    }
    for row in 0..s.height as i64 {
        let dy = clip.y as i64 + row;
        if dy < clip.y as i64 || dy >= clip.y as i64 + clip.h as i64 {
            continue;
        }
        for col in 0..s.width as i64 {
            let dx = clip.x as i64 + col;
            if dx < clip.x as i64 || dx >= clip.x as i64 + clip.w as i64 {
                continue;
            }
            let p = (row as usize * s.width as usize + col as usize) * 4;
            let rgb = [s.pixels[p], s.pixels[p + 1], s.pixels[p + 2]];
            let a = s.pixels[p + 3] as f32 / 255.0;
            blend_pixel(buf, dy as usize * w + dx as usize, rgb, a);
        }
    }
}

