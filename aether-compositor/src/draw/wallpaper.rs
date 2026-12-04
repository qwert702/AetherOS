//! 壁纸：低饱和中性垂直渐变，分帧生成行带。
use super::*;

/// 一团方向光：`(cx, cy, 半径x, 半径y, 颜色, 强度)`（都是相对屏幕的 0..1 比例）。
type LightLobe = (f32, f32, f32, f32, [u8; 3], f32);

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

    // 默认档：带方向光的柔光场 + 暗角 + 细颗粒。
    // 固定档 1..=5 保持原来的低饱和纵向渐变——用户选过的颜色不能被"设计升级"改掉。
    let default_wallpaper = wallpaper == 0;
    // 浅色默认壁纸不能再接近纯白：白窗浮在白底上，投影没有落点，整套界面就会
    // 读成"灰色控件贴在墙上"。这里给底色一点蓝，把光晕做成有方向的冷光。
    let base_top = if default_wallpaper && !dark { [244, 247, 255] } else { top };
    let base_bottom = if default_wallpaper && !dark { [198, 211, 235] } else { bottom };
    // 光源从左上方来；不是均匀渐变，而是有方向的冷光。
    let lobes: &[LightLobe] = if !default_wallpaper {
        &[]
    } else if dark {
        &[
            (0.10, 0.00, 0.62, 0.54, [62, 76, 192], 0.58),
            (0.86, 0.22, 0.40, 0.40, [156, 62, 124], 0.28),
            (0.54, 0.98, 0.62, 0.48, [24, 138, 158], 0.32),
            (0.98, 0.64, 0.38, 0.46, [46, 72, 142], 0.22),
        ]
    } else {
        &[
            (0.06, -0.06, 0.60, 0.58, [132, 168, 246], 0.54),
            (0.94, 0.34, 0.34, 0.40, [255, 188, 164], 0.22),
            (0.52, 0.98, 0.56, 0.44, [122, 205, 222], 0.28),
            (0.46, 0.46, 0.54, 0.46, [201, 218, 255], 0.20),
        ]
    };

    for y in y0..y1 {
        let ny = (y as f32 + 0.5) / h.max(1) as f32;
        let base = [
            lerp(base_top[0] as f32, base_bottom[0] as f32, ny),
            lerp(base_top[1] as f32, base_bottom[1] as f32, ny),
            lerp(base_top[2] as f32, base_bottom[2] as f32, ny),
        ];
        let row = y * w;
        for x in 0..w {
            let nx = (x as f32 + 0.5) / w.max(1) as f32;
            let mut c = base;
            if default_wallpaper {
                // 高斯光斑（而非硬边椭圆）：叠在一起也保持柔和
                for (cx, cy, rx, ry, col, strength) in lobes {
                    let dx = (nx - *cx) / *rx;
                    let dy = (ny - *cy) / *ry;
                    let d2 = dx * dx + dy * dy;
                    let k = (-d2 * 2.2).exp() * strength;
                    c[0] += (col[0] as f32 - c[0]) * k;
                    c[1] += (col[1] as f32 - c[1]) * k;
                    c[2] += (col[2] as f32 - c[2]) * k;
                }
                // 极光带：一条缓慢起伏的斜向色带，给"均匀渐变"一点方向感。
                // 不是硬边线条 —— 整条是高斯，边缘 0.18 的宽度，看不出边界。
                let ribbon_y = 0.58 + 0.15 * (nx * 3.4 + 0.8).sin();
                let ribbon = (-((ny - ribbon_y) / 0.19).powi(2)).exp();
                let rib_col = if dark { [58, 96, 198] } else { [138, 174, 250] };
                let rib_a = if dark { 0.14 } else { 0.08 };
                c[0] += (rib_col[0] as f32 - c[0]) * ribbon * rib_a;
                c[1] += (rib_col[1] as f32 - c[1]) * ribbon * rib_a;
                c[2] += (rib_col[2] as f32 - c[2]) * ribbon * rib_a;
                // 方向光：一条从左上扫向中下的极宽光带
                let beam = (-((nx * 0.6 + ny * 0.45 - 0.18) / 0.34).powi(2)).exp();
                let beam_a = if dark { 0.075 } else { 0.11 };
                c[0] += (255.0 - c[0]) * beam * beam_a;
                c[1] += (255.0 - c[1]) * beam * beam_a;
                c[2] += (255.0 - c[2]) * beam * beam_a;
                // 暗角：四角压暗，中心留亮，画面才有"摄影"而不是"平涂"的层次
                let vx = (nx - 0.5) * 1.15;
                let vy = (ny - 0.5) * 1.05;
                let vig = (vx * vx + vy * vy).clamp(0.0, 1.4) * if dark { 0.42 } else { 0.14 };
                c[0] *= 1.0 - vig;
                c[1] *= 1.0 - vig;
                c[2] *= 1.0 - vig;
                // 细颗粒：打散 8bit 渐变的色带，近看有纸/胶片质感
                let hash = (x as u32)
                    .wrapping_mul(0x9E37_79B1)
                    .wrapping_add((y as u32).wrapping_mul(0x85EB_CA77));
                let n = (((hash >> 8) & 0xff) as f32 / 255.0 - 0.5) * if dark { 4.0 } else { 2.0 };
                c[0] += n;
                c[1] += n;
                c[2] += n;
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
