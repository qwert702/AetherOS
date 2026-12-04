//! 绘制图元：颜色混合、圆角矩形/描边/渐变/投影、矩形几何与 BMP/dirty-row 工具。
//!
//! 本模块为纯软件光栅图元，不持有状态；由 `draw.rs` 统一再导出。
use super::*;

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// 两色混合（混色、提亮、压暗都走它，避免各处手写通道运算）。
#[inline]
pub fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    [
        lerp(a[0] as f32, b[0] as f32, t) as u8,
        lerp(a[1] as f32, b[1] as f32, t) as u8,
        lerp(a[2] as f32, b[2] as f32, t) as u8,
    ]
}

/// 按像素宽度截断并加省略号（卡片标签、状态栏等单行文本用）。
pub fn ellipsize(tr: &TextRenderer, text: &str, px: f32, max_w: f32) -> String {
    if tr.measure(text, px) <= max_w {
        return text.to_string();
    }
    let mut s = String::new();
    for ch in text.chars() {
        let mut probe = s.clone();
        probe.push(ch);
        probe.push('…');
        if tr.measure(&probe, px) > max_w {
            break;
        }
        s.push(ch);
    }
    s.push('…');
    s
}

#[inline]
pub fn blend_pixel(buf: &mut [u32], idx: usize, rgb: [u8; 3], alpha: f32) {
    if alpha <= 0.0 || idx >= buf.len() {
        return;
    }
    let dst = buf[idx];
    let dr = (dst >> 16) as f32;
    let dg = ((dst >> 8) & 0xff) as f32;
    let db = (dst & 0xff) as f32;
    let r = lerp(dr, rgb[0] as f32, alpha).clamp(0.0, 255.0) as u32;
    let g = lerp(dg, rgb[1] as f32, alpha).clamp(0.0, 255.0) as u32;
    let b = lerp(db, rgb[2] as f32, alpha).clamp(0.0, 255.0) as u32;
    buf[idx] = (r << 16) | (g << 8) | b;
}

/// 纯黑叠加的快速路径：`dst * (1 - alpha)`。
///
/// 投影只是"把下面的像素压暗"，不需要通用混色的三次 lerp 与 clamp。
/// `shadow()` 每帧要跑 5 层 × 全窗口面积，这条路径是它的主要成本之一。
#[inline]
pub fn darken_pixel(buf: &mut [u32], idx: usize, alpha: f32) {
    if alpha <= 0.0 || idx >= buf.len() {
        return;
    }
    let k = 1.0 - alpha;
    let d = buf[idx];
    let r = (((d >> 16) & 0xff) as f32 * k) as u32;
    let g = (((d >> 8) & 0xff) as f32 * k) as u32;
    let b = ((d & 0xff) as f32 * k) as u32;
    buf[idx] = (r << 16) | (g << 8) | b;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x as f32
            && x < (self.x + self.w) as f32
            && y >= self.y as f32
            && y < (self.y + self.h) as f32
    }

    /// 两个矩形的交集；宽高为非正即表示不相交（空矩形）。
    #[inline]
    pub fn intersect(&self, o: Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    }

    /// `o` 是否完整落在 `self` 内部（含边界）。
    #[inline]
    pub fn contains_rect(&self, o: Rect) -> bool {
        o.x >= self.x
            && o.y >= self.y
            && o.x + o.w <= self.x + self.w
            && o.y + o.h <= self.y + self.h
    }
}

/// 从整屏同尺寸的暂存缓冲拷回一个矩形（设置页视口裁剪用）。
/// 按 `shape` 的圆角裁剪：设置页内容会画到窗口四角，直角拷回会把圆角削平。
pub fn copy_rect_rounded(
    dst: &mut [u32],
    w: usize,
    h: usize,
    src: &[u32],
    area: Rect,
    shape: Rect,
    shape_radius: f32,
) {
    let x0 = area.x.max(0) as usize;
    let y0 = area.y.max(0) as usize;
    let x1 = ((area.x + area.w).max(0) as usize).min(w);
    let y1 = ((area.y + area.h).max(0) as usize).min(h);
    if x1 <= x0 || y1 <= y0 || src.len() < w * h || dst.len() < w * h {
        return;
    }
    let radius = shape_radius.min(shape.w as f32 / 2.0).min(shape.h as f32 / 2.0);
    for y in y0..y1 {
        let row = y * w;
        for x in x0..x1 {
            let d = sdf_round_rect(shape, radius, x as f32 + 0.5, y as f32 + 0.5);
            if d <= 0.5 {
                dst[row + x] = src[row + x];
            }
        }
    }
}

