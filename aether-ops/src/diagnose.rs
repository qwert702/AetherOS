//! 故障诊断报告（M5）：异常事件发生时，把"发生了什么 + 现场数据 + 已采取的行动"
//! 组装成结构化报告，落盘 /tmp/diag/ 并打串口。
//!
//! build_report 是纯函数（输入现场 → 输出报告文本），单测覆盖；
//! 涉及文件的操作只在 main 侧执行。

use crate::monitor::{fmt_size, Metrics};
use aether_ipc::ServiceStatus;

/// 诊断事件类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incident {
    /// 服务退出且已触发/计划自愈
    Crash { unit: String, exit_code: i32 },
    /// 日志异常行
    LogAlert { unit: String, line: String },
    /// 内存压力告警
    MemPressure,
    /// **手动导出**（§5.7 一键诊断包）：不是故障触发的，而是用户主动要一份。
    ///
    /// 单独一个变体而不是"借"某个故障变体：报告的第一行会说"发生了什么"，
    /// 借的话就会谎报一次并不存在的故障 —— 诊断报告的信用全靠"它说的是真的"。
    Manual,
}

/// 组装诊断报告。
/// `heal_note`: 本次已采取的行动描述（可为空）；`log_tail`: 相关服务日志尾部（最新在后）。
pub fn build_report(
    incident: &Incident,
    services: &[ServiceStatus],
    metrics: &Metrics,
    heal_note: &str,
    log_tail: &str,
) -> String {
    let (title, unit) = match incident {
        Incident::Crash { unit, exit_code } => {
            (format!("服务「{unit}」异常退出 (code={exit_code})"), unit.clone())
        }
        Incident::LogAlert { unit, .. } => {
            (format!("服务「{unit}」日志异常"), unit.clone())
        }
        Incident::MemPressure => ("内存压力告警".into(), String::new()),
        // 手动导出：标题必须**说清不是故障**，否则读报告的人会以为系统刚出过事
        Incident::Manual => ("手动导出（用户主动请求，非故障触发）".into(), String::new()),
    };

    let mut r = String::new();
    r.push_str("=== AetherOS 诊断报告 ===\n");
    r.push_str(&format!("[事件] {title}\n"));
    // 触发告警的**那一行原文**：报告里最有价值的就是它 ——
    // 只说"日志异常"等于没说，得让人看到到底是哪一行、错在哪。
    // （这里原来漏了，`line` 参数根本没被使用，是测试在 Linux 下跑起来才发现的）
    if let Incident::LogAlert { line, .. } = incident {
        r.push_str(&format!("[日志] {line}\n"));
    }
    r.push_str(&format!("[时间] 运行 {}s\n", metrics.uptime_secs.unwrap_or(0)));
    match (metrics.mem_avail_mb, metrics.mem_total_mb) {
        (Some(a), Some(t)) => r.push_str(&format!("[内存] 可用 {a}/{t}MB（{:.0}%）\n", a as f32 / t.max(1) as f32 * 100.0)),
        _ => r.push_str("[内存] 未知\n"),
    }
    // 磁盘与内存并列：一张诊断报告里最常被追问的就是"是不是盘满了"，
    // 而要回答它，光有"未知"不够 —— 读不到就明写未知，读到了连容量一起给。
    match metrics.disk {
        Some(d) if d.total_bytes > 0 => r.push_str(&format!(
            "[磁盘] 根分区已用 {}%（剩 {} / {}）{}\n",
            metrics.disk_used_pct().unwrap_or(0),
            fmt_size(d.free_bytes),
            fmt_size(d.total_bytes),
            if metrics.root_ro == Some(true) { " · 只读挂载" } else { "" }
        )),
        _ => r.push_str("[磁盘] 未知\n"),
    }
    r.push_str("[服务] ");
    if services.is_empty() {
        r.push_str("状态不可得\n");
    } else {
        r.push_str(
            &services
                .iter()
                .map(|s| format!("{}={}", s.unit, if s.state == "Running" { "✓" } else { &s.state }))
                .collect::<Vec<_>>()
                .join(" "),
        );
        r.push('\n');
    }
    if !heal_note.is_empty() {
        r.push_str(&format!("[行动] {heal_note}\n"));
    }
    // 相关日志尾部：Crash/LogAlert 取涉事服务，MemPressure 取 aetherd（最可能的相关方）
    let target = match incident {
        Incident::MemPressure => "aetherd".to_string(),
        _ => unit,
    };
    let tail = log_tail.trim();
    if !tail.is_empty() {
        r.push_str(&format!("[日志] {target} 尾部：\n"));
        for line in tail.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev() {
            r.push_str(&format!("  | {line}\n"));
        }
    } else {
        r.push_str(&format!("[日志] {target} 无记录\n"));
    }
    if metrics.mem_pressure() {
        r.push_str("[附注] 内存紧张可能与本事件相关（可用 <10%），建议排查泄漏或增加内存。\n");
    }
    r
}

