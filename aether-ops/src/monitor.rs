//! 巡检与自修复决策核心（平台无关、可单测）。
//!
//! 设计对应项目"罐头探针"原则：决策函数是纯函数（输入状态 → 输出动作），
//! 动作只映射到白名单 IPC 调用（aether-init 7312 的 ServiceControl），
//! 没有字符串拼命令的注入面。

use aether_ipc::{Request, Response, ServiceAction, ServiceStatus};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
// 只有非 Linux（开发自检走回环 TCP）才用得到：Linux 走 Unix socket
#[cfg(not(target_os = "linux"))]
use std::net::TcpStream;
use std::time::Duration;

/// 一轮巡采到的系统指标。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Metrics {
    pub mem_total_mb: Option<u64>,
    pub mem_avail_mb: Option<u64>,
    pub uptime_secs: Option<u64>,
    /// 根分区容量（`statvfs`）。取不到时为 `None` —— 不猜。
    pub disk: Option<DiskStat>,
    /// 根分区是否只读挂载（`/proc/mounts` 里根条目的选项含 `ro`）。
    pub root_ro: Option<bool>,
}

/// 根分区容量。
///
/// `free_bytes` 取的是**非特权可用块**（`f_bavail`）而不是空闲块（`f_bfree`）：
/// ext4 默认给 root 预留 5%，普通写入者拿不到那部分。按 `f_bfree` 算会让人
/// 看到"还有 2 GiB"然后写到 ENOSPC —— 而这套系统上的服务大多不是 root。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskStat {
    pub total_bytes: u64,
    pub free_bytes: u64,
}

/// 剩余比例低于这个值算紧张。
pub const DISK_FREE_PCT_FLOOR: u64 = 5;
/// 剩余绝对量低于这个值也算紧张（小盘 / 某些文件系统在个位数 GiB 时就开始分配困难）。
pub const DISK_FREE_MB_FLOOR: u64 = 256;

impl Metrics {
    /// 内存压力：可用 < 总量的 10% 视为紧张。
    pub fn mem_pressure(&self) -> bool {
        match (self.mem_avail_mb, self.mem_total_mb) {
            (Some(a), Some(t)) if t > 0 => a * 10 < t,
            _ => false,
        }
    }

    /// 磁盘压力：剩余 < 5% **或** < 256 MiB。
    ///
    /// 两个条件都要：只看比例会放过小盘（4 GiB 的盘剩 300 MiB 是 7%，
    /// 但对日志和更新包来说已经很危险）；只看绝对值会放过"大盘剩得多、
    /// 但比例已经很低"的情况（1 TiB 剩 60 GiB 是 6%，其实一晚上日志就能吃掉）。
    pub fn disk_pressure(&self) -> bool {
        let Some(d) = self.disk else { return false };
        if d.total_bytes == 0 {
            return false;
        }
        let free_pct = d.free_bytes.saturating_mul(100) / d.total_bytes;
        free_pct < DISK_FREE_PCT_FLOOR
            || d.free_bytes < DISK_FREE_MB_FLOOR.saturating_mul(1024 * 1024)
    }

    /// 根分区已用百分比（取不到容量时 `None`，而不是编一个 0%）。
    pub fn disk_used_pct(&self) -> Option<u64> {
        let d = self.disk?;
        if d.total_bytes == 0 {
            return None;
        }
        let free = d.free_bytes.min(d.total_bytes);
        Some((d.total_bytes - free).saturating_mul(100) / d.total_bytes)
    }
}

/// 人类可读的字节数（告警行与诊断报告用，一位小数足够）。
pub fn fmt_size(bytes: u64) -> String {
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

/// 从 `/proc/mounts` 文本判断根分区是否只读。
///
/// 只认挂载点正好是 `/` 的那一条，且取**最后一条**：启动早期 `/` 常常先是
/// initramfs 的 ramfs，之后才切到真正的根 —— 内核按实际挂载顺序追加，
/// 所以"最后写的"才是当前生效的那个。没找到就返回 `None`（不猜）。
pub fn parse_root_mount(mounts: &str) -> Option<bool> {
    let mut last = None;
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        // 格式：device mountpoint fstype options dump pass
        if f.len() < 4 || f[1] != "/" {
            continue;
        }
        last = Some(f[3].split(',').any(|o| o == "ro"));
    }
    last
}