/// 设置/恢复全局裁剪框。只由"整体内容区"的绘制者进入/退出时调用。
pub fn set_clip(_r: Option<Rect>) {
    // 2026-11-21：软件光栅的全局裁剪在窗口叠放/脏区路径下会漏清除，
    // 造成整帧图元消失，先关闭；设置页溢出用布局解决，不引入跨函数的隐式状态。
}

/// 与当前裁剪框求交；未启用时原样返回。
pub(crate) fn clip_rect(r: Rect) -> Option<Rect> {
    Some(r)
}

pub fn fill_rect(buf: &mut [u32], w: usize, h: usize, rect: Rect, rgb: [u8; 3], alpha: f32) {
    let Some(rect) = clip_rect(rect) else { return };
    // 负宽/高是空操作：`as usize` 会把负值回卷成巨值再被钳成整屏填充
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let x0 = rect.x.max(0) as usize;
    let y0 = rect.y.max(0) as usize;
    // `.max(0)` 不可省：`rect.x + rect.w` 是 i32 运算，若为负则 `as usize` 回卷成
    // 巨值，`.min(w)` 会把它钳成 w —— 结果是**误填整行**（P3-28）。
    let x1 = ((rect.x + rect.w).max(0) as usize).min(w);
    let y1 = ((rect.y + rect.h).max(0) as usize).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            blend_pixel(buf, y * w + x, rgb, alpha);
        }
    }
}

/// 圆角矩形的有符号距离（负 = 内部）。所有圆角绘制与裁切共用它，
/// 保证"描边 / 填充 / 裁切"三者的形状严格一致。
///
/// 性能要点：只有**角部**（dx>0 且 dy>0）才需要开方。边部与内部
/// （至少一个分量为非正）直接用分量相加即可 —— 这是恒等变形，不是近似。
/// 圆角矩形的角部面积占比极小，条件化后省掉绝大部分 sqrt（软件光栅化下
/// sqrt 是最贵的一步，`draw_window` 的开销几乎全在这里）。
#[inline]
pub fn sdf_round_rect(r: Rect, radius: f32, x: f32, y: f32) -> f32 {
    let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let qx_half = r.w as f32 / 2.0 - radius;
    let qy_half = r.h as f32 / 2.0 - radius;
    let dx = (x - cx).abs() - qx_half;
    let dy = (y - cy).abs() - qy_half;
    let ox = dx.max(0.0);
    let oy = dy.max(0.0);
    let outside = if ox > 0.0 && oy > 0.0 {
        (ox * ox + oy * oy).sqrt()
    } else {
        ox + oy
    };
    outside + dx.max(dy).min(0.0) - radius
}

