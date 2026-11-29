//! 文件/路径/预览数据：目录条目、路径工具、文本预览读取与面包屑。
use super::*;

/// 文件系统条目 —— 文件管理器的数据源。
#[derive(Clone, Debug)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    /// 目录视图（macOS 图标网格）不显示大小，但排序/详情面板仍需要它，
    /// 所以读取时照旧填上；这里只是暂时没有渲染方消费。
    #[allow(dead_code)]
    pub size: u64,
}

impl FsEntry {
    /// 人类可读的大小（目录不显示大小）。
    /// 目前只在单测与详情面板的改造前版本里用到，保留以免每次都要重写一遍。
    #[allow(dead_code)]
    pub fn size_label(&self) -> String {
        if self.is_dir {
            return "—".into();
        }
        let n = self.size;
        if n < 1024 {
            format!("{n} B")
        } else if n < 1024 * 1024 {
            format!("{:.1} KB", n as f64 / 1024.0)
        } else if n < 1024 * 1024 * 1024 {
            format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
        } else {
            format!("{:.1} GB", n as f64 / (1024.0 * 1024.0 * 1024.0))
        }
    }
}

/// 默认起始目录：Linux 取家目录，Windows 预览取 USERPROFILE。
pub fn default_cwd() -> String {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return v;
            }
        }
    }
    if cfg!(windows) { "C:/".into() } else { "/".into() }
}

/// 读取目录内容：目录在前，同类按名称（不区分大小写）排序。
///
/// 隐藏文件（以 `.` 开头）默认不列出 —— 与 Finder/资源管理器的默认行为一致，
/// 也避免一进家目录就被 `.cargo`/`.config` 刷屏。
///
/// 读失败时返回空列表与原因字符串：**调用方必须把原因显示出来**，
/// 否则用户看到的是"空目录"，与"没权限"无法区分。
pub fn read_dir_entries(path: &str) -> (Vec<FsEntry>, Option<String>) {
    let rd = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return (Vec::new(), Some(format!("{e}"))),
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let meta = ent.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        out.push(FsEntry { name, is_dir, size });
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    (out, None)
}

/// 路径拼接（处理结尾斜杠，Windows 下也兼容正斜杠）。
pub fn join_path(base: &str, name: &str) -> String {
    if base.ends_with('/') || base.ends_with('\\') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// 路径是否已在根（无法再向上）。
pub fn path_is_root(path: &str) -> bool {
    let t = path.trim_end_matches(['/', '\\']);
    t.is_empty() || t.ends_with(':')
}

/// 取路径的上级；已在根时返回原值。
pub fn parent_of(path: &str) -> String {
    let t = path.trim_end_matches(['/', '\\']);
    if t.is_empty() || t.ends_with(':') {
        return path.to_string();
    }
    match t.rfind(['/', '\\']) {
        Some(0) => t[..1].to_string(),
        Some(i) if t[..i].ends_with(':') => t[..=i].to_string(),
        Some(i) => t[..i].to_string(),
        None => path.to_string(),
    }
}

/// 取路径末段作为窗口标题；根目录返回原路径。
pub fn path_leaf(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rsplit(['/', '\\']).next() {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => path.to_string(),
    }
}

/// 预览失败的原因（§3.5）。
///
/// 与 `aether_ipc::DnsError` 同一套理由：这一层是**数据层**，
/// 让它出中英两套文案就得依赖 `i18n`（分层坏掉）或维护对照表（必然漂移）。
/// 所以它只回答「**为什么**预览不了」，措辞交给界面（`preview_error_text`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewError {
    /// 目标是目录
    IsDir,
    /// 文件太大（带**已经格式化好的**大小文字，避免这一层再依赖 `text::human_bytes` 之外的规则）
    /// 生产路径目前由 `read_preview` 的尺寸阈值直接返回文案，这个变体留给单测与后续分流。
    #[allow(dead_code)]
    TooLarge(String),
    /// 看起来是二进制
    Binary,
    /// 读文件失败（系统的错误文本原样带过来 —— 那不是我们的话，不该改）
    Io(String),
    /// **界面自己的**说明文字（已经按语言取好）。
    ///
    /// 存在的理由：通知中心复用 `PreviewData` 表达"空态"（"还没有通知" /
    /// "通知记录已关闭…"），那两句是**界面**说的，不是数据层说的 ——
    /// 所以由界面按语言取好后放进这个变体，数据层只负责带着它走。
    Message(String),
}

/// 把 `PreviewError` 渲染成**给用户看的一句话**（§3.5）。
///
/// 抽成纯函数：中英文两套文案都有测试，且"几种原因是否都覆盖"由编译器保证（`match` 穷尽）。
pub fn preview_error_text(lang: crate::i18n::Lang, e: &PreviewError) -> String {
    use crate::i18n::{pick, Lang};
    match e {
        PreviewError::IsDir => pick(
            lang,
            "这是一个目录",
            "This is a folder",
        )
        .to_string(),
        PreviewError::TooLarge(size) => {
            if lang == Lang::En {
                format!("File too large ({size}) — preview not supported yet")
            } else {
                format!("文件过大（{size}），暂不支持预览")
            }
        }
        PreviewError::Binary => pick(
            lang,
            "二进制文件，无法以文本预览",
            "Binary file — cannot preview as text",
        )
        .to_string(),
        // 系统错误与界面自带文案都原样显示：它们不是本模块的话，不该改
        PreviewError::Io(msg) => msg.clone(),
        PreviewError::Message(msg) => msg.clone(),
    }
}

/// 文本预览内容。
#[derive(Clone, Debug)]