/// 自修复动作（执行端只映射白名单 IPC）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealAction {
    RestartService(String),
}

/// 一轮巡检结论：汇报行 + 待执行动作。
#[derive(Debug, Default, PartialEq)]
pub struct Round {
    pub lines: Vec<String>,
    pub actions: Vec<HealAction>,
}

/// 巡检决策：
/// - `Running` 健康；`Stopped` 视为人工停止（不干预，避免和操作者打架）；
/// - `Exited`/`Failed` 请求重启，但同一单元要过 `cooldown_rounds` 轮冷却，
///   且只对 `restart: true` 的服务生效 —— 重启策略以服务定义（aether-init）
///   为唯一事实来源，ops 不再对 `restart: false` 的服务擅自冷拉起（P1-3）；
/// - 关键服务（`essential: true`）异常时输出升级告警行（P1-2）。
/// - `attempts`: unit -> (最近一次触发重启的轮次, 累计次数)
pub fn plan(
    services: &[ServiceStatus],
    metrics: &Metrics,
    attempts: &HashMap<String, (u64, u64)>,
    round: u64,
    cooldown_rounds: u64,
) -> Round {
    let mut r = Round::default();

    for s in services {
        if s.unit == "ops" {
            continue; // 不巡检自身，避免自愈风暴
        }
        if s.state == "Running" {
            continue;
        }
        if s.state == "Stopped" {
            r.lines.push(format!("○ {} 已被人工停止（不干预）", s.unit));
            continue;
        }
        // 关键服务异常：升级告警（无论是否可重启）
        if s.essential {
            r.lines
                .push(format!("‼ 关键服务 {} 异常（状态 {}），需优先排查", s.unit, s.state));
        }
        // 重启策略归 aether-init 服务定义：restart=false 的服务 ops 不冷拉起
        if !s.restart {
            r.lines
                .push(format!("○ {} 状态 {}（重启策略为不重启，不干预）", s.unit, s.state));
            continue;
        }
        let cooling = attempts
            .get(&s.unit)
            .map(|(last, _)| round.saturating_sub(*last) < cooldown_rounds)
            .unwrap_or(false);
        if cooling {
            r.lines
                .push(format!("⚠ {} 状态 {}（自修复冷却中）", s.unit, s.state));
            continue;
        }
        r.actions.push(HealAction::RestartService(s.unit.clone()));
    }

    if metrics.mem_pressure() {
        r.lines.push(format!(
            "⚠ 内存紧张：可用 {}MB / {}MB",
            metrics.mem_avail_mb.unwrap_or(0),
            metrics.mem_total_mb.unwrap_or(0)
        ));
    }
    // 磁盘排在内存之后：内存紧张通常先自愈（重启服务就能回收），
    // 磁盘满了重启多少次都没用 —— 需要人去删东西，所以措辞要说"会失败"。
    if metrics.disk_pressure() {
        let d = metrics.disk.unwrap_or_default();
        r.lines.push(format!(
            "⚠ 磁盘将满：根分区已用 {}%（剩 {} / {}）—— 更新包会解不开、日志会写不进去",
            metrics.disk_used_pct().unwrap_or(0),
            fmt_size(d.free_bytes),
            fmt_size(d.total_bytes)
        ));
    }
    if metrics.root_ro == Some(true) {
        // 这一条与"磁盘满"是两件事：只读挂载通常是内核在 I/O 错误之后做的自保，
        // 此时**还有空间**也照样写不进去。必须先说清成因，否则用户会去删文件。
        r.lines.push(
            "‼ 根分区已只读挂载 —— 内核通常在 I/O 错误后这样自保，此时所有写入都会失败"
                .to_string(),
        );
    }
    r
}