/// 圆角矩形某一行上"完全在形状内部"的 x 区间（不含圆角抗锯齿带）。
///
/// 圆角矩形里绝大多数像素离圆角很远，逐像素求 SDF 是浪费。先用解析式
/// 把每行切成"两端圆角带 + 中间直填带"，中间部分可以直接混色。
#[inline]
pub fn row_inner_span(r: Rect, radius: f32, y: f32) -> (i32, i32) {
    let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
    let top = r.y as f32;
    let bot = (r.y + r.h) as f32;
    let dy = (y - top).min(bot - y);
    if dy >= radius {
        return (r.x, r.x + r.w);
    }
    if dy < 0.0 {
        // 该行整行都在形状之外（扫描范围含 ±1 像素的抗锯齿余量）：
        // 必须返回**空区间**。否则 `radius² - k²` 会被 max(0) 截断成 0，
        // 算出一个"看似合法"的直填带，把形状外的像素整行刷上颜色 ——
        // 表现为胶囊/圆角矩形边缘多出一整行（实测：AI 指令条底边 512 像素被误填）。
        let mid = r.x + r.w / 2;
        return (mid, mid);
    }
    let k = radius - dy;
    // 直填带要求像素覆盖率**恰好为 1**，即 d ≤ -0.5，也就是
    // sqrt(ox² + k²) ≤ radius - 0.5 —— 不是 d ≤ 0（那只是形状边界）。
    // 早先按 d ≤ 0 推边界，圆角边缘会被当成满覆盖，实测覆盖率只有 0.90，
    // 表现是圆角变实、与逐像素版本对不上。
    let r_eff = (radius - 0.5).max(0.0);
    let inner = if k >= r_eff {
        0.0
    } else {
        (r_eff * r_eff - k * k).sqrt()
    };
    // +1 像素余量：ceil 后仍可能有浮点临界像素，宁可交给 SDF 逐像素判
    let i = (radius - inner).ceil() as i32 + 1;
    (r.x + i, r.x + r.w - i)
}

/// 抗锯齿圆角矩形（符号距离场覆盖率）。
pub fn rounded_rect(buf: &mut [u32], w: usize, h: usize, r: Rect, radius: f32, rgb: [u8; 3], alpha: f32) {
    let Some(c) = clip_rect(r) else { return };
    let x0 = ((r.x as f32 - 1.0).max(c.x as f32)).max(0.0) as usize;
    let y0 = ((r.y as f32 - 1.0).max(c.y as f32)).max(0.0) as usize;
    let x1 = (((r.x + r.w) as f32 + 1.0).min((c.x + c.w) as f32)).min(w as f32) as usize;
    let y1 = (((r.y + r.h) as f32 + 1.0).min((c.y + c.h) as f32)).min(h as f32) as usize;
    let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
    for y in y0..y1 {
        let ay = y as f32 + 0.5;
        let row = y * w;
        // 每行切成"两端圆角带 + 中间直填带"：中间部分不需要 SDF
        let (ix0, ix1) = row_inner_span(r, radius, ay);
        let a = (ix0.max(x0 as i32)).max(0) as usize;
        let b = (ix1.min(x1 as i32)).max(0) as usize;
        for x in a..b {
            blend_pixel(buf, row + x, rgb, alpha);
        }
        for x in x0..a {
            let d = sdf_round_rect(r, radius, x as f32 + 0.5, ay);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, row + x, rgb, alpha * cov);
            }
        }
        for x in b..x1 {
            let d = sdf_round_rect(r, radius, x as f32 + 0.5, ay);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, row + x, rgb, alpha * cov);
            }
        }
    }
}