pub struct PreviewData {
    /// 被打开文件的完整路径（标题栏显示）
    pub path: String,
    /// 已按行切好的内容（限长）
    pub lines: Vec<String>,
    /// 读取失败的原因；有值时窗口内显示它而不是内容（§3.5：**枚举**，文案由界面渲染）
    pub error: Option<PreviewError>,
    /// 是否因超长被截断
    pub truncated: bool,
    /// 滚动偏移（2.4：长文件能翻页，不再只能看前 N 行）。
    /// 夹取逻辑在 `textview::ScrollView` 里只有一份。
    pub scroll: crate::textview::ScrollView,
}

/// 预览单次读取的字节上限：再大就不是"看一眼"而是"打开大文件"了，
/// 而合成器是单线程渲染，读大文件会直接卡住整个界面。
pub(crate) const PREVIEW_MAX_BYTES: u64 = 64 * 1024;
/// 预览最多渲染的行数（超出部分只显示提示）
pub(crate) const PREVIEW_MAX_LINES: usize = 400;

/// 判断读到的字节是否像二进制。
///
/// 不能用 `String::from_utf8` 单独下结论：文件被截断在 64KB 时，
/// 末尾可能只是一个不完整的多字节字符，那是"截断"不是"二进制"。
/// NUL 或控制字符占比过高才判定为二进制。
fn looks_binary(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut control = 0usize;
    for &b in bytes {
        match b {
            0 => return true,
            b'\n' | b'\r' | b'\t' | 0x08 | 0x0b | 0x0c => {}
            1..=7 | 14..=31 | 127 => control += 1,
            _ => {}
        }
    }
    control * 100 > bytes.len() * 5
}

/// 读取一个文件用于预览。二进制文件与超大文件都要给出明确原因，
/// 不能静默显示空白 —— 那和"文件是空的"无法区分。
///
/// 大文件**只读前 64KB** 并在窗口内标"未全部载入"，而不是直接拒绝：
/// 用户点开一个 754.6KB 的 ELF，首先要看到的是"这是二进制文件"，
/// 不是一句误导性的"文件过大"。
pub fn read_preview(path: &str) -> PreviewData {
    use std::io::Read;
    let meta = std::fs::metadata(path);
    if let Ok(m) = &meta {
        if m.is_dir() {
            return PreviewData { path: path.into(), lines: Vec::new(), error: Some(PreviewError::IsDir), truncated: false, scroll: Default::default() };
        }
    }
    let total_len = meta.as_ref().ok().map(|m| m.len());
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            return PreviewData {
                path: path.into(),
                lines: Vec::new(),
                error: Some(PreviewError::Io(e.to_string())),
                truncated: false,
                scroll: Default::default(),
            };
        }
    };
    let mut bytes = Vec::with_capacity(PREVIEW_MAX_BYTES as usize);
    let mut limited = file.take(PREVIEW_MAX_BYTES);
    if let Err(e) = limited.read_to_end(&mut bytes) {
        return PreviewData {
            path: path.into(),
            lines: Vec::new(),
            error: Some(PreviewError::Io(e.to_string())),
            truncated: false,
            scroll: Default::default(),
        };
    }
    if looks_binary(&bytes) {
        return PreviewData { path: path.into(), lines: Vec::new(), error: Some(PreviewError::Binary), truncated: false, scroll: Default::default() };
    }
    // 读满 64KB 时可能是文件被截断在 UTF-8 字符中间：只保留能解码的前缀；
    // 若中间就有非法字节（error_len 为 Some），仍按二进制处理。
    let text = match String::from_utf8(bytes.clone()) {
        Ok(t) => t,
        Err(e) => {
            let utf8 = e.utf8_error();
            let cut_at_eof = utf8.error_len().is_none()
                && total_len.map(|n| n > bytes.len() as u64).unwrap_or(false);
            if cut_at_eof {
                let valid = utf8.valid_up_to();
                String::from_utf8_lossy(&bytes[..valid]).into_owned()
            } else {
                return PreviewData { path: path.into(), lines: Vec::new(), error: Some(PreviewError::Binary), truncated: false, scroll: Default::default() };
            }
        }
    };
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let line_truncated = lines.len() > PREVIEW_MAX_LINES;
    if line_truncated {
        lines.truncate(PREVIEW_MAX_LINES);
    }
    let byte_truncated = total_len.map(|n| n > bytes.len() as u64).unwrap_or(false);
    PreviewData {
        path: path.into(),
        lines,
        error: None,
        truncated: line_truncated || byte_truncated,
        scroll: Default::default(),
    }
}

/// 路径 → 面包屑：(显示名, 目标路径)。Windows 盘符与 Unix 根都处理。
///
/// 纯函数，便于单测 —— 路径解析是最容易出边界 bug 的地方（盘符、根、结尾分隔符）。
pub fn crumbs(path: &str) -> Vec<(String, String)> {
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let mut out = Vec::new();
    let mut acc = String::new();
    for (i, part) in path.split(sep).filter(|s| !s.is_empty()).enumerate() {
        if i == 0 {
            acc = if part.ends_with(':') {
                format!("{part}{sep}")
            } else {
                format!("{sep}{part}")
            };
        } else if acc.ends_with(sep) {
            acc.push_str(part);
        } else {
            acc = format!("{acc}{sep}{part}");
        }
        out.push((part.to_string(), acc.clone()));
    }
    out
}

/// 文本预览窗口一屏能显示多少行。
///
/// **必须与 `draw_preview_content` 的算法一致** —— 主循环用它算翻页步长，
/// 渲染用它算可见区间；两处不一致会导致翻页跳过或重复内容。
pub fn preview_visible_lines(rect: Rect) -> usize {
    const LINE_H: i32 = 18;
    ((rect.h - 20) / LINE_H).max(1) as usize
}

