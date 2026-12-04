//! 屏幕快照编码（「AI 可见屏幕」）。
//!
//! 只走一条最窄的路径：`u32` 像素缓冲 → 按需缩小 → RGB8 PNG → 标准 base64。
//!
//! **为什么自己写 PNG 而不引 `png` crate**：这里只用得上「RGB8 / 无 filter /
//! zlib」一种组合（编码器一百来行），而 `flate2` 本来就在依赖树里。多引一个图片库
//! 等于多带一套我们用不到的解码器、多一片攻击面，ISO 体积也不划算。
//! 解码只出现在测试里，同样借 `flate2` 把 IDAT 解开后逐字节比对，不引入解码器。
//!
//! **像素格式**：与 `draw` 的缓冲区一致，低 24 位是 `0xRRGGBB`（高 8 位忽略）。

use std::io::Write;

/// 送模型的图像长边上限。
///
/// 1280 是取舍：再大，多数视觉编码器也会自己缩回 768–1024，白花体积；再小，
/// 14 px 的按钮文字就开始糊 —— 而"看清文字"正是这个功能的意义。
pub const MAX_SIDE: usize = 1280;

/// 一条 IPC 行的 base64 预算。
///
/// `aetherd` 的 `MAX_LINE_BYTES` 与合成器自己的 `MAX_IPC_LINE` 都是 1 MiB，
/// 那是**整行**（含 JSON 外壳与其它字段）。这里取 3/4 留余量；超预算时
/// [`frame_for_model`] 会逐级缩小，而不是照发一条注定被截断的行。
pub const MAX_B64_BYTES: usize = 768 * 1024;

/// 缩小下限：低于它就不发了 —— 一张连按钮字都看不清的图，只会让模型编答案。
const MIN_SIDE: usize = 480;

/// 把 `buf`（`0x00RRGGBB`，行优先）按整数倍抽样缩小到长边不超过 `max_side`。
///
/// **整数步长 + 最近邻，不做插值**：插值会把小字号糊成灰块，反而更难读；
/// 而整数步长是唯一能保证"每个输出像素都真实存在于原图"的取法。
/// 代价是缩小后的长边可能明显小于上限（1920 → 960），对"看清布局"够用。
pub fn shrink(buf: &[u32], w: usize, h: usize, max_side: usize) -> (Vec<u32>, usize, usize) {
    if w == 0 || h == 0 || buf.len() < w * h {
        return (Vec::new(), 0, 0);
    }
    let long = w.max(h);
    let max_side = max_side.max(1);
    if long <= max_side {
        return (buf[..w * h].to_vec(), w, h);
    }
    let step = long.div_ceil(max_side);
    let (nw, nh) = (w.div_ceil(step), h.div_ceil(step));
    let mut out = Vec::with_capacity(nw * nh);
    for y in 0..nh {
        let sy = (y * step).min(h - 1);
        let row = sy * w;
        for x in 0..nw {
            let sx = (x * step).min(w - 1);
            out.push(buf[row + sx]);
        }
    }
    (out, nw, nh)
}