/// 从 /proc/meminfo 与 /proc/uptime 文本解析指标（入参字符串化以便单测）。
pub fn parse_metrics(meminfo: &str, uptime: &str) -> Metrics {
    let mut m = Metrics::default();
    for line in meminfo.lines() {
        let mut it = line.split_whitespace();
        let key = it.next().unwrap_or("");
        let val: Option<u64> = it.next().and_then(|v| v.parse().ok());
        // /proc/meminfo 数值单位 kB
        match key {
            "MemTotal:" => m.mem_total_mb = val.map(|kv| kv / 1024),
            "MemAvailable:" => m.mem_avail_mb = val.map(|kv| kv / 1024),
            _ => {}
        }
    }
    m.uptime_secs = uptime
        .split_whitespace()
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .map(|f| f as u64);
    m
}

#[cfg(target_os = "linux")]
/// 读取本机 /proc 指标（外加根分区容量与挂载选项）。
pub fn read_metrics() -> Metrics {
    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let uptime = std::fs::read_to_string("/proc/uptime").unwrap_or_default();
    let mut m = parse_metrics(&meminfo, &uptime);
    m.disk = root_disk_stat();
    // /proc/mounts 是 /proc/self/mounts 的别名，内核生成的文本，不会有短读；
    // 读不到就留 None —— 宁可"不知道"，也不要默认"没只读"
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        m.root_ro = parse_root_mount(&mounts);
    }
    m
}

#[cfg(target_os = "linux")]
/// 根分区的 `statvfs`。
///
/// 为什么不用"读 `/proc` 某个文件"：容量没有 procfs 接口，`statvfs(2)` 是唯一
/// 不 fork 外部命令就能拿到 `f_bavail` 的办法。`df` 也能算，但那要解析它的文本、
/// 还要处理 `-P` 的换行与设备名里的空格 —— 一个驻留守护进程不该因此多一条 fork 通路。
fn root_disk_stat() -> Option<DiskStat> {
    let path = std::ffi::CString::new("/").ok()?;
    // SAFETY: `buf` 是本栈上的 `statvfs`，路径是有效的 NUL 结尾字符串；
    // 内核只写这块内存，不保留指针。
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(path.as_ptr(), &mut buf) };
    if rc != 0 {
        return None;
    }
    let bs = buf.f_frsize.max(1) as u64;
    Some(DiskStat {
        total_bytes: (buf.f_blocks as u64).saturating_mul(bs),
        free_bytes: (buf.f_bavail as u64).saturating_mul(bs),
    })
}

/// 向 aether-init 发一条请求并取回单个响应。
/// Linux 走 Unix socket（与 aether-init 的 0600 服务控制通道一致）；
/// 非 Linux（开发自检）走回环 TCP。
pub fn call_init(req: &Request) -> anyhow::Result<Response> {
    #[cfg(target_os = "linux")]
    let mut writer = {
        use std::os::unix::net::UnixStream;
        let stream = UnixStream::connect(crate::INIT_SOCKET)?;
        stream.set_read_timeout(Some(Duration::from_secs(8))).ok();
        stream
    };
    #[cfg(not(target_os = "linux"))]
    let mut writer = {
        let addr: std::net::SocketAddr = ([127, 0, 0, 1], aether_ipc::INIT_PORT).into();
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        stream.set_read_timeout(Some(Duration::from_secs(8))).ok();
        stream
    };
    writer.write_all(aether_ipc::encode(req).as_bytes())?;
    let mut line = String::new();
    BufReader::new(writer).read_line(&mut line)?;
    // 直接返回即可：`decode` 已经是 `anyhow::Result<Response>`，
    // 再包一层 `Ok(..?)` 是等价但多余的一层（clippy needless_question_mark）
    aether_ipc::decode::<Response>(&line)
}

/// 查询全部服务状态（SysInfo → aether-init）。
pub fn query_services() -> anyhow::Result<Vec<ServiceStatus>> {
    match call_init(&Request::SysInfo {
        scope: aether_ipc::SysInfoScope::Services,
    })? {
        Response::SysInfo(report) => Ok(report.services),
        Response::Error { message, .. } => Err(anyhow::anyhow!(message)),
        _ => Err(anyhow::anyhow!("aether-init 返回了意外响应")),
    }
}