/// 在 `shape` 的圆角形状内填充 `area`。
///
/// 用途：窗口内容区（侧栏、内容面、状态条）必须贴合窗口自身的圆角，
/// 否则方角会把窗口底角"切"成直角，圆角窗口立刻露馅。
/// 玻璃侧栏：从**壁纸层**采样并模糊，再混入 tint，直接写成不透明像素。
///
/// 为什么不能用 `fill_clipped` 直接半透明叠在屏幕上：那样会透出下面窗口的
/// 标题、搜索框和桌面图标，看起来像"贴纸"而不是材料。真实 macOS vibrancy
/// 采的是窗口背后的壁纸，不是别的窗口内容；这个函数把这件事显式化。
///
/// `src` 必须是同尺寸的壁纸/背景缓冲；长度不够时退化为普通 tint。
pub fn fill_clipped_glass(
    buf: &mut [u32],
    w: usize,
    h: usize,
    area: Rect,
    shape: Rect,
    shape_radius: f32,
    src: &[u32],
    tint: [u8; 3],
    tint_alpha: f32,
) {
    let Some(area) = clip_rect(area) else { return };
    if area.w <= 0 || area.h <= 0 {
        return;
    }
    if src.len() < w * h {
        fill_clipped(buf, w, h, area, shape, shape_radius, tint, tint_alpha);
        return;
    }
    let x0 = area.x.max(0) as usize;
    let y0 = area.y.max(0) as usize;
    let x1 = ((area.x + area.w) as usize).min(w);
    let y1 = ((area.y + area.h) as usize).min(h);
    let radius = shape_radius.min(shape.w as f32 / 2.0).min(shape.h as f32 / 2.0);
    // 3×3 盒式采样，步长 5px：足以把文字/图标糊成色块，又比逐像素大核便宜。
    const STEP: i32 = 5;
    for y in y0..y1 {
        let ay = y as f32 + 0.5;
        let row = y * w;
        let (ix0, ix1) = row_inner_span(shape, radius, ay);
        for x in x0..x1 {
            let ax = x as f32 + 0.5;
            let (cov, inner) = if (x as i32) >= ix0 && (x as i32) < ix1 {
                (1.0, true)
            } else {
                let d = sdf_round_rect(shape, radius, ax, ay);
                ((0.5 - d).clamp(0.0, 1.0), false)
            };
            if cov <= 0.0 {
                continue;
            }
            let mut sum = [0.0f32; 3];
            let mut n = 0.0f32;
            for oy in [-STEP, 0, STEP] {
                for ox in [-STEP, 0, STEP] {
                    let sx = (x as i32 + ox).clamp(0, w as i32 - 1) as usize;
                    let sy = (y as i32 + oy).clamp(0, h as i32 - 1) as usize;
                    let c = src[sy * w + sx];
                    sum[0] += (c >> 16) as f32;
                    sum[1] += ((c >> 8) & 0xff) as f32;
                    sum[2] += (c & 0xff) as f32;
                    n += 1.0;
                }
            }
            let blur = [sum[0] / n, sum[1] / n, sum[2] / n];
            let glass = [
                lerp(blur[0], tint[0] as f32, tint_alpha).clamp(0.0, 255.0) as u32,
                lerp(blur[1], tint[1] as f32, tint_alpha).clamp(0.0, 255.0) as u32,
                lerp(blur[2], tint[2] as f32, tint_alpha).clamp(0.0, 255.0) as u32,
            ];
            let idx = row + x;
            if inner {
                buf[idx] = (glass[0] << 16) | (glass[1] << 8) | glass[2];
            } else {
                blend_pixel(
                    buf,
                    idx,
                    [glass[0] as u8, glass[1] as u8, glass[2] as u8],
                    cov,
                );
            }
        }
    }
}

pub fn fill_clipped(buf: &mut [u32], w: usize, h: usize, area: Rect, shape: Rect, shape_radius: f32, rgb: [u8; 3], alpha: f32) {
    let Some(area) = clip_rect(area) else { return };
    if area.w <= 0 || area.h <= 0 {
        return;
    }
    let x0 = area.x.max(0) as usize;
    let y0 = area.y.max(0) as usize;
    let x1 = ((area.x + area.w) as usize).min(w);
    let y1 = ((area.y + area.h) as usize).min(h);
    let radius = shape_radius.min(shape.w as f32 / 2.0).min(shape.h as f32 / 2.0);
    for y in y0..y1 {
        let ay = y as f32 + 0.5;
        let row = y * w;
        // 同 rounded_rect：只有两端圆角带需要逐像素判裁切
        let (ix0, ix1) = row_inner_span(shape, radius, ay);
        let a = (ix0.max(x0 as i32)).max(0) as usize;
        let b = (ix1.min(x1 as i32)).max(0) as usize;
        for x in a..b {
            blend_pixel(buf, row + x, rgb, alpha);
        }
        for x in x0..a {
            let d = sdf_round_rect(shape, radius, x as f32 + 0.5, ay);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, row + x, rgb, alpha * cov);
            }
        }
        for x in b..x1 {
            let d = sdf_round_rect(shape, radius, x as f32 + 0.5, ay);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, row + x, rgb, alpha * cov);
            }
        }
    }
}


