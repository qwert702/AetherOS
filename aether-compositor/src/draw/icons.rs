//! 图标与光标：应用图标、窗口标题栏符号、箭头/灯形、文件夹/文件图标、鼠标光标。
use super::*;

/// 超椭圆（squircle）对单个点的覆盖率。
///
/// `n=4.2` 接近 Apple 图标的连续曲率：四角比普通圆角更"收"，中段更饱满。
/// 返回 0..1 的抗锯齿覆盖率；`tile` 是图标外接矩形。
fn squircle_cov(tile: Rect, x: f32, y: f32, n: f32) -> f32 {
    let hw = tile.w as f32 / 2.0;
    let hh = tile.h as f32 / 2.0;
    if hw <= 0.0 || hh <= 0.0 {
        return 0.0;
    }
    let nx = (x - (tile.x as f32 + hw)) / hw;
    let ny = (y - (tile.y as f32 + hh)) / hh;
    let q = (nx.abs().powf(n) + ny.abs().powf(n)).powf(1.0 / n);
    // 把无量纲 q 换算成近似像素距离：边界在 q=1。
    let d = (q - 1.0) * hw.min(hh);
    (0.5 - d).clamp(0.0, 1.0)
}

fn three_stop(t: f32, top: [u8; 3], mid: [u8; 3], bottom: [u8; 3]) -> [u8; 3] {
    if t < 0.5 {
        mix(top, mid, (t * 2.0).clamp(0.0, 1.0))
    } else {
        mix(mid, bottom, ((t - 0.5) * 2.0).clamp(0.0, 1.0))
    }
}

/// 超椭圆底座：三段渐变 + 顶部镜面高光 + 底部内阴影。
fn fill_squircle_gradient(
    buf: &mut [u32],
    w: usize,
    h: usize,
    tile: Rect,
    top: [u8; 3],
    mid: [u8; 3],
    bottom: [u8; 3],
) {
    let n = 4.2;
    for y in tile.y - 1..tile.y + tile.h + 1 {
        for x in tile.x - 1..tile.x + tile.w + 1 {
            if x < 0 || y < 0 || x as usize >= w || y as usize >= h {
                continue;
            }
            let cov = squircle_cov(tile, x as f32 + 0.5, y as f32 + 0.5, n);
            if cov <= 0.0 {
                continue;
            }
            let t = ((y - tile.y) as f32 + 0.5) / tile.h.max(1) as f32;
            let mut c = three_stop(t, top, mid, bottom);
            // 上半部镜面：不是一整块白，而是随高度衰减的柔光
            if t < 0.52 {
                let gloss = ((0.52 - t) / 0.52).powf(2.2) * 0.10;
                c = mix(c, [255, 255, 255], gloss);
            }
            // 下半部环境遮蔽：让图标"坐"在光里，而不是悬浮贴纸
            if t > 0.55 {
                let shade = ((t - 0.55) / 0.45).powf(2.0) * 0.08;
                c = mix(c, [0, 0, 0], shade);
            }
            blend_pixel(buf, y as usize * w + x as usize, c, cov);
        }
    }
}

/// 图标外沿：上亮下暗的一圈内斜面 + 外侧暗边。
fn squircle_rim(buf: &mut [u32], w: usize, h: usize, tile: Rect) {
    let n = 4.2;
    let hw = tile.w as f32 / 2.0;
    let hh = tile.h as f32 / 2.0;
    for y in tile.y - 1..tile.y + tile.h + 1 {
        for x in tile.x - 1..tile.x + tile.w + 1 {
            if x < 0 || y < 0 || x as usize >= w || y as usize >= h {
                continue;
            }
            let nx = (x as f32 + 0.5 - (tile.x as f32 + hw)) / hw;
            let ny = (y as f32 + 0.5 - (tile.y as f32 + hh)) / hh;
            let q = (nx.abs().powf(n) + ny.abs().powf(n)).powf(1.0 / n);
            // 内斜面：q≈0.955 一带，上方白、下方黑
            if q > 0.90 && q <= 1.02 {
                let ring = (1.0 - ((q - 0.955).abs() / 0.065)).clamp(0.0, 1.0);
                let c = if ny < 0.0 { [255, 255, 255] } else { [0, 0, 0] };
                let a = ring * if ny < 0.0 { 0.18 } else { 0.14 };
                blend_pixel(buf, y as usize * w + x as usize, c, a);
            }
            // 外侧暗边只做 1px 的"切边"，不能再重：48px 图标上 0.24 的纯黑边
            // 会变成卡通贴纸的黑描边。
            if q > 1.00 && q <= 1.05 {
                blend_pixel(buf, y as usize * w + x as usize, [0, 0, 0], 0.09);
            }
        }
    }
}

fn squircle_shadow(buf: &mut [u32], w: usize, h: usize, tile: Rect, strength: f32) {
    for (spread, alpha) in [(1, 0.20), (2, 0.12), (4, 0.06)] {
        let sh = Rect {
            x: tile.x - spread,
            y: tile.y + 2 + spread,
            w: tile.w + spread * 2,
            h: tile.h + spread * 2,
        };
        let n = 4.2;
        for y in sh.y..sh.y + sh.h {
            for x in sh.x..sh.x + sh.w {
                if x < 0 || y < 0 || x as usize >= w || y as usize >= h {
                    continue;
                }
                let cov = squircle_cov(sh, x as f32 + 0.5, y as f32 + 0.5, n);
                if cov > 0.0 {
                    blend_pixel(buf, y as usize * w + x as usize, [0, 0, 0], alpha * cov * strength);
                }
            }
        }
    }
}