/// 执行服务控制动作。
pub fn service_control(unit: &str, action: ServiceAction) -> anyhow::Result<String> {
    // §3.5：这条回执进的是**本守护进程的串口日志**（不是界面），
    // 所以固定用中文 —— 与本工具其余日志保持一致，不引入第二种语言。
    match call_init(&Request::ServiceControl {
        unit: unit.to_string(),
        action,
        en: false,
    })? {
        Response::ServiceAck { ok, message, .. } if ok => Ok(message),
        Response::ServiceAck { message, .. } => Err(anyhow::anyhow!(message)),
        Response::Error { message, .. } => Err(anyhow::anyhow!(message)),
        _ => Err(anyhow::anyhow!("aether-init 返回了意外响应")),
    }
}

/// 服务日志目录（与 aether-init logtee 保持一致；持久化时在真磁盘上）。
pub const LOG_DIR: &str = "/var/log/aether";

/// 日志异常模式（字面量罐头；命中即告警）。
pub const ALERT_PATTERNS: [&str; 5] =
    ["panic", "Segmentation fault", "ERROR", "查询失败", "无法连接"];

/// 增量扫描一段新增日志文本，返回命中的告警行（每行截断到 120 字符）。
pub fn scan_new_lines(new_text: &str) -> Vec<String> {
    new_text
        .lines()
        .filter(|l| ALERT_PATTERNS.iter().any(|p| l.contains(p)))
        .map(|l| l.chars().take(120).collect())
        .collect()
}

/// 日志监听器：按文件维护读取偏移，每轮只扫新增内容（文件变小视为轮转/截断，从头重扫）。
#[derive(Default)]
pub struct LogWatch {
    offsets: std::collections::HashMap<String, u64>,
}