/// 抗锯齿圆角轮廓线（约 2px 描边带）。
///
/// 只扫描**可能命中描边带**的像素：上下边带整行扫，中间行只扫两端的圆角区。
/// 原实现在整个包围盒上逐像素求 SDF，而真正落进 [-1.5, 0.5) 的不足 1% ——
/// 一个 620x500 的窗口描边要白跑 31 万次距离计算。
pub fn rounded_outline(buf: &mut [u32], w: usize, h: usize, r: Rect, radius: f32, rgb: [u8; 3], alpha: f32) {
    let Some(c) = clip_rect(r) else { return };
    // 全程走 f32 再落 usize：负宽/负坐标的退化矩形在整数域做 +2 会溢出，
    // 这是 widgets 退化尺寸测试实际踩到的 panic。
    let x0 = ((r.x as f32 - 2.0).max(c.x as f32)).max(0.0) as usize;
    let y0 = ((r.y as f32 - 2.0).max(c.y as f32)).max(0.0) as usize;
    let x1 = ((r.x.saturating_add(r.w) as f32 + 2.0).min((c.x + c.w) as f32)).min(w as f32) as usize;
    let y1 = ((r.y.saturating_add(r.h) as f32 + 2.0).min((c.y + c.h) as f32)).min(h as f32) as usize;
    let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let qx_half = r.w as f32 / 2.0 - radius;
    let qy_half = r.h as f32 / 2.0 - radius;
    let top = r.y as f32;
    let bot = (r.y + r.h) as f32;

    macro_rules! scan {
        ($x:expr, $y:expr) => {{
            let dx = ($x as f32 + 0.5 - cx).abs() - qx_half;
            let dy = ($y as f32 + 0.5 - cy).abs() - qy_half;
            let ox = dx.max(0.0);
            let oy = dy.max(0.0);
            let outside = if ox > 0.0 && oy > 0.0 {
                (ox * ox + oy * oy).sqrt()
            } else {
                ox + oy
            };
            let d = outside + dx.max(dy).min(0.0) - radius;
            // 只保留边框带 [-1.5, 0.5)
            if d < 0.5 && d > -1.5 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                blend_pixel(buf, $y as usize * w + $x as usize, rgb, alpha * cov);
            }
        }};
    }

    for y in y0..y1 {
        let ay = y as f32 + 0.5;
        if ay - top < 3.0 || bot - ay < 3.0 {
            // 上下边带：整行都可能命中
            for x in x0..x1 {
                scan!(x, y);
            }
        } else {
            // 中间行：只有两端圆角带
            let (ix0, ix1) = row_inner_span(r, radius, ay);
            // 扫描边界必须比内部区间**更宽**：直填带只保证 d ≤ -0.5，
            // 而描边带要 d > -1.5 —— 紧贴直填带外沿的像素仍在描边带内。
            // 早先写成 ix0-2 / ix1+2（向内收），把这一圈描边整段漏掉，
            // 表现为圆角内侧缺一小段线（实测 140 像素）。
            let mid0 = ((ix0 + 2).max(x0 as i32).max(0)) as usize;
            let mid1 = ((ix1 - 2).min(x1 as i32).max(0)) as usize;
            for x in x0..mid0.min(x1) {
                scan!(x, y);
            }
            for x in mid1.max(x0)..x1 {
                scan!(x, y);
            }
        }
    }
}

