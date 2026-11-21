//! 壁纸：低饱和中性垂直渐变，分帧生成行带。
use super::*;

/// 壁纸分帧生成时每帧生成的行数。
///
/// 760 行 ÷ 32 ≈ 24 帧（30fps 下 0.8 秒铺完），单帧增量约 17ms —— 落在
/// 30fps 预算（33.3ms）之内，所以生成期间画面是**平滑地逐层刷出**，
/// 而不是"卡一下再整屏跳出"。取更小的值会让铺满时间变长，取更大则开始掉帧。
pub const BG_ROWS_PER_FRAME: usize = 32;

/// 可选壁纸的配色（**低饱和中性渐变**）。
///
/// 索引 0 = 跟随主题（与改动前的行为完全一致，所以默认值不会让任何人"被换壁纸"）；
/// 1..=4 = 固定色相的深浅渐变。全部是低饱和中性色 —— 本项目不做装饰性图案/动效，
/// 壁纸的作用是"让人一眼分清自己的机器"，不是"好看"。
///
/// 越界索引**回退到默认**而不是 panic：设置文件是可以被手工改的。
pub fn wallpaper_colors(index: u8, dark: bool) -> ([u8; 3], [u8; 3]) {
    match index {
        0 => (color::bg_top(), color::bg_bottom()),
        1 => {
            if dark { ([38, 46, 54], [24, 30, 36]) } else { ([236, 242, 246], [212, 226, 234]) }
        }
        2 => {
            if dark { ([50, 45, 40], [30, 27, 24]) } else { ([246, 242, 235], [232, 222, 210]) }
        }
        3 => {
            if dark { ([36, 48, 42], [22, 30, 27]) } else { ([235, 246, 239], [210, 232, 218]) }
        }
        4 => {
            if dark { ([46, 38, 52], [28, 24, 32]) } else { ([244, 238, 248], [226, 216, 238]) }
        }
        // 第 5 档（批次 L-1 自查补）：`WALLPAPER_COUNT` 是 6，但表里只有 0..=4 时，
        // 第 5 档会落到下面的兜底分支 —— 于是"选第 5 档"看起来和默认一样（选了像没选）。
        // 是单测的"各档必须互不相同"把它抓出来的。
        5 => {
            if dark { ([52, 43, 44], [32, 26, 27]) } else { ([248, 241, 241], [236, 221, 221]) }
        }
        _ => (color::bg_top(), color::bg_bottom()),
    }
}

/// 生成壁纸的 `[y0, y1)` 行。
///
/// **分帧生成的基础**：整屏逐像素生成要 0.4–0.6 秒，压在一帧里就是开机后
/// 一次肉眼可见的卡死（实测首帧 561ms）。切成行带后每帧只付 1/N 的成本，
/// 而且因为绘制目标是与屏幕分离的 `bg` 缓冲，未完成前屏幕上不会出现横向接缝。
///
/// 2026-11-21：默认壁纸（index 0）改成 macOS 风格的**柔光网格**（三团低饱和光晕），
/// 用户明确选择的 1..=5 档仍保持原来的低饱和纯渐变 —— 不擅自改用户选过的壁纸。
pub fn draw_background_rows(
    buf: &mut [u32],
    w: usize,
    h: usize,
    _t: f32,
    y0: usize,
    y1: usize,
    wallpaper: u8,
    dark: bool,
) {
    let y1 = y1.min(h);
    if y0 >= y1 || buf.len() < w * h {
        return;
    }
    let (top, bottom) = wallpaper_colors(wallpaper, dark);
    // 默认档：三团柔光。固定档：保持纯渐变（用户选过的颜色不能被"设计升级"改掉）。
    let blobs: &[(f32, f32, f32, f32, [u8; 3], f32)] = if wallpaper != 0 {
        &[]
    } else if dark {
        &[
            (0.18, 0.12, 0.52, 0.46, [92, 100, 205], 0.46),
            (0.84, 0.34, 0.46, 0.40, [158, 76, 160], 0.36),
            (0.58, 0.92, 0.55, 0.46, [38, 132, 152], 0.30),
        ]
    } else {
        &[
            (0.14, 0.10, 0.48, 0.42, [188, 198, 255], 0.70),
            (0.86, 0.30, 0.46, 0.40, [255, 205, 222], 0.58),
            (0.55, 0.94, 0.58, 0.46, [188, 232, 255], 0.48),
        ]
    };
    for y in y0..y1 {
        let ny = (y as f32 + 0.5) / h.max(1) as f32;
        let base = [
            lerp(top[0] as f32, bottom[0] as f32, ny),
            lerp(top[1] as f32, bottom[1] as f32, ny),
            lerp(top[2] as f32, bottom[2] as f32, ny),
        ];
        let row = y * w;
        for x in 0..w {
            let nx = (x as f32 + 0.5) / w.max(1) as f32;
            let mut c = base;
            for (cx, cy, rx, ry, col, strength) in blobs {
                let dx = (nx - *cx) / *rx;
                let dy = (ny - *cy) / *ry;
                let d2 = dx * dx + dy * dy;
                if d2 < 1.0 {
                    let k = (1.0 - d2) * (1.0 - d2) * strength;
                    c[0] += (col[0] as f32 - c[0]) * k;
                    c[1] += (col[1] as f32 - c[1]) * k;
                    c[2] += (col[2] as f32 - c[2]) * k;
                }
            }
            let px = ((c[0].clamp(0.0, 255.0) as u32) << 16)
                | ((c[1].clamp(0.0, 255.0) as u32) << 8)
                | (c[2].clamp(0.0, 255.0) as u32);
            buf[row + x] = px;
        }
    }
}

/// 整屏一次生成（单帧模式与等价性测试用）。
#[cfg_attr(target_os = "linux", allow(dead_code))] // 单帧整屏生成，仅走查/测试路径调用
pub fn draw_background(buf: &mut [u32], w: usize, h: usize, t: f32, wallpaper: u8, dark: bool) {
    draw_background_rows(buf, w, h, t, 0, h, wallpaper, dark);
}

// 2026-09-29 P0：light_wallpaper_rows 移除（静态壁纸见 draw_background_rows）。

// 2026-09-29 P0：aurora_rows 移除（静态壁纸见 draw_background_rows）。