impl LogWatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// 扫描目录下所有 .log 文件的新增内容；`skip` 为要跳过的单元名（ops 自身，防自告警循环）。
    /// 返回 (单元名, 告警行) 列表。
    pub fn scan_dir(&mut self, dir: &str, skip: &str) -> Vec<(String, String)> {
        let mut alerts = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return alerts;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // 不跟随符号链接（2026-10-02 审计 L-2）：日志目录里放一个
            // `aetherd.log -> /etc/shadow`，就会让 ops 把目标文件的内容读进
            // 诊断报告并落到 /var/diag。用 symlink_metadata 判"路径本身"的类型。
            //
            // 取不到元数据时**也跳过**（代码审查指出原来这里是 fail-open）：
            // "读不到类型"与"不是符号链接"是两件事，而这一层的取舍是宁可漏读一个日志，
            // 也不要冒读进任意文件的风险。
            match std::fs::symlink_metadata(&path) {
                Ok(md) if !md.file_type().is_symlink() => {}
                _ => continue,
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if path.extension().and_then(|e| e.to_str()) != Some("log") || name == skip {
                continue;
            }
            let Ok(mut file) = std::fs::File::open(&path) else { continue };
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            let offset = self.offsets.entry(name.to_string()).or_insert(0);
            if len < *offset {
                *offset = 0; // 截断/轮转
            }
            if len == *offset {
                continue;
            }
            use std::io::{Read, Seek, SeekFrom};
            // 复用上面已打开的句柄：失败降级为跳过本轮，绝不 panic
            if file.seek(SeekFrom::Start(*offset)).is_err() {
                continue;
            }
            // 按**字节**读、再按 UTF-8 有损解码（2026-10-02 审计 M-6）。
            //
            // 原来用 `read_to_string`：遇到非 UTF-8 就 `continue`，而**偏移不推进** ——
            // 于是日志里只要有一个坏字节（终端输出、崩溃转储、被截断的多字节字符），
            // 这个文件就**从此永远扫不到**，后面的告警全部丢失。有损解码把坏字节
            // 变成 U+FFFD，字面量匹配不受影响，而偏移照常前进。
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_err() {
                continue; // 只有真的读失败才跳过（偏移不动，下一轮重试）
            }
            // 偏移推进按实际读取字节数：metadata 与读取之间文件增长时不会重复扫描
            *offset += buf.len() as u64;
            let text = String::from_utf8_lossy(&buf);
            for line in scan_new_lines(&text) {
                alerts.push((name.to_string(), line));
            }
        }
        alerts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svc(unit: &str, state: &str) -> ServiceStatus {
        ServiceStatus {
            unit: unit.into(),
            state: state.into(),
            pid: None,
            restart: true,
            essential: false,
        }
    }

    /// M-6 回归：日志里出现非 UTF-8 字节时，**偏移必须照常推进**。
    ///
    /// 修复前的行为：`read_to_string` 失败 → `continue` 且偏移不动 ⇒ 这个文件
    /// 从此永远扫不到（一个坏字节让后面的所有告警消失）。这里在坏字节**之后**
    /// 写一行告警，它必须被扫出来。
    #[test]
    fn non_utf8_log_still_advances_and_finds_later_alerts() {
        let dir = std::env::temp_dir().join("aether-ops-m6");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("aetherd.log");

        // 坏字节 + 换行 + 一行会命中的告警
        let mut data = vec![0xFFu8, 0xFE, b'\n'];
        data.extend_from_slice("panic: 故意构造的告警行\n".as_bytes());
        std::fs::write(&log, &data).unwrap();

        let mut w = LogWatch::new();
        let first = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert!(
            first.iter().any(|(_, l)| l.contains("panic")),
            "坏字节之后的那行告警必须被扫到，实得 {first:?}"
        );
        // 第二轮：没有新增内容 ⇒ 不应重复上报（偏移确实推进了）
        let second = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert!(second.is_empty(), "偏移未推进会导致重复上报，实得 {second:?}");

        // 追加一行再扫：只报新增的那行
        let mut more = std::fs::read(&log).unwrap();
        more.extend_from_slice("ERROR 又一条告警\n".as_bytes());
        std::fs::write(&log, &more).unwrap();
        let third = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert_eq!(third.len(), 1, "应只报新增的一行，实得 {third:?}");
        assert!(third[0].1.contains("又一条告警"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn healthy_desktop_is_noop() {
        let services = vec![
            svc("network", "Running"),
            svc("aetherd", "Running"),
            svc("compositor", "Running"),
        ];
        let r = plan(&services, &Metrics::default(), &HashMap::new(), 1, 20);
        assert!(r.actions.is_empty());
        assert!(r.lines.is_empty());
    }

    #[test]
    fn crashed_service_triggers_restart() {
        let services = vec![svc("aetherd", "Exited { code: 101 }")];
        let r = plan(&services, &Metrics::default(), &HashMap::new(), 1, 20);
        assert_eq!(r.actions, vec![HealAction::RestartService("aetherd".into())]);
    }

    #[test]
    fn cooldown_suppresses_repeat_restart() {
        let services = vec![svc("aetherd", "Failed { reason: boom }")];
        let mut attempts = HashMap::new();
        attempts.insert("aetherd".into(), (0, 1));
        // 轮次 5，冷却 20 轮 → 抑制
        let r = plan(&services, &Metrics::default(), &attempts, 5, 20);
        assert!(r.actions.is_empty());
        // 轮次 25 → 冷却已过，再次触发
        let r = plan(&services, &Metrics::default(), &attempts, 25, 20);
        assert_eq!(r.actions.len(), 1);
    }

    #[test]
    fn manually_stopped_is_left_alone() {
        let services = vec![svc("getty", "Stopped")];
        let r = plan(&services, &Metrics::default(), &HashMap::new(), 1, 20);
        assert!(r.actions.is_empty());
        assert!(r.lines[0].contains("人工停止"));
    }

    #[test]
    fn ops_never_self_heals() {
        let services = vec![svc("ops", "Exited { code: 1 }")];
        let r = plan(&services, &Metrics::default(), &HashMap::new(), 1, 20);
        assert!(r.actions.is_empty());
    }

    #[test]
    fn no_restart_policy_is_respected() {
        // 服务定义 restart=false：ops 不得冷拉起（P1-3）
        let mut s = svc("compositor", "Exited { code: 101 }");
        s.restart = false;
        let r = plan(&[s], &Metrics::default(), &HashMap::new(), 1, 20);
        assert!(r.actions.is_empty());
        assert!(r.lines.iter().any(|l| l.contains("不重启")));
    }

    #[test]
    fn essential_crash_escalates() {
        // 关键服务崩溃：输出升级告警行（P1-2）
        let mut s = svc("aetherd", "Exited { code: 101 }");
        s.essential = true;
        let r = plan(&[s], &Metrics::default(), &HashMap::new(), 1, 20);
        assert!(r.lines.iter().any(|l| l.contains("关键服务")));
        assert_eq!(r.actions.len(), 1); // 仍然重启（restart 默认 true）
    }

    #[test]
    fn mem_pressure_detected() {
        let m = parse_metrics(
            "MemTotal:        524288 kB\nMemFree:          102400 kB\nMemAvailable:      40960 kB\n",
            "123.45 678.90",
        );
        assert_eq!(m.mem_total_mb, Some(512));
        assert_eq!(m.mem_avail_mb, Some(40));
        assert_eq!(m.uptime_secs, Some(123));
        assert!(m.mem_pressure());
        let ok = Metrics { mem_total_mb: Some(512), mem_avail_mb: Some(200), ..Default::default() };
        assert!(!ok.mem_pressure());
    }

    fn disk(total_mib: u64, free_mib: u64) -> Metrics {
        Metrics {
            disk: Some(DiskStat { total_bytes: total_mib * 1024 * 1024, free_bytes: free_mib * 1024 * 1024 }),
            ..Default::default()
        }
    }

    /// 比例与绝对下限**各自**都要能单独触发 —— 任一失效都意味着某类机器漏报。
    #[test]
    fn disk_pressure_uses_ratio_or_absolute_floor() {
        // 比例触发：1 TiB 剩 40 GiB ≈ 3.9%
        assert!(disk(1024 * 1024, 40 * 1024).disk_pressure(), "剩 40/1048576 MiB ≈ 3.9% 应触发");
        // 绝对下限触发：4 GiB 剩 250 MiB = 6.1%（比例不报），但低于 256 MiB 也要报
        assert!(disk(4096, 250).disk_pressure(), "4 GiB 剩 250 MiB 应触发（绝对下限）");
        // 都不触发
        assert!(!disk(4096, 300).disk_pressure(), "4 GiB 剩 300 MiB（7.3%）不该触发");
        assert!(!disk(1024 * 1024, 80 * 1024).disk_pressure(), "1 TiB 剩 80 GiB 不该触发");
        // 取不到容量：不猜、不报（误报会让人去查一个并不存在的问题）
        assert!(!Metrics::default().disk_pressure());
        // total=0 是"读到了但字段为 0"的异常值，除零防护
        assert!(!Metrics { disk: Some(DiskStat::default()), ..Default::default() }.disk_pressure());
        assert_eq!(Metrics { disk: Some(DiskStat::default()), ..Default::default() }.disk_used_pct(), None);
        assert_eq!(disk(1000, 250).disk_used_pct(), Some(75));
    }

    /// 只认挂载点正好是 `/` 的条目，且取最后一条（早期 / 是 ramfs，之后才切真根）。
    #[test]
    fn root_mount_readonly_is_parsed_from_mounts() {
        let rw = "proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0\n/dev/sda1 / ext4 rw,relatime 0 0\n";
        assert_eq!(parse_root_mount(rw), Some(false), "根是 rw");
        let ro = "proc /proc proc rw 0 0\n/dev/sda1 / ext4 ro,relatime 0 0\n";
        assert_eq!(parse_root_mount(ro), Some(true), "根是 ro");
        // 早期 ramfs 的 / 在前，真正的根在后 → 以最后一条为准
        let both = "rootfs / rootfs rw 0 0\n/dev/sda1 / ext4 rw,errors=remount-ro 0 0\n/dev/sda1 / ext4 ro 0 0\n";
        assert_eq!(parse_root_mount(both), Some(true), "最后一条决定当前状态");
        // `errors=remount-ro` 里含 "ro" 字样，但不是 ro 标志 → 不能被误判
        let tricky = "/dev/sda1 / ext4 rw,errors=remount-ro 0 0\n";
        assert_eq!(parse_root_mount(tricky), Some(false), "errors=remount-ro 不等于已只读");
        // 只有 /proc、没有根条目 → None
        assert_eq!(parse_root_mount("proc /proc proc rw 0 0\n"), None);
        assert_eq!(parse_root_mount(""), None);
    }

    #[test]
    fn disk_pressure_and_readonly_show_up_in_plan() {
        let mut m = disk(4096, 100);
        m.root_ro = Some(true);
        let r = plan(&[], &m, &HashMap::new(), 1, 20);
        assert!(r.lines.iter().any(|l| l.contains("磁盘将满")), "{:?}", r.lines);
        assert!(r.lines.iter().any(|l| l.contains("已用 97%")), "{:?}", r.lines);
        assert!(r.lines.iter().any(|l| l.contains("只读挂载")), "{:?}", r.lines);
        // 只读挂载不等于"空间不够"：报告里两条都要能分开出现
        let mut ro_only = disk(4096, 2000);
        ro_only.root_ro = Some(true);
        let r = plan(&[], &ro_only, &HashMap::new(), 1, 20);
        assert_eq!(r.lines.len(), 1, "只应报只读：{:?}", r.lines);
    }

    #[test]
    fn fmt_size_picks_a_readable_unit() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(2048), "2 KiB");
        assert_eq!(fmt_size(3 * 1024 * 1024), "3 MiB");
        assert_eq!(fmt_size(1536 * 1024 * 1024), "1.5 GiB");
        assert_eq!(fmt_size(2 * 1024 * 1024 * 1024 * 1024), "2.0 TiB");
    }

    #[test]
    fn log_scan_hits_literals_only() {
        // 模式是**字面量罐头**（见 ALERT_PATTERNS），不猜语义：
        // 实机上那行 `[aetherd] ERROR LLM 请求失败（…）` 之所以被捕获，
        // 是因为它含 "ERROR"，不是因为 "请求失败"（模式里没有这个词）
        let alerts = scan_new_lines(
            "starting ok\nthread 'main' panicked at foo\n[aetherd] ERROR LLM 请求失败: timeout\nnothing wrong here\n",
        );
        assert_eq!(alerts.len(), 2);
        assert!(alerts[0].contains("panicked"));
        assert!(alerts[1].contains("ERROR"));
        assert!(scan_new_lines("all good\n").is_empty());
        // 只有"请求失败"、没有 ERROR 的行**不该**告警 —— 这正是 literals_only 的含义
        assert!(
            scan_new_lines("LLM 请求失败: timeout\n").is_empty(),
            "模式里没有「请求失败」，不该命中"
        );
        // 其余字面量也要能命中
        assert_eq!(scan_new_lines("x Segmentation fault y\n").len(), 1);
        assert_eq!(scan_new_lines("aether-ops: 服务状态查询失败\n").len(), 1);
    }

    #[test]
    fn log_watch_incremental_and_skip_self() {
        let dir = std::env::temp_dir().join(format!("aether-ops-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aetherd.log"), "[aetherd] 通道: Local\n").unwrap();
        std::fs::write(dir.join("ops.log"), "ops: 自修复 → 重启 x 失败\n").unwrap();

        let mut w = LogWatch::new();
        let alerts = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert!(alerts.is_empty(), "正常行不告警");

        // 追加异常行 → 下一轮扫到
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(dir.join("aetherd.log")).unwrap();
        f.write_all("[aetherd] LLM 无法连接: refused\n".as_bytes()).unwrap();
        let alerts = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].0, "aetherd");
        assert!(alerts[0].1.contains("无法连接"));

        // 已扫过的不再重复告警
        let alerts = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert!(alerts.is_empty());

        // 文件截断 → 从头重扫
        std::fs::write(dir.join("aetherd.log"), "panic: boom\n").unwrap();
        let alerts = w.scan_dir(dir.to_str().unwrap(), "ops");
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].1.contains("panic"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