/// 水平渐变圆角轮廓（焦点环用：左青 → 右紫，AI 元素的极光出口）。
pub fn gradient_outline(buf: &mut [u32], w: usize, h: usize, r: Rect, radius: f32, left: [u8; 3], right: [u8; 3], alpha: f32) {
    let x0 = (r.x - 2).max(0) as usize;
    let y0 = (r.y - 2).max(0) as usize;
    let x1 = ((r.x + r.w) as usize + 2).min(w);
    let y1 = ((r.y + r.h) as usize + 2).min(h);
    let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
    let cx = r.x as f32 + r.w as f32 / 2.0;
    let cy = r.y as f32 + r.h as f32 / 2.0;
    let qx_half = r.w as f32 / 2.0 - radius;
    let qy_half = r.h as f32 / 2.0 - radius;
    let top = r.y as f32;
    let bot = (r.y + r.h) as f32;
    let span = r.w.max(1) as f32;

    macro_rules! scan {
        ($x:expr, $y:expr) => {{
            let dx = ($x as f32 + 0.5 - cx).abs() - qx_half;
            let dy = ($y as f32 + 0.5 - cy).abs() - qy_half;
            let ox = dx.max(0.0);
            let oy = dy.max(0.0);
            let outside = if ox > 0.0 && oy > 0.0 {
                (ox * ox + oy * oy).sqrt()
            } else {
                ox + oy
            };
            let d = outside + dx.max(dy).min(0.0) - radius;
            if d < 0.5 && d > -1.5 {
                let cov = (0.5 - d).clamp(0.0, 1.0);
                let t = (($x as f32 - r.x as f32) / span).clamp(0.0, 1.0);
                let rgb = [
                    lerp(left[0] as f32, right[0] as f32, t) as u8,
                    lerp(left[1] as f32, right[1] as f32, t) as u8,
                    lerp(left[2] as f32, right[2] as f32, t) as u8,
                ];
                blend_pixel(buf, $y as usize * w + $x as usize, rgb, alpha * cov);
            }
        }};
    }

    for y in y0..y1 {
        let ay = y as f32 + 0.5;
        if ay - top < 3.0 || bot - ay < 3.0 {
            for x in x0..x1 {
                scan!(x, y);
            }
        } else {
            let (ix0, ix1) = row_inner_span(r, radius, ay);
            // 扫描边界必须比内部区间**更宽**：直填带只保证 d ≤ -0.5，
            // 而描边带要 d > -1.5 —— 紧贴直填带外沿的像素仍在描边带内。
            // 早先写成 ix0-2 / ix1+2（向内收），把这一圈描边整段漏掉，
            // 表现为圆角内侧缺一小段线（实测 140 像素）。
            let mid0 = ((ix0 + 2).max(x0 as i32).max(0)) as usize;
            let mid1 = ((ix1 - 2).min(x1 as i32).max(0)) as usize;
            for x in x0..mid0.min(x1) {
                scan!(x, y);
            }
            for x in mid1.max(x0)..x1 {
                scan!(x, y);
            }
        }
    }
}

/// 多层柔和投影（近似大半径高斯）。
/// 2026-11-21：从两层加到三层，并改成**从原始矩形向外按距离衰减**。
/// 旧实现把"放大后的矩形"当 SDF 基准，alpha 在放大边缘 0.5px 内就归零 ——
/// 结果不是柔影，而是一圈圈硬边灰带（浅色壁纸上尤其明显）。
pub fn shadow(buf: &mut [u32], w: usize, h: usize, r: Rect, radius: f32, strength: f32) {
    // 三层不是均匀外扩：Apple 的窗口阴影**向下偏**。只看四周等距的暗晕，窗口会像
    // 一张贴在壁纸上的卡片；有了偏移，桌面才有"光从上方来、窗口浮在上面"的物理感。
    const SPREAD: [f32; 3] = [2.0, 10.0, 28.0];
    const WEIGHT: [f32; 3] = [0.52, 0.26, 0.10];
    const DY: [i32; 3] = [2, 5, 12];
    for i in 0..3 {
        let spread = SPREAD[i];
        let a0 = strength * WEIGHT[i];
        let sr = Rect { y: r.y + DY[i], ..r };
        let x0 = (r.x as f32 - spread - 1.0).max(0.0) as usize;
        let y0 = (sr.y as f32 - spread - 1.0).max(0.0) as usize;
        let x1 = ((r.x + r.w) as f32 + spread + 1.0).min(w as f32) as usize;
        let y1 = ((sr.y + sr.h) as f32 + spread + 1.0).min(h as f32) as usize;
        for y in y0..y1 {
            let row = y * w;
            for x in x0..x1 {
                let d = sdf_round_rect(sr, radius, x as f32 + 0.5, y as f32 + 0.5);
                if d > spread {
                    continue;
                }
                let a = if d <= 0.0 {
                    a0
                } else {
                    a0 * (1.0 - d / spread).powf(1.6)
                };
                darken_pixel(buf, row + x, a);
            }
        }
    }
}