/// 抗锯齿多边形填充：点集按 2×2 子采样算覆盖率。
///
/// 为 compass 指针、齿轮齿、音符横梁这类"不是矩形"的形状准备。
fn fill_polygon(buf: &mut [u32], w: usize, h: usize, pts: &[(f32, f32)], rgb: [u8; 3], alpha: f32) {
    if pts.len() < 3 {
        return;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(x, y) in pts {
        x0 = x0.min(x);
        y0 = y0.min(y);
        x1 = x1.max(x);
        y1 = y1.max(y);
    }
    let ix0 = (x0.floor() as i32 - 1).max(0);
    let iy0 = (y0.floor() as i32 - 1).max(0);
    let ix1 = (x1.ceil() as i32 + 1).min(w as i32 - 1);
    let iy1 = (y1.ceil() as i32 + 1).min(h as i32 - 1);
    let inside = |px: f32, py: f32| -> bool {
        let mut c = false;
        let mut j = pts.len() - 1;
        for i in 0..pts.len() {
            let (xi, yi) = pts[i];
            let (xj, yj) = pts[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                c = !c;
            }
            j = i;
        }
        c
    };
    for y in iy0..=iy1 {
        for x in ix0..=ix1 {
            let mut cov = 0.0;
            for sy in [0.25f32, 0.75] {
                for sx in [0.25f32, 0.75] {
                    if inside(x as f32 + sx, y as f32 + sy) {
                        cov += 0.25;
                    }
                }
            }
            if cov > 0.0 {
                blend_pixel(buf, y as usize * w + x as usize, rgb, alpha * cov);
            }
        }
    }
}

/// 画一个应用图标：超椭圆底座 + 玻璃层次 + 有体积的 glyph。
///
/// **Dock 与桌面图标共用这一个函数** —— 两处各画一套必然会走形，而且改一处忘另一处。
///
/// - `idx`：内建序号（0 文件 / 1 终端 / 2 浏览器 / 3 音乐 / 4 设置）
/// - `installed`：已装应用（青绿底座，与内建一眼可分）
/// - `installer`：安装向导（琥珀警示色）
/// - `running`：窗口已打开（底部圆点由 Dock 画，这里只加极轻的强调色）
#[allow(clippy::too_many_arguments)]
pub fn draw_app_icon(
    buf: &mut [u32],
    w: usize,
    h: usize,
    tile: Rect,
    idx: usize,
    installed: bool,
    installer: bool,
    hovered: bool,
    running: bool,
) {
    let s = tile.w as f32 / 48.0;
    let (top, mid, bottom): ([u8; 3], [u8; 3], [u8; 3]) = if installer {
        ([255, 205, 122], [239, 151, 44], [191, 94, 9])
    } else if installed {
        ([115, 224, 210], [32, 154, 152], [12, 98, 102])
    } else {
        match idx {
            0 => ([116, 194, 255], [38, 126, 235], [10, 79, 197]), // 文件：Finder 蓝
            1 => ([79, 81, 92], [34, 36, 44], [12, 13, 18]),       // 终端：石墨黑
            2 => ([105, 208, 255], [28, 141, 238], [5, 80, 188]),  // 浏览器：Safari 蓝
            3 => ([255, 128, 158], [239, 50, 103], [172, 16, 68]), // 音乐：珊瑚红
            _ => ([223, 225, 233], [156, 159, 170], [98, 101, 112]), // 设置：系统灰
        }
    };

    let px = |u: f32| tile.x + (u * s) as i32;
    let py = |u: f32| tile.y + (u * s) as i32;
    let sz = |u: f32| ((u * s).round() as i32).max(1);
    let sym = color::HIGHLIGHT;

    squircle_shadow(buf, w, h, tile, 0.28);
    fill_squircle_gradient(buf, w, h, tile, top, mid, bottom);

    // 形状的"内屏"：终端/设置这类工具类应用不是一块纯色塑料，而是一层玻璃。
    match idx {
        0 if !installer && !installed => {
            // Finder：一块干净的白文件夹，而不是"白纸 + 蓝前袋"的三层拼贴。
            // 48px 上三层结构会糊成一个白色梯形；单色剪影反而最像系统图标。
            rounded_rect(
                buf, w, h,
                Rect { x: px(12.0), y: py(14.0), w: sz(11.0), h: sz(8.0) },
                s * 2.4, [255, 255, 255], 0.88,
            );
            rounded_rect(
                buf, w, h,
                Rect { x: px(10.0), y: py(18.0), w: sz(28.0), h: sz(18.0) },
                s * 3.6, [255, 255, 255], 0.97,
            );
            // 页签与前袋之间只留一条冷色折缝：有厚度，但不重新变成两层贴纸。
            fill_rect(buf, w, h, Rect { x: px(12.0), y: py(23.5), w: sz(24.0), h: sz(1.0) }, [96, 136, 204], 0.16);
            fill_rect(buf, w, h, Rect { x: px(11.0), y: py(34.5), w: sz(26.0), h: sz(1.0) }, [40, 82, 156], 0.10);
        }
        1 if !installer && !installed => {
            // Terminal：黑玻璃面上的 `>_`，去掉内屏与三颗窗控。
            // 48px 上这些"小细节"只会糊成白点，真正可读的是两笔提示符。
            rounded_rect(buf, w, h, Rect { x: px(6.0), y: py(6.0), w: sz(36.0), h: sz(36.0) }, s * 5.0, [0, 0, 0], 0.30);
            rounded_outline(buf, w, h, Rect { x: px(6.0), y: py(6.0), w: sz(36.0), h: sz(36.0) }, s * 5.0, [255, 255, 255], 0.08);
            // `>`：两笔 3px 厚的折线，而不是一条容易糊成块的七边形。
            fill_polygon(buf, w, h, &[
                (px(12.0) as f32, py(16.5) as f32),
                (px(17.0) as f32, py(21.5) as f32),
                (px(12.0) as f32, py(26.5) as f32),
                (px(14.0) as f32, py(26.5) as f32),
                (px(19.0) as f32, py(21.5) as f32),
                (px(14.0) as f32, py(16.5) as f32),
            ], sym, 0.92);
            // 光标：一条短下划线，位置与 `>` 的基线对齐
            rounded_rect(buf, w, h, Rect { x: px(21.0), y: py(25.5), w: sz(11.0), h: sz(2.0) }, s, sym, 0.92);
            // 屏内反射：左上到右下的极轻白带
            fill_polygon(buf, w, h, &[
                (px(7.0) as f32, py(9.0) as f32),
                (px(24.0) as f32, py(9.0) as f32),
                (px(7.0) as f32, py(28.0) as f32),
                (px(7.0) as f32, py(18.0) as f32),
            ], [255, 255, 255], 0.045);
        }
        2 if !installer && !installed => {
            // Safari：罗盘。只保留一圈细白环，去掉上一版的双环与厚金属边；
            // 双环在 48px 上会读成"塑料按钮"，不是系统图标。
            rounded_rect(buf, w, h, Rect { x: px(8.0), y: py(8.0), w: sz(32.0), h: sz(32.0) }, s * 16.0, [10, 63, 148], 0.38);
            rounded_outline(buf, w, h, Rect { x: px(7.8), y: py(7.8), w: sz(32.4), h: sz(32.4) }, s * 16.2, [255, 255, 255], 0.62);
            // 四向刻度
            for (dx, dy, ww, hh) in [(23.2, 8.0, 1.0, 2.4), (23.2, 37.6, 1.0, 2.4), (8.0, 23.2, 2.4, 1.0), (37.6, 23.2, 2.4, 1.0)] {
                fill_rect(buf, w, h, Rect { x: px(dx), y: py(dy), w: sz(ww), h: sz(hh) }, sym, 0.45);
            }
            // 红针（NE）与白针（SW），比上一版收窄 1px，避免糊成箭头
            fill_polygon(buf, w, h, &[
                (px(24.0) as f32, py(23.8) as f32),
                (px(33.0) as f32, py(14.8) as f32),
                (px(26.0) as f32, py(25.6) as f32),
            ], [255, 96, 92], 0.94);
            fill_polygon(buf, w, h, &[
                (px(24.0) as f32, py(24.2) as f32),
                (px(15.0) as f32, py(33.2) as f32),
                (px(22.0) as f32, py(22.4) as f32),
            ], sym, 0.90);
            rounded_rect(buf, w, h, Rect { x: px(22.9), y: py(22.9), w: sz(2.2), h: sz(2.2) }, s * 1.1, [255, 255, 255], 0.92);
        }
        3 if !installer && !installed => {
            // Music：双音符。符梁有厚度，符头是椭圆而不是方块。
            fill_polygon(buf, w, h, &[
                (px(17.0) as f32, py(12.0) as f32),
                (px(31.5) as f32, py(9.0) as f32),
                (px(31.5) as f32, py(12.5) as f32),
                (px(17.0) as f32, py(15.5) as f32),
            ], sym, 0.95);
            fill_rect(buf, w, h, Rect { x: px(17.0), y: py(12.0), w: sz(2.6), h: sz(20.0) }, sym, 0.95);
            fill_rect(buf, w, h, Rect { x: px(28.9), y: py(9.0), w: sz(2.6), h: sz(20.0) }, sym, 0.95);
            rounded_rect(buf, w, h, Rect { x: px(13.0), y: py(27.0), w: sz(9.0), h: sz(7.0) }, s * 3.4, sym, 0.95);
            rounded_rect(buf, w, h, Rect { x: px(25.0), y: py(24.0), w: sz(9.0), h: sz(7.0) }, s * 3.4, sym, 0.95);
            // 符头的一点底部暗面
            fill_rect(buf, w, h, Rect { x: px(14.0), y: py(31.5), w: sz(7.0), h: sz(1.0) }, [0, 0, 0], 0.15);
            fill_rect(buf, w, h, Rect { x: px(26.0), y: py(28.5), w: sz(7.0), h: sz(1.0) }, [0, 0, 0], 0.15);
        }
        4 if !installer && !installed => {
            // 设置：8 齿齿轮，但收小到图标内圈，齿也变窄。
            // 上一版齿顶半径 13.6 几乎顶到边缘，48px 上像一朵白花。
            let cx = 24.0f32;
            let cy = 24.0f32;
            let apt = std::f32::consts::TAU / 8.0;
            let mut pts: Vec<(f32, f32)> = Vec::with_capacity(32);
            for i in 0..8 {
                let a = i as f32 * apt;
                for (r, off) in [(9.2, -0.10), (11.4, -0.052), (11.4, 0.052), (9.2, 0.10)] {
                    let ang = a + off;
                    pts.push((px(cx + ang.cos() * r) as f32, py(cy + ang.sin() * r) as f32));
                }
            }
            fill_polygon(buf, w, h, &pts, sym, 0.90);
            // 中心孔用底座灰透出，不再压一块 12px 的深色圆盘
            rounded_rect(buf, w, h, Rect { x: px(20.4), y: py(20.4), w: sz(7.2), h: sz(7.2) }, s * 3.6, [104, 107, 118], 0.92);
            rounded_outline(buf, w, h, Rect { x: px(20.4), y: py(20.4), w: sz(7.2), h: sz(7.2) }, s * 3.6, [255, 255, 255], 0.22);
        }
        _ => {
            // 安装向导弹头：仍是简单箭头，但加了一层柄部高光
            if installer {
                fill_rect(buf, w, h, Rect { x: px(20.0), y: py(10.0), w: sz(7.0), h: sz(13.0) }, sym, 0.92);
                fill_polygon(buf, w, h, &[
                    (px(14.0) as f32, py(21.0) as f32),
                    (px(33.0) as f32, py(21.0) as f32),
                    (px(23.5) as f32, py(32.0) as f32),
                ], sym, 0.94);
                fill_rect(buf, w, h, Rect { x: px(12.0), y: py(34.0), w: sz(23.0), h: sz(3.0) }, sym, 0.9);
            }
        }
    }

    squircle_rim(buf, w, h, tile);

    if hovered {
        // 悬停只提亮表面，不改变图标语义
        for y in tile.y..tile.y + tile.h {
            for x in tile.x..tile.x + tile.w {
                let cov = squircle_cov(tile, x as f32 + 0.5, y as f32 + 0.5, 4.2);
                if cov > 0.0 {
                    blend_pixel(buf, y as usize * w + x as usize, [255, 255, 255], 0.055 * cov);
                }
            }
        }
        rounded_outline(buf, w, h, tile, (tile.w as f32 / 4.8) + 1.0, [255, 255, 255], 0.24);
    }
    if running {
        for y in tile.y..tile.y + tile.h {
            for x in tile.x..tile.x + tile.w {
                let cov = squircle_cov(tile, x as f32 + 0.5, y as f32 + 0.5, 4.2);
                if cov > 0.0 {
                    blend_pixel(buf, y as usize * w + x as usize, color::accent(), 0.05 * cov);
                }
            }
        }
    }
}

/// Windows 标题栏按钮的几何符号。
///
/// `kind`：0 = 最小化（横线）/ 1 = 最大化（方框）/ 2 = 关闭（叉）。
/// 全部用 1px 细线画 —— Windows 的这三个符号就是细线，用粗块会立刻变成"另一个系统"。
pub fn caption_glyph(buf: &mut [u32], w: usize, h: usize, r: Rect, kind: u8, rgb: [u8; 3], alpha: f32) {
    let cx = r.x + r.w / 2;
    let cy = r.y + r.h / 2;
    match kind {
        // 最小化：一条横线
        0 => fill_rect(buf, w, h, Rect { x: cx - 5, y: cy, w: 10, h: 1 }, rgb, alpha),
        // 最大化：1px 方框（四条边分别画，圆角函数画不出这种硬边）
        1 => {
            fill_rect(buf, w, h, Rect { x: cx - 5, y: cy - 5, w: 11, h: 1 }, rgb, alpha);
            fill_rect(buf, w, h, Rect { x: cx - 5, y: cy + 5, w: 11, h: 1 }, rgb, alpha);
            fill_rect(buf, w, h, Rect { x: cx - 5, y: cy - 5, w: 1, h: 11 }, rgb, alpha);
            fill_rect(buf, w, h, Rect { x: cx + 5, y: cy - 5, w: 1, h: 11 }, rgb, alpha);
        }
        // 关闭：两条 1px 对角线
        _ => {
            for k in -5..=5 {
                fill_rect(buf, w, h, Rect { x: cx + k, y: cy + k, w: 1, h: 1 }, rgb, alpha);
                fill_rect(buf, w, h, Rect { x: cx + k, y: cy - k, w: 1, h: 1 }, rgb, alpha);
            }
        }
    }
}

/// 三角箭头（上一个/下一个）：按列扫描填充，纯几何不依赖字体字形。
/// `dir` = -1 左指 / +1 右指；`cx` 为三角尖端所在列。
pub fn arrow_glyph(buf: &mut [u32], w: usize, h: usize, cx: i32, cy: i32, size: i32, dir: i32, rgb: [u8; 3], alpha: f32) {
    for k in 0..size {
        let hh = size - k;
        let x = if dir > 0 { cx - k } else { cx + k };
        fill_rect(buf, w, h, Rect { x, y: cy - hh, w: 1, h: hh * 2 + 1 }, rgb, alpha);
    }
}

/// 细雪佛龙（Finder 工具栏的返回/前进）。
///
/// 播放器用实心三角是对的，但文件管理器的"上一级/下一级"在 macOS 里是
/// 两条 1px 斜线。用实心三角会读成媒体控制键。
pub fn chevron_glyph(buf: &mut [u32], w: usize, h: usize, cx: i32, cy: i32, size: i32, dir: i32, rgb: [u8; 3], alpha: f32) {
    for k in 0..=size {
        let x = cx - dir * k;
        // 1px 主线 + 侧边 0.35 的辅线，近似抗锯齿，避免斜线出现台阶
        fill_rect(buf, w, h, Rect { x, y: cy - k, w: 1, h: 1 }, rgb, alpha);
        fill_rect(buf, w, h, Rect { x, y: cy + k, w: 1, h: 1 }, rgb, alpha);
        fill_rect(buf, w, h, Rect { x: x + 1, y: cy - k, w: 1, h: 1 }, rgb, alpha * 0.35);
    }
}

/// 窗控符号（悬停时显示）：纯几何绘制，不依赖字体字形覆盖。
/// 悬停符号（macOS 红绿灯时期用）。
///
/// 2026-10-01 换成 Windows 三键（[`caption_glyph`]）后不再调用。
/// **保留一个版本周期**：用户若想换回 macOS 风格，改回一行即可；下个版本删除。
#[allow(dead_code)]
pub fn light_symbol(buf: &mut [u32], w: usize, h: usize, cx: i32, cy: i32, kind: usize) {
    const S: i32 = 2; // 半臂长 → 符号跨度 5px（10px 圆内，Step4 收细）
    // 亮色圆点上用近黑符号：对比足，又不抢红绿灯本身的颜色语义
    let rgb = [26, 27, 32];
    let alpha = 0.75;
    match kind {
        // 关闭：×
        0 => {
            for i in -S..=S {
                fill_rect(buf, w, h, Rect { x: cx + i, y: cy + i, w: 1, h: 1 }, rgb, alpha);
                fill_rect(buf, w, h, Rect { x: cx + i, y: cy - i, w: 1, h: 1 }, rgb, alpha);
            }
        }
        // 最小化：—
        1 => fill_rect(buf, w, h, Rect { x: cx - S, y: cy, w: 2 * S + 1, h: 1 }, rgb, alpha),
        // 最大化：＋（软件光栅下加号比双向箭头清晰）
        _ => {
            fill_rect(buf, w, h, Rect { x: cx - S, y: cy, w: 2 * S + 1, h: 1 }, rgb, alpha);
            fill_rect(buf, w, h, Rect { x: cx, y: cy - S, w: 1, h: 2 * S + 1 }, rgb, alpha);
        }
    }
}

/// 品牌标记：一圈轨道 + 中心四角星，单色，不靠彩色底块。
///
/// Apple 菜单栏左侧是应用身份，不是"蓝色贴纸"；这个标记可以在浅/深底上
/// 分别用 `color::text()` 或白色，保持同一形状。
pub fn draw_brand_mark(
    buf: &mut [u32],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    size: f32,
    rgb: [u8; 3],
    alpha: f32,
) {
    let r = size / 2.0;
    // 外轨道与内轨道：细，不抢菜单文字
    for rr in [r - 0.6, r * 0.68] {
        let d = rr * 2.0;
        rounded_outline(
            buf, w, h,
            Rect { x: (cx - rr).round() as i32, y: (cy - rr).round() as i32, w: d.max(1.0).round() as i32, h: d.max(1.0).round() as i32 },
            rr,
            rgb,
            if rr > r * 0.9 { alpha * 0.34 } else { alpha * 0.56 },
        );
    }
    // 四角星：长轴与短轴比 2.2，中心留一枚小核
    let long = r * 0.52;
    let waist = long * 0.28;
    fill_polygon(buf, w, h, &[
        (cx, cy - long),
        (cx + waist, cy - waist),
        (cx + long * 0.75, cy),
        (cx + waist, cy + waist),
        (cx, cy + long),
        (cx - waist, cy + waist),
        (cx - long * 0.75, cy),
        (cx - waist, cy - waist),
    ], rgb, alpha * 0.92);
    rounded_rect(buf, w, h, Rect { x: (cx - 1.0) as i32, y: (cy - 1.0) as i32, w: 2, h: 2 }, 1.0, rgb, alpha);
}

/// 设置侧栏的小图标：18px 彩色底座 + 白色符号。
///
/// macOS System Settings 的每一页都有独立彩色符号；纯文字列表是"设置文件"，
/// 不是"设置中心"。符号按页序固定，新增页时只需补一个分支。
pub fn draw_settings_page_icon(
    buf: &mut [u32],
    w: usize,
    h: usize,
    x: i32,
    y: i32,
    size: i32,
    idx: usize,
) {
    if size <= 0 {
        return;
    }
    let s = size as f32 / 18.0;
    let px = |u: f32| x + (u * s) as i32;
    let py = |u: f32| y + (u * s) as i32;
    let sz = |u: f32| ((u * s).round() as i32).max(1);
    let (top, bottom): ([u8; 3], [u8; 3]) = match idx {
        0 => ([92, 94, 104], [38, 40, 48]),   // 外观：石墨（蓝底选中行上仍能读出轮廓）
        1 => ([255, 186, 100], [226, 112, 22]),   // 时钟：橙
        2 => ([102, 210, 255], [26, 133, 212]),   // 输入：青
        3 => ([196, 150, 255], [105, 72, 206]),   // 快捷键：紫
        4 => ([255, 150, 210], [190, 58, 150]),   // AI：洋红
        5 => ([160, 180, 210], [87, 107, 145]),   // 关于：灰蓝
        6 => ([84, 198, 255], [20, 113, 190]),    // 网络：蓝
        7 => ([130, 230, 170], [24, 150, 94]),    // 应用：绿
        8 => ([110, 184, 255], [24, 106, 210]),   // 商店：蓝
        9 => ([255, 184, 130], [210, 96, 40]),    // 账户：陶土
        10 => ([120, 210, 255], [32, 128, 200]),  // 隐私：蓝
        11 => ([255, 208, 100], [200, 132, 12]),  // 工具权限：黄
        12 => ([196, 160, 255], [112, 72, 212]),  // 快照：紫
        13 => ([110, 220, 190], [24, 146, 126]),  // 更新：青绿
        14 => ([160, 180, 255], [74, 92, 210]),   // 显示：靛
        15 => ([255, 168, 168], [192, 58, 58]),   // 设备：红
        _ => ([255, 132, 132], [185, 44, 44]),    // 通知：红
    };
    // 底座：小尺寸不需要超椭圆，连续圆角即可
    gradient_tile(buf, w, Rect { x, y, w: size, h: size }, s * 4.2, top, bottom, 0.98);
    fill_rect(buf, w, h, Rect { x: px(2.0), y: py(1.0), w: sz(14.0), h: sz(1.0) }, [255, 255, 255], 0.30);
    rounded_outline(buf, w, h, Rect { x, y, w: size, h: size }, s * 4.2, [255, 255, 255], 0.16);

    let sym = color::HIGHLIGHT;
    let a = 0.94;
    match idx {
        0 => {
            // 外观：太阳（圆 + 八条短光线）
            rounded_outline(buf, w, h, Rect { x: px(6.5), y: py(6.5), w: sz(5.0), h: sz(5.0) }, s * 2.5, sym, a);
            for (dx, dy, ww, hh) in [(8.5, 2.0, 1.0, 2.0), (8.5, 14.0, 1.0, 2.0), (2.0, 8.5, 2.0, 1.0), (14.0, 8.5, 2.0, 1.0)] {
                fill_rect(buf, w, h, Rect { x: px(dx), y: py(dy), w: sz(ww), h: sz(hh) }, sym, a);
            }
        }
        1 => {
            // 时钟：表盘 + 两根指针
            rounded_outline(buf, w, h, Rect { x: px(3.0), y: py(3.0), w: sz(12.0), h: sz(12.0) }, s * 6.0, sym, a);
            fill_rect(buf, w, h, Rect { x: px(8.5), y: py(6.0), w: sz(1.0), h: sz(4.0) }, sym, a);
            fill_rect(buf, w, h, Rect { x: px(8.5), y: py(9.0), w: sz(3.0), h: sz(1.0) }, sym, a);
        }
        2 => {
            // 输入：键盘轮廓 + 三颗键帽
            rounded_rect(buf, w, h, Rect { x: px(2.0), y: py(5.0), w: sz(14.0), h: sz(8.0) }, s * 2.0, [255, 255, 255], 0.16);
            rounded_outline(buf, w, h, Rect { x: px(2.0), y: py(5.0), w: sz(14.0), h: sz(8.0) }, s * 2.0, sym, a);
            for dx in [4.0, 7.5, 11.0] {
                fill_rect(buf, w, h, Rect { x: px(dx), y: py(8.0), w: sz(1.2), h: sz(1.2) }, sym, 0.92);
            }
            fill_rect(buf, w, h, Rect { x: px(6.0), y: py(10.8), w: sz(6.0), h: sz(0.8) }, sym, 0.8);
        }
        3 => {
            // 快捷键：⌘ 的四环 + 十字
            for (dx, dy) in [(3.0, 3.0), (10.0, 3.0), (3.0, 10.0), (10.0, 10.0)] {
                rounded_outline(buf, w, h, Rect { x: px(dx), y: py(dy), w: sz(4.5), h: sz(4.5) }, s * 2.2, sym, a);
            }
            fill_rect(buf, w, h, Rect { x: px(6.0), y: py(8.4), w: sz(6.0), h: sz(1.2) }, sym, a);
            fill_rect(buf, w, h, Rect { x: px(8.4), y: py(6.0), w: sz(1.2), h: sz(6.0) }, sym, a);
        }
        4 => {
            // AI：四角星
            fill_polygon(buf, w, h, &[
                (px(9.0) as f32, py(2.0) as f32),
                (px(10.8) as f32, py(7.2) as f32),
                (px(16.0) as f32, py(9.0) as f32),
                (px(10.8) as f32, py(10.8) as f32),
                (px(9.0) as f32, py(16.0) as f32),
                (px(7.2) as f32, py(10.8) as f32),
                (px(2.0) as f32, py(9.0) as f32),
                (px(7.2) as f32, py(7.2) as f32),
            ], sym, a);
        }
        5 => {
            // 关于：i
            rounded_outline(buf, w, h, Rect { x: px(3.0), y: py(3.0), w: sz(12.0), h: sz(12.0) }, s * 6.0, sym, a);
            fill_rect(buf, w, h, Rect { x: px(8.4), y: py(5.0), w: sz(1.2), h: sz(1.2) }, sym, a);
            fill_rect(buf, w, h, Rect { x: px(8.4), y: py(7.5), w: sz(1.2), h: sz(5.0) }, sym, a);
        }
        6 => {
            // 网络：地球
            rounded_outline(buf, w, h, Rect { x: px(3.0), y: py(3.0), w: sz(12.0), h: sz(12.0) }, s * 6.0, sym, a);
            fill_rect(buf, w, h, Rect { x: px(3.0), y: py(8.4), w: sz(12.0), h: sz(1.0) }, sym, 0.7);
            fill_rect(buf, w, h, Rect { x: px(8.4), y: py(3.0), w: sz(1.0), h: sz(12.0) }, sym, 0.5);
        }
        7 => {
            // 应用：2×2 方块
            for (dx, dy) in [(3.0, 3.0), (9.5, 3.0), (3.0, 9.5), (9.5, 9.5)] {
                rounded_rect(buf, w, h, Rect { x: px(dx), y: py(dy), w: sz(5.0), h: sz(5.0) }, s * 1.2, sym, a);
            }
        }
        8 => {
            // 商店：购物袋
            fill_polygon(buf, w, h, &[
                (px(4.0) as f32, py(6.0) as f32),
                (px(14.0) as f32, py(6.0) as f32),
                (px(13.0) as f32, py(15.0) as f32),
                (px(5.0) as f32, py(15.0) as f32),
            ], sym, a);
            rounded_outline(buf, w, h, Rect { x: px(6.0), y: py(3.0), w: sz(6.0), h: sz(4.0) }, s * 2.0, sym, 0.75);
        }
        9 | 10 => {
            // 账户 / 隐私：人形
            rounded_rect(buf, w, h, Rect { x: px(6.8), y: py(3.0), w: sz(4.4), h: sz(4.4) }, s * 2.2, sym, a);
            fill_polygon(buf, w, h, &[
                (px(3.5) as f32, py(14.5) as f32),
                (px(5.0) as f32, py(9.0) as f32),
                (px(13.0) as f32, py(9.0) as f32),
                (px(14.5) as f32, py(14.5) as f32),
            ], sym, a);
        }
        11 => {
            // 工具权限：扳手（圆环 + 斜杆）
            rounded_outline(buf, w, h, Rect { x: px(3.0), y: py(3.0), w: sz(5.0), h: sz(5.0) }, s * 2.5, sym, a);
            fill_polygon(buf, w, h, &[
                (px(6.0) as f32, py(8.5) as f32),
                (px(13.5) as f32, py(3.5) as f32),
                (px(15.5) as f32, py(5.5) as f32),
                (px(8.5) as f32, py(11.0) as f32),
            ], sym, a);
        }
        12 => {
            // 快照：三层叠片
            for i in 0..3 {
                rounded_rect(buf, w, h, Rect { x: px(3.0), y: py(4.0 + i as f32 * 3.0), w: sz(12.0), h: sz(4.0) }, s * 1.8, sym, 0.52 + i as f32 * 0.12);
            }
        }
        13 => {
            // 更新：向下箭头
            fill_rect(buf, w, h, Rect { x: px(8.2), y: py(3.0), w: sz(1.6), h: sz(7.0) }, sym, a);
            fill_polygon(buf, w, h, &[
                (px(5.0) as f32, py(9.0) as f32),
                (px(13.0) as f32, py(9.0) as f32),
                (px(9.0) as f32, py(14.0) as f32),
            ], sym, a);
        }
        14 => {
            // 显示：显示器
            rounded_rect(buf, w, h, Rect { x: px(2.0), y: py(3.0), w: sz(14.0), h: sz(9.0) }, s * 1.5, sym, a);
            fill_rect(buf, w, h, Rect { x: px(8.0), y: py(12.0), w: sz(2.0), h: sz(2.0) }, sym, a);
            fill_rect(buf, w, h, Rect { x: px(5.0), y: py(14.0), w: sz(8.0), h: sz(1.2) }, sym, 0.9);
        }
        15 => {
            // 设备：硬盘
            rounded_rect(buf, w, h, Rect { x: px(2.5), y: py(5.0), w: sz(13.0), h: sz(8.0) }, s * 2.0, sym, a);
            fill_rect(buf, w, h, Rect { x: px(5.0), y: py(10.5), w: sz(4.0), h: sz(1.2) }, [120, 40, 40], 0.55);
        }
        _ => {
            // 通知：铃铛
            fill_polygon(buf, w, h, &[
                (px(5.0) as f32, py(12.0) as f32),
                (px(5.5) as f32, py(7.0) as f32),
                (px(9.0) as f32, py(4.0) as f32),
                (px(12.5) as f32, py(7.0) as f32),
                (px(13.0) as f32, py(12.0) as f32),
                (px(14.0) as f32, py(13.5) as f32),
                (px(4.0) as f32, py(13.5) as f32),
            ], sym, a);
            fill_rect(buf, w, h, Rect { x: px(7.5), y: py(14.0), w: sz(3.0), h: sz(1.2) }, sym, 0.9);
        }
    }
}

/// 文件夹图标：蓝灰渐变 + 露出的白纸 + 有厚度的前袋。
///
/// 之前是"两个圆角块叠一起"，远看就是贴纸。真正的体积来自三层：
/// 后袋（深）→ 白纸（亮）→ 前袋（带顶部高光和底部阴影）。
pub fn draw_folder_icon(buf: &mut [u32], w: usize, h: usize, x: i32, y: i32, size: i32) {
    if size <= 0 {
        return;
    }
    let s = size as f32 / 48.0;
    let px = |u: f32| x + (u * s) as i32;
    let py = |u: f32| y + (u * s) as i32;
    let sz = |u: f32| ((u * s).round() as i32).max(1);

    // 底座投影：文件夹也要"坐"在桌面上
    rounded_rect(buf, w, h, Rect { x: px(4.0), y: py(37.0), w: sz(41.0), h: sz(8.0) }, s * 5.0, [0, 0, 0], 0.14);

    // 后袋（页签 + 主体）
    rounded_rect(buf, w, h, Rect { x: px(6.0), y: py(10.0), w: sz(18.0), h: sz(8.0) }, s * 2.5, [47, 128, 205], 0.94);
    gradient_tile(
        buf, w,
        Rect { x: px(4.0), y: py(14.0), w: sz(40.0), h: sz(26.0) },
        s * 1.5,
        [92, 174, 238],
        [44, 122, 196],
        0.97,
    );

    // 白纸：两层，错开 1px，像真的有几张纸
    rounded_rect(buf, w, h, Rect { x: px(10.0), y: py(19.0), w: sz(28.0), h: sz(20.0) }, s * 1.5, [0, 0, 0], 0.10);
    rounded_rect(buf, w, h, Rect { x: px(10.0), y: py(18.0), w: sz(28.0), h: sz(20.0) }, s * 1.5, [255, 255, 255], 0.78);
    rounded_rect(buf, w, h, Rect { x: px(9.0), y: py(21.0), w: sz(30.0), h: sz(17.0) }, s * 1.8, [255, 255, 255], 0.97);
    fill_rect(buf, w, h, Rect { x: px(13.0), y: py(24.0), w: sz(19.0), h: sz(1.0) }, [150, 170, 196], 0.42);
    fill_rect(buf, w, h, Rect { x: px(13.0), y: py(27.0), w: sz(15.0), h: sz(1.0) }, [150, 170, 196], 0.30);

    // 前袋：覆盖纸张下半部，顶部一条亮边，底部一条暗边
    gradient_tile(
        buf, w,
        Rect { x: px(2.0), y: py(27.0), w: sz(44.0), h: sz(16.0) },
        s * 3.5,
        [166, 222, 255],
        [48, 139, 219],
        0.98,
    );
    // 前袋顶沿的内阴影：纸张插进去的"缝"，不是两块色块叠在一起
    fill_rect(buf, w, h, Rect { x: px(4.0), y: py(27.0), w: sz(40.0), h: sz(1.0) }, [7, 58, 112], 0.16);
    // 前袋左侧的"厚度"：不是纯色块，有一道更深的边
    fill_rect(buf, w, h, Rect { x: px(2.0), y: py(29.0), w: sz(2.0), h: sz(12.0) }, [26, 93, 167], 0.22);
    fill_rect(buf, w, h, Rect { x: px(4.0), y: py(28.0), w: sz(40.0), h: sz(1.0) }, color::HIGHLIGHT, 0.50);
    fill_rect(buf, w, h, Rect { x: px(5.0), y: py(42.0), w: sz(38.0), h: sz(1.0) }, [0, 0, 0], 0.16);
    rounded_outline(
        buf, w, h,
        Rect { x: px(2.0), y: py(27.0), w: sz(44.0), h: sz(16.0) },
        s * 3.5,
        [255, 255, 255],
        0.20,
    );
}

/// 普通文件图标：冷白纸面 + 右上折角 + 三条文字线 + 极轻的纸边阴影。
///
/// 与文件夹刻意用不同色系（文件偏中性灰、文件夹偏蓝），
/// 这样一屏几十个图标扫过去，类型是"看得出"的，不用读标签。
pub fn draw_file_icon(buf: &mut [u32], w: usize, h: usize, x: i32, y: i32, size: i32) {
    if size <= 0 {
        return;
    }
    let s = size as f32 / 48.0;
    let px = |u: f32| x + (u * s) as i32;
    let py = |u: f32| y + (u * s) as i32;
    let sz = |u: f32| ((u * s).round() as i32).max(1);

    rounded_rect(buf, w, h, Rect { x: px(8.0), y: py(40.0), w: sz(33.0), h: sz(5.0) }, s * 2.0, [0, 0, 0], 0.10);
    gradient_tile(
        buf, w,
        Rect { x: px(8.0), y: py(5.0), w: sz(32.0), h: sz(38.0) },
        s * 2.5,
        [255, 255, 255],
        [222, 226, 235],
        0.99,
    );
    // 折角：用四边形而不是圆角块，折线更像纸
    fill_polygon(buf, w, h, &[
        (px(31.0) as f32, py(5.0) as f32),
        (px(40.0) as f32, py(14.0) as f32),
        (px(31.0) as f32, py(14.0) as f32),
    ], [201, 207, 220], 0.98);
    fill_rect(buf, w, h, Rect { x: px(9.0), y: py(6.0), w: sz(20.0), h: sz(1.0) }, color::HIGHLIGHT, 0.55);
    fill_rect(buf, w, h, Rect { x: px(8.0), y: py(42.0), w: sz(32.0), h: sz(1.0) }, [0, 0, 0], 0.10);

    let line = [174, 183, 200];
    for i in 0..3 {
        let ly = py(22.0 + i as f32 * 5.0);
        let lw = sz(20.0 - i as f32 * 3.0);
        fill_rect(buf, w, h, Rect { x: px(13.0), y: ly, w: lw, h: sz(1.0) }, line, 0.52);
    }
}

// ---------------------------------------------------------------------------
// AI 指令条：悬浮胶囊（Spotlight 气质），可真实输入
// ---------------------------------------------------------------------------
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn draw_cursor(buf: &mut [u32], w: usize, h: usize, mx: f32, my: f32) {
    let (cx, cy) = (mx.round() as i32, my.round() as i32);
    let inside = |x: i32, y: i32| (0..=10).contains(&x) && y >= x && y <= 15 - x / 2;
    for dy in -1..=16 {
        for dx in -1..=11 {
            let (x, y) = (cx + dx, cy + dy);
            if x < 0 || y < 0 || x as usize >= w || y as usize >= h {
                continue;
            }
            let idx = y as usize * w + x as usize;
            if inside(dx, dy) {
                blend_pixel(buf, idx, [255, 255, 255], 0.95);
            } else if inside(dx, dy - 1)
                || inside(dx, dy + 1)
                || inside(dx - 1, dy)
                || inside(dx + 1, dy)
            {
                blend_pixel(buf, idx, [10, 10, 14], 0.9);
            }
        }
    }
}

/// 缩放光标（双头箭头）。`horizontal = true` → 左右拉伸（↔），否则上下（↕）。
///
/// 为什么需要：窗口边缘早就能拖拽缩放（`main.rs::topmost_edge` 的 6px 抓取带），
/// 但光标恒为箭头 —— 用户不可能知道边缘能拖。与 `draw_cursor` 同一手法：
/// 像素谓词 + 白填充 + 黑描边，不依赖字体字形。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn draw_resize_cursor(
    buf: &mut [u32],
    w: usize,
    h: usize,
    mx: f32,
    my: f32,
    horizontal: bool,
) {
    let (cx, cy) = (mx.round() as i32, my.round() as i32);
    // 以光标为中心的双头箭头：中轴杆 + 两端三角头。
    // 垂直箭头 = 把坐标对调（同一套谓词，避免两份形状定义走样）。
    let inside = |dx: i32, dy: i32| -> bool {
        let (dx, dy) = if horizontal { (dx, dy) } else { (dy, dx) };
        let head = dx.abs();
        if dy.abs() <= 1 && head <= 6 {
            return true; // 杆
        }
        if (5..=8).contains(&head) {
            return dy.abs() <= 9 - head; // 三角头：越靠外越窄
        }
        false
    };
    for dy in -10..=10 {
        for dx in -10..=10 {
            let (x, y) = (cx + dx, cy + dy);
            if x < 0 || y < 0 || x as usize >= w || y as usize >= h {
                continue;
            }
            let idx = y as usize * w + x as usize;
            if inside(dx, dy) {
                blend_pixel(buf, idx, [255, 255, 255], 0.95);
            } else if inside(dx - 1, dy)
                || inside(dx + 1, dy)
                || inside(dx, dy - 1)
                || inside(dx, dy + 1)
            {
                blend_pixel(buf, idx, [10, 10, 14], 0.9);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 安装向导窗口（Live ISO → Dock"安装"图标打开）
// ---------------------------------------------------------------------------
