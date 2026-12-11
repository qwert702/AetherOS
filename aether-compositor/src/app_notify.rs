//! 通知中心、性能 HUD 与 framebuffer 留白（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 拼 HUD 文本（§5.10）。纯函数：**可单测**，且把"0 毫秒"这个边界钉住。
///
/// 0 毫秒是会真的出现的（第一帧、或计时精度不足）：直接做除法会得到 `inf`，
/// 界面上显示 "inf fps" 比不显示还糟 —— 所以显式判断并显示 0。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // 调用点在 Linux 专属循环里
pub(crate) fn perf_hud_text(frame_ms: f32, rss: &str) -> String {
    let fps = if frame_ms > 0.0 { 1000.0 / frame_ms } else { 0.0 };
    format!("{frame_ms:.1} ms/帧（{fps:.0} fps） · 内存 {rss}")
}

/// 当前进程常驻内存（§5.10 HUD 用）。**拿不到就说拿不到** ——
/// 不显示一个猜测值：HUD 的价值全在"数字是真的"，编一个数字等于把工具废掉。
#[cfg(target_os = "linux")]
pub(crate) fn rss_label() -> String {
    // /proc/self/statm 第 2 个字段 = 常驻页数
    let Ok(s) = std::fs::read_to_string("/proc/self/statm") else {
        return "不可用（读不到 /proc/self/statm）".into();
    };
    let pages: u64 = match s.split_whitespace().nth(1).and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => return "不可用（statm 格式意外）".into(),
    };
    // 页大小固定 4096：不引入 libc 只为拿 sysconf，错了也只是显示偏差
    format!("{:.1} MB", pages as f64 * 4096.0 / 1024.0 / 1024.0)
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn rss_label() -> String {
    "不可用（非 Linux：无 /proc）".into()
}

/// 根分区容量：返回 `(总字节, 普通用户可用字节)`。
///
/// 与 `aether-ops` 的磁盘告警取**同一个来源**（`statvfs("/")` 的 `f_bavail`）：
/// 告警说"剩 3%"、界面说"剩 40%"这种事只要发生一次，两条数字就都不可信了。
/// `f_bsize` 是推荐 IO 大小，不是块大小 —— 乘错会得到离谱的容量，故用 `f_frsize`。
pub(crate) fn disk_usage() -> Option<(u64, u64)> {
    // 走查夹具（与 `text::now_utc_secs` 的 `AETHER_FAKE_UTC` 同一条路数）：
    // Windows 上没有 statvfs，归档截图里这一页只能拍到「不可用（读不到根分区）」
    // —— 那是真实边界，但不是产品常态，拿它当视觉基线等于没基线。
    // 夹具只喂数字，不参与任何判定。
    if let Some(v) = std::env::var("AETHER_FAKE_DISK").ok().as_deref().and_then(parse_disk) {
        return Some(v);
    }
    statvfs_root()
}

/// `"<总字节>:<可用字节>"` → 元组。写错就当作没设（宁可拍真实边界，也不拍一个瞎编的数）。
fn parse_disk(s: &str) -> Option<(u64, u64)> {
    let (a, b) = s.split_once(':')?;
    let total: u64 = a.trim().parse().ok()?;
    let free: u64 = b.trim().parse().ok()?;
    (total > 0 && free <= total).then_some((total, free))
}

#[cfg(target_os = "linux")]
fn statvfs_root() -> Option<(u64, u64)> {
    // SAFETY: statvfs 成功时写满整个结构体；失败时返回非 0，我们不读它的任何字段。
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c"/".as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let unit = st.f_frsize as u64;
    // 极端情况下内核给 0（部分伪文件系统）：这时候乘出来是 0，交给 disk_text 报"不可用"
    Some((
        (st.f_blocks as u64).saturating_mul(unit),
        (st.f_bavail as u64).saturating_mul(unit),
    ))
}

#[cfg(not(target_os = "linux"))]
fn statvfs_root() -> Option<(u64, u64)> {
    None // 非 Linux 没有 statvfs：如实返回"拿不到"，不编一个数字
}