/// 多段垂直渐变的圆角矩形：逐像素 SDF + 逐个色标插值。
///
/// 窗口正是靠它一次成型——标题栏一条"硬变"色标 + 主体平色 + 底部微暗，
/// 全程同一遍 SDF，不存在二次叠加导致的接缝。
pub fn gradient_stops(buf: &mut [u32], w: usize, r: Rect, radius: f32, stops: &[(f32, [u8; 3])], alpha: f32) {
    if r.w <= 0 || r.h <= 0 || stops.is_empty() {
        return;
    }
    let Some(c) = clip_rect(r) else { return };
    let clip_x0 = c.x.max(0) as usize;
    let clip_x1 = ((c.x + c.w).max(0) as usize).min(w);
    if clip_x1 <= clip_x0 {
        return;
    }
    let rows = buf.len() / w.max(1);
    for y in 0..r.h {
        let ay = r.y + y;
        if ay < c.y || ay >= c.y + c.h {
            continue;
        }
        if ay < 0 || ay as usize >= rows {
            continue;
        }
        let t = (y as f32 + 0.5) / r.h as f32;
        let rgb = sample_stops(stops, t);
        let row = ay as usize * w;
        // 每行切成"两端圆角带 + 中间直填带"：中间部分不做 SDF
        let (ix0, ix1) = row_inner_span(r, radius, ay as f32 + 0.5);
        let a = (ix0.max(clip_x0 as i32)).max(0) as usize;
        let b = (ix1.min(clip_x1 as i32)).max(0) as usize;
        for x in a..b {
            blend_pixel(buf, row + x, rgb, alpha);
        }
        for x in clip_x0..a {
            let d = sdf_round_rect(r, radius, x as f32 + 0.5, ay as f32 + 0.5);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, row + x, rgb, alpha * cov);
            }
        }
        for x in b..clip_x1 {
            let d = sdf_round_rect(r, radius, x as f32 + 0.5, ay as f32 + 0.5);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, row + x, rgb, alpha * cov);
            }
        }
    }
}

/// 按垂直位置 t（0..1）在多段色标上取色；同一 t 上放两个不同色即为硬变。
pub fn sample_stops(stops: &[(f32, [u8; 3])], t: f32) -> [u8; 3] {
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let span = t1 - t0;
            let k = if span.abs() < 1e-6 { 1.0 } else { ((t - t0) / span).clamp(0.0, 1.0) };
            return mix(c0, c1, k);
        }
    }
    stops[stops.len() - 1].1
}