/// 编码为 8 位真彩 PNG（无 filter、无交错）。
///
/// 无 filter 是刻意的：UI 截图大片纯色，zlib 的 LZ 窗口已经能吃下重复模式；
/// 上 filter 反而让"一张图里逐行不同"的场景更难压，还多一层要测的逻辑。
pub fn encode_png(buf: &[u32], w: usize, h: usize) -> Vec<u8> {
    let mut raw = Vec::with_capacity((w * 3 + 1) * h);
    for y in 0..h {
        raw.push(0); // filter type: None
        for x in 0..w {
            let p = buf[y * w + x];
            raw.push((p >> 16) as u8);
            raw.push((p >> 8) as u8);
            raw.push(p as u8);
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    // 目标全是内存 `Vec`，写失败只可能是分配失败 —— 那已经没有必要再装优雅。
    z.write_all(&raw).expect("写内存缓冲不会失败");
    let idat = z.finish().expect("收尾内存缓冲不会失败");

    let mut out = Vec::with_capacity(idat.len() + 64);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    // 位深 8 · 真彩 · deflate · filter 0 · 非交错
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    put_chunk(&mut out, b"IHDR", &ihdr);
    put_chunk(&mut out, b"IDAT", &idat);
    put_chunk(&mut out, b"IEND", &[]);
    out
}

fn put_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// PNG 规范要求的 CRC-32（IEEE 802.3，反射多项式 `0xEDB88320`）。
///
/// 逐位算而不是查表：一帧最多几百 KB、只在"用户发一句话"时算一次，
/// 省下的几十毫秒不值得多一张 1 KiB 的常量表。
fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

/// 标准 base64（`+/` 字母表，带 `=` 填充）。
///
/// 不引 `base64` crate：只有一个调用点，30 行的已知向量测试比一条依赖更划算。
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// 把当前帧准备成可以放进 IPC 的形状；装不下就返回 `None`（不发半张图）。
///
/// 三级策略：先按 [`MAX_SIDE`] 缩；仍超预算就每次缩到 3/4；到 [`MIN_SIDE`]
/// 还超，说明这帧是噪点级别的不可压缩内容 —— 此时**如实不发**，
/// 让上层把"看不清"当成事实告诉模型，而不是塞一条会被截断的行。
pub fn frame_for_model(buf: &[u32], w: usize, h: usize) -> Option<aether_ipc::FrameWire> {
    let mut side = MAX_SIDE;
    loop {
        let (px, nw, nh) = shrink(buf, w, h, side);
        if nw == 0 || nh == 0 {
            return None;
        }
        let b64 = base64(&encode_png(&px, nw, nh));
        if b64.len() <= MAX_B64_BYTES {
            return Some(aether_ipc::FrameWire {
                png_b64: b64,
                w: nw as u32,
                h: nh as u32,
            });
        }
        if nw.min(nh) <= MIN_SIDE {
            return None;
        }
        side = (side * 3) / 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每行首字节是 filter 0、随后三字节是 R/G/B —— 用已知图案把编码器的
    /// "行序 / 通道序 / 有无 filter 字节"三件事一次钉死。
    #[test]
    fn png_roundtrip_pixels() {
        let (w, h) = (3usize, 2usize);
        // 第一行 红/绿/蓝，第二行 白/黑/中灰
        let buf = vec![
            0x00FF_0000, 0x0000_FF00, 0x0000_00FF,
            0x00FF_FFFF, 0x0000_0000, 0x0080_8080,
        ];
        let png = encode_png(&buf, w, h);
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        // 找 IDAT 并解压
        let mut i = 8;
        let mut idat = Vec::new();
        while i < png.len() {
            let len = u32::from_be_bytes([png[i], png[i + 1], png[i + 2], png[i + 3]]) as usize;
            let kind = &png[i + 4..i + 8];
            let data = &png[i + 8..i + 8 + len];
            if kind == b"IDAT" {
                idat.extend_from_slice(data);
            }
            i += 12 + len;
        }
        let mut raw = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::ZlibDecoder::new(&idat[..]),
            &mut raw,
        )
        .expect("IDAT 应当是可解的 zlib");
        assert_eq!(raw.len(), (w * 3 + 1) * h);
        for y in 0..h {
            let row = &raw[y * (w * 3 + 1)..(y + 1) * (w * 3 + 1)];
            assert_eq!(row[0], 0, "第 {y} 行 filter 应为 0");
            for x in 0..w {
                let p = buf[y * w + x];
                assert_eq!(row[1 + x * 3], (p >> 16) as u8, "R@{x},{y}");
                assert_eq!(row[2 + x * 3], (p >> 8) as u8, "G@{x},{y}");
                assert_eq!(row[3 + x * 3], p as u8, "B@{x},{y}");
            }
        }
    }

    /// IHDR 的宽高与位深字段，以及 IEND 的 CRC（规范固定值 0xAE426082）。
    #[test]
    fn png_header_and_iend_crc() {
        let png = encode_png(&[0u32; 4], 2, 2);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), 2);
        assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), 2);
        assert_eq!(&png[24..29], &[8, 2, 0, 0, 0], "位深/色彩/压缩/过滤/交错");
        let tail = &png[png.len() - 12..];
        assert_eq!(&tail[4..8], b"IEND");
        assert_eq!(
            u32::from_be_bytes([tail[8], tail[9], tail[10], tail[11]]),
            0xAE42_6082,
            "IEND 的 CRC 是固定值，算错说明 CRC 实现有误"
        );
    }

    /// RFC 4648 的官方测试向量（含两种 padding）。
    #[test]
    fn base64_known_vectors() {
        for (src, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(src.as_bytes()), want, "编码 {src:?} 不符");
        }
    }

    /// 小图原样返回（不放大）；大图按整数步长缩，且长边不超过上限。
    #[test]
    fn shrink_sizes() {
        let small = vec![0x0012_3456u32; 4 * 3];
        let (px, w, h) = shrink(&small, 4, 3, 1280);
        assert_eq!((w, h, px.len()), (4, 3, 12));
        assert_eq!(px[0], 0x0012_3456, "原样返回时像素不该被改");

        let big = vec![0u32; 1920 * 1080];
        let (_, w, h) = shrink(&big, 1920, 1080, 1280);
        assert!(w.max(h) <= 1280, "缩完长边 {w}x{h} 超过 1280");
        assert_eq!((w, h), (960, 540), "1920 长边按 2 倍抽样应为 960×540");
    }

    /// 缩小后取到的是**原图里真实存在的像素**（不是插值出来的新颜色）。
    #[test]
    fn shrink_nearest_neighbour_keeps_real_pixels() {
        let mut buf = vec![0u32; 4 * 4];
        for (i, p) in buf.iter_mut().enumerate() {
            *p = i as u32;
        }
        let (px, w, h) = shrink(&buf, 4, 4, 2);
        assert_eq!((w, h), (2, 2));
        assert_eq!(px, vec![0, 2, 8, 10], "2×2 抽样应取 (0,0)/(2,0)/(0,2)/(2,2)");
    }

    /// 不可压缩的大图：要么在预算内，要么**如实返回 None** —— 绝不返回一条超预算的行。
    #[test]
    fn frame_for_model_respects_budget_or_gives_up() {
        // 伪随机噪点，zlib 基本压不动
        let (w, h) = (1280usize, 960usize);
        let mut s = 0x1234_5678u32;
        let mut buf = Vec::with_capacity(w * h);
        for _ in 0..w * h {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            buf.push(s & 0x00FF_FFFF);
        }
        if let Some(f) = frame_for_model(&buf, w, h) {
            assert!(
                f.png_b64.len() <= MAX_B64_BYTES,
                "超预算却仍然返回了：{} 字节",
                f.png_b64.len()
            );
        }
        // 返回 None 同样合法：到下限仍超预算就是"发不了"，这条契约只要求"不发超长行"。
    }

    /// 纯色大图（UI 截图的典型形态）必须能发出去，而且体积远小于预算。
    #[test]
    fn frame_for_model_accepts_plain_ui_frame() {
        let (w, h) = (1024usize, 768usize);
        let buf = vec![0x00F5_F5F7u32; w * h];
        let f = frame_for_model(&buf, w, h).expect("纯色帧应当能编码");
        assert_eq!((f.w, f.h), (1024, 768));
        assert!(
            f.png_b64.len() < 64 * 1024,
            "纯色 1024×768 的 base64 应当远小于 64 KiB，实得 {}",
            f.png_b64.len()
        );
    }
}