/// 容量的人读写法。单位与 `aether-ops::monitor::fmt_size` 逐字一致 ——
/// 同一条信息在两处显示成 "34.2 GB" / "31.9 GiB" 会让人以为是两个数。
pub(crate) fn fmt_capacity(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    const TIB: u64 = 1024 * GIB;
    if bytes >= TIB {
        format!("{:.1} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 拼「关于 → 存储」那一行（纯函数，**可单测**）。
///
/// 三件事必须说清楚：已用多少、还剩多少、总的多大。只写"剩 8%"是不够的 ——
/// 8% 在 32 GB 上是 2.5 GB，在 2 TB 上是 160 GB，用户要做的决定完全不同。
pub(crate) fn disk_text(total: u64, free: u64, en: bool) -> String {
    if total == 0 {
        return if en {
            "Unavailable (filesystem reports zero size)".to_string()
        } else {
            "不可用（文件系统报告容量为 0）".to_string()
        };
    }
    let free = free.min(total); // 配额/预留会让可用大于总量：clamp，别显示负数已用
    // 四舍五入到整数百分比：整数截断会把 99.6% 显示成 99%，满盘时最需要准的那一格
    let used_pct = (((total - free) as u128 * 200 + total as u128) / (total as u128 * 2)) as u64;
    if en {
        format!(
            "{used_pct}% used · {} free of {}",
            fmt_capacity(free),
            fmt_capacity(total)
        )
    } else {
        format!(
            "已用 {used_pct}% · 剩 {} / {}",
            fmt_capacity(free),
            fmt_capacity(total)
        )
    }
}

/// 息屏 / 亮屏（§3.6）：写内核的 fb blank 接口。
///
/// **不自己在帧缓冲上涂黑**：那只让"画面看起来黑了"，输出与背光照旧 ——
/// 在实机上等于没省电，而用户会以为系统卡死了。写 `blank` 才是真的关输出。
///
/// 失败**不静默**（本项目硬要求）：路径不存在（有些机器是 fb1，或用了别的显示后端）
/// 时打一行日志，让人知道"息屏没生效"，而不是以为设置坏了。
#[cfg(target_os = "linux")]
pub(crate) fn set_fb_blank(on: bool, blanked: &mut bool) {
    if *blanked == on {
        return; // 状态没变就不写：每帧写 sysfs 是无谓的系统调用
    }
    // fb0 覆盖绝大多数单屏机器；找不到就退到 fb1/fb2，都不行则如实报错
    const PATHS: [&str; 3] = [
        "/sys/class/graphics/fb0/blank",
        "/sys/class/graphics/fb1/blank",
        "/sys/class/graphics/fb2/blank",
    ];
    // 4 = FB_BLANK_POWERDOWN（真关输出），0 = FB_BLANK_UNBLANK
    let val = if on { "4" } else { "0" };
    for path in PATHS {
        if std::path::Path::new(path).exists() {
            match std::fs::write(path, val) {
                Ok(()) => {
                    *blanked = on;
                    return;
                }
                Err(e) => {
                    eprintln!("aether-compositor: 息屏写入 {path} 失败: {e}");
                    return;
                }
            }
        }
    }
    eprintln!("aether-compositor: 未找到 /sys/class/graphics/fb*/blank —— 息屏在当前显示后端不生效");
}

/// 非 Linux（开发机预览）：没有 fb 设备，空实现。
#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn set_fb_blank(_on: bool, _blanked: &mut bool) {}

/// 这个窗口是不是通知中心？
///
/// 不能只看标题：英文界面的窗口标题曾经仍写死为「通知」，而标题里带条数
/// 又会随通知增长变化，下一次打开就找不到旧窗口、叠出第二个。这里用预览内容
/// 的固定前缀识别，窗口 chrome 的标题则单独本地化。
fn is_notifications_window(w: &draw::Win) -> bool {
    w.kind == draw::WinKind::Preview
        && w.preview
            .as_ref()
            .map(|p| p.path.starts_with("通知（共 ") || p.path.starts_with("Notifications ("))
            .unwrap_or(false)
}

/// 打开通知中心（§3.2）：**复用文本预览窗口**，不新造 WinKind。
///
/// 为什么不新造一种窗口类型：多一种就要多一套绘制、滚动、命中处理，
/// 而通知列表本来就是"一段只读文本 + 时间戳"—— 预览窗口已经把这套做完了
/// （含长列表滚动）。把它命名为"通知"是**用户可见**的部分，内部复用是实现细节。
///
/// 打开即**清未读**（与所有系统的通知中心一致）：用户既然点开看了，就不该继续标未读。
/// 历史本身**不清**（清空是设置里的另一个动作）。
pub(crate) fn open_notifications(
    desktop: &mut Desktop,
    notifs: &mut notifications::Notifications,
    tz_min: i32,
) -> Option<ToastMsg> {
    let lines: Vec<String> = notifs
        .iter()
        .map(|n| {
            // 时间用用户当前时区显示（与顶栏同一份设置，不另算一套）
            let at = crate::text::clock_fmt(n.at, tz_min, true, false);
            let body = if n.repeat > 1 {
                format!("{}（×{}）", n.msg.text(), n.repeat)
            } else {
                n.msg.text().to_string()
            };
            format!("{} {} {}", at, n.kind.mark(), body)
        })
        .collect();
    let empty = notifs.is_empty();
    let title = crate::i18n::tr("通知", "Notifications").to_string();
    let data = draw::PreviewData {
        // 标题里带总数：用户一眼知道"历史攒了多少"
        path: if crate::i18n::is_en() {
                format!("Notifications ({} total)", notifs.len())
            } else {
                format!("通知（共 {} 条）", notifs.len())
            },
        lines,
        // 空历史显示一句说明，而不是一片空白（让人以为界面坏了）。
        // **两种空要分开说**：从没记过 vs 用户自己关了记录 —— 后者如果只说"还没有通知"，
        // 用户会以为是功能坏了，而其实是他自己关的。
        error: if empty {
            // §3.5：这两句是**界面**说的（通知中心的空态），所以在这里按语言取好，
            // 再交给 `PreviewError::Message` 带着走
            Some(if notifs.enabled() {
                draw::PreviewError::Message(
                    crate::i18n::pick(
                        crate::i18n::lang(),
                        "还没有通知",
                        "No notifications yet",
                    )
                    .to_string(),
                )
            } else {
                draw::PreviewError::Message(
                    crate::i18n::pick(
                        crate::i18n::lang(),
                        "通知记录已关闭（可在 设置 → 通知 打开）",
                        "Notification history is off (enable it in Settings → Notifications)",
                    )
                    .to_string(),
                )
            })
        } else {
            None
        },
        truncated: false,
        scroll: Default::default(),
    };
    // 已经开着通知窗口 → 就地刷新内容（不叠第二个"通知"窗口）
    // 并且要恢复/抬到最前：否则窗口最小化或在别的窗口后面时，
    // 用户点“通知”看起来什么都没发生。
    if let Some(idx) = desktop.wins.iter().position(is_notifications_window) {
        notifs.mark_all_read();
        if let Some(w) = desktop.wins.get_mut(idx) {
            w.preview = Some(data);
            w.title = title;
        }
        restore_if_minimized(desktop, idx);
        activate_window(desktop, idx);
        return None;
    }
    if desktop.wins.len() >= 8 {
        // **窗口没打开就不能清未读**：用户点通知时若窗口已满，他只看到一条
        // “窗口数量已达上限”的提示，通知实际一条都没看到。旧实现先清未读、
        // 再发现开不了，未读标记就凭这次失败的点击消失了。
        return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
    }
    notifs.mark_all_read();
    desktop.wins.push(draw::Win {
        id: new_win_id(),
        rect: Rect { x: 300, y: 120, w: 560, h: 420 },
        target: None,
        title,
        kind: draw::WinKind::Preview,
        app: None,
        floating: true,
        restore: None,
        restore_floating: false,
        minimized_rect: None,
        preview: Some(data),
        browser: None,
        term: None,
        wayland: None,
    });
    desktop.active = desktop.wins.len() - 1;
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 夹具解析：写错要**当作没设** —— 残缺或矛盾的数字被当成容量显示出来，
    /// 用户会拿它判断"要不要清盘"。
    #[test]
    fn fake_disk_parsing() {
        assert_eq!(parse_disk("100:40"), Some((100, 40)));
        assert_eq!(parse_disk(" 100 : 40 "), Some((100, 40)), "两侧空格不算错");
        assert_eq!(parse_disk("100"), None, "缺字段");
        assert_eq!(parse_disk("100:0:2"), None, "字段过多");
        assert_eq!(parse_disk("x:1"), None, "非数字");
        assert_eq!(parse_disk("0:0"), None, "总量为 0");
        assert_eq!(parse_disk("10:20"), None, "可用比总量还多");
    }
}