/// 双色垂直渐变圆角块（Dock 图标底座、AI 徽标等）。
pub fn gradient_tile(buf: &mut [u32], w: usize, r: Rect, radius: f32, top: [u8; 3], bottom: [u8; 3], alpha: f32) {
    gradient_stops(buf, w, r, radius, &[(0.0, top), (1.0, bottom)], alpha);
}
/// 毛玻璃（Apple 的 vibrancy 近似）：先把区域内的已有像素做一次盒式模糊，
/// 再叠一层半透明底色。软件光栅没有 backdrop-filter，这是最接近的做法。
///
/// 只处理圆角矩形内部：先用 SDF 求覆盖率，边缘按覆盖率与原像素混合，
/// 不会在圆角处留下硬边。模糊源是本区域向外扩 6px 的快照 —— 先拷贝再采样，
/// 避免"边模糊边读自己被改过的像素"。
pub fn frost(
    buf: &mut [u32],
    w: usize,
    h: usize,
    r: Rect,
    radius: f32,
    tint: [u8; 3],
    alpha: f32,
) {
    if r.w <= 0 || r.h <= 0 || alpha <= 0.0 || w == 0 {
        return;
    }
    let rows = (buf.len() / w).min(h);
    if rows == 0 {
        return;
    }
    let x0 = r.x.max(0) as usize;
    let x1 = ((r.x + r.w).max(0) as usize).min(w);
    let y0 = r.y.max(0) as usize;
    let y1 = ((r.y + r.h).max(0) as usize).min(rows);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    const PAD: i32 = 6;
    let sx0 = (r.x - PAD).max(0) as usize;
    let sx1 = ((r.x + r.w + PAD).max(0) as usize).min(w);
    let sy0 = (r.y - PAD).max(0) as usize;
    let sy1 = ((r.y + r.h + PAD).max(0) as usize).min(rows);
    let sw = sx1 - sx0;
    let sh = sy1 - sy0;
    if sw == 0 || sh == 0 {
        return;
    }
    let mut src = Vec::with_capacity(sw * sh);
    for y in sy0..sy1 {
        let row = y * w;
        src.extend_from_slice(&buf[row + sx0..row + sx1]);
    }
    let radius = radius.min(r.w as f32 / 2.0).min(r.h as f32 / 2.0);
    for y in y0..y1 {
        let row = y * w;
        for x in x0..x1 {
            let d = sdf_round_rect(r, radius, x as f32 + 0.5, y as f32 + 0.5);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            // 3×3 盒式采样，步长 6px：廉价但足够抹掉窗口边缘与壁纸细节。
            let mut sr = 0u32;
            let mut sg = 0u32;
            let mut sb = 0u32;
            let mut n = 0u32;
            for dy in [-PAD, 0, PAD] {
                let yy = ((y as i32 + dy).clamp(sy0 as i32, sy1 as i32 - 1) as usize - sy0) * sw;
                for dx in [-PAD, 0, PAD] {
                    let xx = (x as i32 + dx).clamp(sx0 as i32, sx1 as i32 - 1) as usize - sx0;
                    let px = src[yy + xx];
                    sr += (px >> 16) & 0xff;
                    sg += (px >> 8) & 0xff;
                    sb += px & 0xff;
                    n += 1;
                }
            }
            let blur = [(sr / n) as u8, (sg / n) as u8, (sb / n) as u8];
            blend_pixel(buf, row + x, blur, cov);
            blend_pixel(buf, row + x, tint, alpha * cov);
        }
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))] // 仅预览/走查路径使用
pub fn write_bmp(path: &str, buf: &[u32], w: usize, h: usize) -> anyhow::Result<()> {
    use anyhow::Context;
    let row_pad = (4 - (w * 3) % 4) % 4;
    let data_size = (w * 3 + row_pad) * h;
    let mut out = Vec::with_capacity(54 + data_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + data_size) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let p = buf[y * w + x];
            out.push((p & 0xff) as u8);
            out.push(((p >> 8) & 0xff) as u8);
            out.push(((p >> 16) & 0xff) as u8);
        }
        // 行填充是纯零字节：resize 一次比逐字节 push 更直白（也与上面的 extend 一致）。
        out.resize(out.len() + row_pad, 0);
    }
    std::fs::write(path, out).with_context(|| format!("write {path}"))?;
    Ok(())
}
/// 找出两帧之间不同的行范围 `[y0, y1)`；全等返回 `None`。
///
/// 上屏（`fbdev::blit_dirty`）用它把"整屏 4MB 写入"降成"只写变化的行"。
/// 放在这里而不是 `fbdev.rs`：后者只在 Linux 编译，测试在开发机上跑不到，
/// 而"哪些行变了"恰恰是最容易写错、又最该被覆盖的一步。
///
/// `w` 是帧缓冲的行宽，`fw`/`fh` 是实际有效区域（行距可能大于行宽）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn dirty_rows(prev: &[u32], cur: &[u32], w: usize, fw: usize, fh: usize) -> Option<(usize, usize)> {
    let mut y0 = usize::MAX;
    let mut y1 = 0usize;
    for y in 0..fh {
        if cur[y * w..y * w + fw] != prev[y * fw..(y + 1) * fw] {
            if y0 == usize::MAX {
                y0 = y;
            }
            y1 = y + 1;
        }
    }
    if y0 >= y1 {
        None
    } else {
        Some((y0, y1))
    }
}