/// 从一段日志文本取尾部 n 行（保持原顺序）。
pub fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svc(unit: &str, state: &str) -> ServiceStatus {
        // 字段要与 `aether_ipc::ServiceStatus` 同步 —— 这个文件是
        // `#[cfg(target_os = "linux")]`，Windows 上不编译，所以本机 `cargo test`
        // 发现不了漏字段，**只有构建机（Linux）会报错**（2026-09-28 实测）
        ServiceStatus {
            unit: unit.into(),
            state: state.into(),
            pid: None,
            restart: true,
            essential: false,
        }
    }

    #[test]
    fn crash_report_contains_context() {
        let services = vec![svc("aetherd", "Running"), svc("compositor", "Exited { code: -1 }")];
        let m = Metrics { mem_total_mb: Some(512), mem_avail_mb: Some(40), uptime_secs: Some(300), ..Default::default() };
        let r = build_report(
            &Incident::Crash { unit: "compositor".into(), exit_code: -1 },
            &services,
            &m,
            "已自愈重启 (pid=140)",
            "frame 100\nframe 101\nquery failed",
        );
        assert!(r.contains("compositor」异常退出 (code=-1)"));
        assert!(r.contains("运行 300s"));
        assert!(r.contains("可用 40/512MB"));
        assert!(r.contains("已自愈重启"));
        assert!(r.contains("| query failed")); // 尾部 5 行保留最后一行
        assert!(r.contains("内存紧张")); // 40/512 < 10%
    }

    #[test]
    fn log_alert_report_targets_unit() {
        let r = build_report(
            &Incident::LogAlert { unit: "aetherd".into(), line: "ERROR LLM 请求失败".into() },
            &[svc("aetherd", "Running")],
            &Metrics::default(),
            "",
            "",
        );
        assert!(r.contains("aetherd」日志异常"));
        assert!(r.contains("ERROR LLM 请求失败"));
        assert!(r.contains("无记录"));
        assert!(!r.contains("[行动]"));
    }

    #[test]
    fn tail_lines_keeps_order() {
        let t = tail_lines("1\n2\n3\n4\n5\n6", 3);
        assert_eq!(t, "4\n5\n6");
        assert_eq!(tail_lines("", 3), "");
    }
    /// 诊断报告要能回答排障第一问："是不是盘满了"。
    ///
    /// 读不到容量时明写未知 —— 报告里编一个 0% 会让人以为盘是空的。
    #[test]
    fn report_states_disk_usage() {
        let g = 1024 * 1024 * 1024;
        let m = Metrics {
            disk: Some(crate::monitor::DiskStat { total_bytes: 4 * g, free_bytes: g }),
            root_ro: Some(true),
            ..Default::default()
        };
        let r = build_report(&Incident::Manual, &[], &m, "", "");
        assert!(r.contains("[磁盘] 根分区已用 75%"), "{r}");
        assert!(r.contains("· 只读挂载"), "只读必须写出来：{r}");
        let r2 = build_report(&Incident::Manual, &[], &Metrics::default(), "", "");
        assert!(r2.contains("[磁盘] 未知"), "{r2}");
    }

    /// §5.7：手动导出的报告必须**说清不是故障** —— 诊断报告的信用全靠"它说的是真的"。
    #[test]
    fn manual_report_says_it_is_not_an_incident() {        let r = build_report(&Incident::Manual, &[], &crate::monitor::Metrics::default(), "手动导出", "");
        assert!(r.contains("手动导出"), "报告应标明是手动导出：{r}");
        assert!(r.contains("非故障触发"), "必须说清不是故障：{r}");
        // 不能出现"崩溃/告警"这类会把读者带偏的字样
        assert!(!r.contains("崩溃"), "手动导出不该提崩溃：{r}");
    }

}
