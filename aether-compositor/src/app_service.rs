//! 与 aetherd 的服务调用：重启网络、可移动设备、显示、更新、快照、时间、策略、DNS。
//!
//! 从 `app_main.rs` 拆出（2026-12-02），**行为不变**：函数体逐字未改。
//! 这些函数的共同形态是「起一个线程 → 走 IPC → 把结果塞回 mpsc 交给主循环」，
//! 与窗口/绘制状态零耦合，所以能整块搬走。
//!
//! 平台差异照旧：`fetch_removables` 等带 `#[cfg(target_os = "linux")]`，
//! 非 Linux 构建里这些函数不参与编译。

use super::*;

/// 请求 aetherd 控制一个服务（当前只用于「重启网络」）。
///
/// **为什么不在合成器里直接改系统**：改系统状态是 aetherd / init 的职责，合成器只画界面。
/// 所以走 `Request::ServiceControl` —— 协议里本来就有这个变体，**不需要新增 IPC**。
///
/// 与剪贴板同步同一套路：独立线程 + 超时 + 结果回到主循环（绝不阻塞渲染）。
/// 改系统状态必须来自**已注册的 UI 通道**（服务端会 403），所以先 `register_ui`。
///
/// 调用点在 Linux 的 fbdev 循环里（设置命中处理），非 Linux 目标允许未使用。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn control_service(tx: mpsc::Sender<AiEvent>, unit: &'static str, action: aether_ipc::ServiceAction) {
    std::thread::spawn(move || {
        let run = || -> anyhow::Result<Response> {
            let mut stream = IpcStream::connect(Duration::from_secs(2))?;
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut reader = BufReader::new(stream.try_clone()?);
            register_ui(&mut stream, &mut reader)?;
            stream.write_all(
                aether_ipc::encode(&Request::ServiceControl {
                    unit: unit.to_string(),
                    action,
                    en: crate::i18n::is_en(),
                })
                .as_bytes(),
            )?;
            let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
            serde_json::from_str::<Response>(line.trim()).map_err(|e| anyhow::anyhow!("解析响应失败: {e}"))
        };
        let ev = match run() {
            Ok(Response::ServiceAck { unit, ok, message }) => AiEvent::ToolDone {
                ok,
                output: format!("{unit}：{message}"),
                origin: ConfirmOrigin::Ai,
            },
            Ok(_) => AiEvent::ToolDone {
                ok: false,
                output: "重启网络：收到意外响应".to_string(),
                origin: ConfirmOrigin::Ai,
            },
            Err(e) => AiEvent::ToolDone {
                ok: false,
                output: format!("重启网络失败：{e}"),
                origin: ConfirmOrigin::Ai,
            },
        };
        let _ = tx.send(ev);
    });
}

/// 扫描可移动设备（§3.7）。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_removables(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::ListRemovable) {
            Ok(Response::RemovableList { devices }) => AiEvent::RemovablesLoaded { devices },
            Ok(Response::Error { code, message }) => AiEvent::RemovableAck {
                ok: false,
                message: format!("扫描可移动设备被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::RemovableAck {
                ok: false,
                message: "扫描可移动设备：收到意外响应".into(),
            },
            Err(e) => AiEvent::RemovableAck {
                ok: false,
                message: format!("连接 aetherd 失败：{e}"),
            },
        };
        let _ = tx.send(ev);
    });
}

/// 统计主目录占用（§3.9 存储页）。**后台线程**：`read_dir` 是阻塞 IO，
/// 主目录里放着一份 40 万文件的构建产物时，同步扫会冻住整帧（连鼠标都不动）。
///
/// 两个平台都能跑：只用 `std::fs`，不像其他 `fetch_*` 要连 aetherd。
/// 不做 IPC 是有意的 —— 这是**只读的元数据**，看一眼大小不需要系统权限，
/// 也不该为一个只读页面在协议里加一个变体。删除则相反，必须走 aetherd。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn fetch_storage(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match crate::storage::scan_home(crate::storage::MAX_ITEMS) {
            Some(scan) => {
                AiEvent::StorageScanned {
                    root: scan.root,
                    items: scan.items.into_iter().map(|i| (i.name, i.bytes)).collect(),
                    truncated: scan.truncated,
                    error: None,
                }
            }
            None => AiEvent::StorageScanned {
                root: String::new(),
                items: Vec::new(),
                truncated: false,
                error: Some("找不到主目录（HOME / USERPROFILE 都没设）".to_string()),
            },
        };
        let _ = tx.send(ev);
    });
}

/// 抓一个网页（浏览器通道）。**后台线程**：网络等待最长 15 秒，
/// 不能占住合成器的事件循环（否则这 15 秒里连鼠标都是冻的）。
///
/// 合成器自己不做 HTTP：它没有 TLS 栈。网络出口只有 aetherd 一处 ——
/// 地址闸/跳转闸/体积闸也只在那一处，才不会各算一套。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_page(tx: mpsc::Sender<AiEvent>, url: String) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::FetchPage { url, max_chars: None }) {
            Ok(Response::PageFetched {
                ok,
                final_url,
                title,
                text,
                links,
                message,
            }) => AiEvent::PageFetched {
                ok,
                final_url,
                title,
                text,
                links: links.into_iter().map(|l| (l.text, l.url)).collect(),
                message,
            },
            Ok(Response::Error { code, message }) => AiEvent::PageFetched {
                ok: false,
                final_url: String::new(),
                title: String::new(),
                text: String::new(),
                links: Vec::new(),
                message: format!("被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::PageFetched {
                ok: false,
                final_url: String::new(),
                title: String::new(),
                text: String::new(),
                links: Vec::new(),
                message: "打开网页：收到意外响应".into(),
            },
            Err(e) => AiEvent::PageFetched {
                ok: false,
                final_url: String::new(),
                title: String::new(),
                text: String::new(),
                links: Vec::new(),
                message: format!("连接 aetherd 失败：{e}"),
            },
        };
        let _ = tx.send(ev);
    });
}

/// 挂载或卸载一个可移动设备（§3.7）。**只传设备名**，能挂不能挂由 aetherd 判。
#[cfg(target_os = "linux")]
pub(crate) fn toggle_removable(tx: mpsc::Sender<AiEvent>, dev: String, mount: bool) {
    std::thread::spawn(move || {
        let req = if mount {
            Request::MountRemovable { dev }
        } else {
            Request::UnmountRemovable { dev }
        };
        let ev = match admin_request(&req) {
            Ok(Response::RemovableAck { ok, message }) => AiEvent::RemovableAck { ok, message },
            Ok(Response::Error { code, message }) => AiEvent::RemovableAck {
                ok: false,
                message: format!("被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::RemovableAck {
                ok: false,
                message: "挂载/卸载：收到意外响应".into(),
            },
            Err(e) => AiEvent::RemovableAck {
                ok: false,
                message: format!("连接 aetherd 失败：{e}"),
            },
        };
        let _ = tx.send(ev);
    });
}

/// 取一次显示输出（§3.8）。**只读**：本系统不驱动第二个输出，这里只是如实报告。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_displays(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::GetDisplays) {
            Ok(Response::DisplayList { driven_index, outputs }) => {
                AiEvent::DisplaysLoaded { driven_index, outputs }
            }
            // 失败就把列表清空 + 标记已读：界面会显示「没有读到」
            // （比一直显示「正在读取…」诚实 —— 读取确实结束了，只是没成功）
            Ok(Response::Error { code, message }) => {
                eprintln!("aether-compositor: 读取显示输出被拒绝（{code}）：{message}");
                AiEvent::DisplaysLoaded { driven_index: 0, outputs: Vec::new() }
            }
            Ok(_) => AiEvent::DisplaysLoaded { driven_index: 0, outputs: Vec::new() },
            Err(e) => {
                eprintln!("aether-compositor: 读取显示输出失败：{e}");
                AiEvent::DisplaysLoaded { driven_index: 0, outputs: Vec::new() }
            }
        };
        let _ = tx.send(ev);
    });
}

/// 取一次更新列表（§3.1）。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_updates(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::ListUpdates) {
            Ok(Response::UpdateList { packages, current_version, staged_version }) => {
                AiEvent::UpdatesLoaded {
                    packages,
                    current: current_version,
                    staged: staged_version,
                }
            }
            Ok(Response::Error { code, message }) => AiEvent::UpdateResult {
                ok: false,
                message: format!("读取更新列表被拒绝（{code}）：{message}"),
                version: None,
            },
            Ok(_) => AiEvent::UpdateResult {
                ok: false,
                message: "读取更新列表：收到意外响应".into(),
                version: None,
            },
            Err(e) => AiEvent::UpdateResult {
                ok: false,
                message: format!("连接 aetherd 失败：{e}"),
                version: None,
            },
        };
        let _ = tx.send(ev);
    });
}

/// 暂存一个更新包（§3.1）。**版本与哈希由 aetherd 校验** —— 这里只传包名。
#[cfg(target_os = "linux")]
pub(crate) fn stage_update(tx: mpsc::Sender<AiEvent>, name: String) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::StageUpdate { name }) {
            Ok(Response::UpdateStaged { ok, message, version }) => {
                AiEvent::UpdateResult { ok, message, version }
            }
            Ok(Response::Error { code, message }) => AiEvent::UpdateResult {
                ok: false,
                message: format!("被拒绝（{code}）：{message}"),
                version: None,
            },
            Ok(_) => AiEvent::UpdateResult {
                ok: false,
                message: "暂存更新：收到意外响应".into(),
                version: None,
            },
            Err(e) => AiEvent::UpdateResult {
                ok: false,
                message: format!("连接 aetherd 失败：{e}"),
                version: None,
            },
        };
        let _ = tx.send(ev);
    });
}

/// 取一次快照清单（§5.6）。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_snapshots(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::GetSnapshots) {
            Ok(Response::SnapshotList { items }) => AiEvent::SnapshotsLoaded(items),
            Ok(Response::Error { code, message }) => {
                AiEvent::SnapshotDone { ok: false, message: format!("读取快照被拒绝（{code}）：{message}"), notes: Vec::new() }
            }
            Ok(_) => AiEvent::SnapshotDone { ok: false, message: "读取快照：收到意外响应".into(), notes: Vec::new() },
            Err(e) => AiEvent::SnapshotDone { ok: false, message: format!("连接 aetherd 失败：{e}"), notes: Vec::new() },
        };
        let _ = tx.send(ev);
    });
}

/// 创建一个配置快照（§5.6）。
#[cfg(target_os = "linux")]
pub(crate) fn create_snapshot(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::CreateSnapshot) {
            Ok(Response::SnapshotAck { ok, message, notes }) => AiEvent::SnapshotDone { ok, message, notes },
            Ok(Response::Error { code, message }) => {
                AiEvent::SnapshotDone { ok: false, message: format!("被拒绝（{code}）：{message}"), notes: Vec::new() }
            }
            Ok(_) => AiEvent::SnapshotDone { ok: false, message: "创建快照：收到意外响应".into(), notes: Vec::new() },
            Err(e) => AiEvent::SnapshotDone { ok: false, message: format!("连接 aetherd 失败：{e}"), notes: Vec::new() },
        };
        let _ = tx.send(ev);
    });
}

/// 回滚到某个快照（§5.6）。**只应由两步确认的第二步调用。**
#[cfg(target_os = "linux")]
pub(crate) fn restore_snapshot(tx: mpsc::Sender<AiEvent>, id: String) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::RestoreSnapshot { id }) {
            Ok(Response::SnapshotAck { ok, message, notes }) => AiEvent::SnapshotDone { ok, message, notes },
            Ok(Response::Error { code, message }) => {
                AiEvent::SnapshotDone { ok: false, message: format!("被拒绝（{code}）：{message}"), notes: Vec::new() }
            }
            Ok(_) => AiEvent::SnapshotDone { ok: false, message: "回滚：收到意外响应".into(), notes: Vec::new() },
            Err(e) => AiEvent::SnapshotDone { ok: false, message: format!("连接 aetherd 失败：{e}"), notes: Vec::new() },
        };
        let _ = tx.send(ev);
    });
}

/// 取一次时间同步状态（§3.3）。与 `fetch_policy` 同一套路。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_time_status(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::GetTimeStatus) {
            Ok(Response::TimeStatus { timezone, last_offset_ms, last_sync_unix }) => {
                AiEvent::TimeStatus { timezone, last_offset_ms, last_sync_unix }
            }
            Ok(Response::Error { code, message }) => {
                AiEvent::PolicyFailed(format!("读取时间状态被拒绝（{code}）：{message}"))
            }
            Ok(_) => AiEvent::PolicyFailed("读取时间状态：收到意外响应".into()),
            Err(e) => AiEvent::PolicyFailed(format!("连接 aetherd 失败：{e}")),
        };
        let _ = tx.send(ev);
    });
}

/// 立刻对一次时（§3.3）。服务端可能阻塞几秒（等 NTP 响应），所以放独立线程。
#[cfg(target_os = "linux")]
pub(crate) fn sync_time_now(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::SyncTime) {
            // 只取 ok/message：偏移数值服务端已经写进 message（见 TimeSynced 的说明）
            Ok(Response::TimeSync { ok, message, .. }) => AiEvent::TimeSynced { ok, message },
            Ok(Response::Error { code, message }) => AiEvent::TimeSynced {
                ok: false,
                message: format!("被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::TimeSynced { ok: false, message: "对时：收到意外响应".into() },
            Err(e) => AiEvent::TimeSynced {
                ok: false,
                message: format!("连接 aetherd 失败：{e}"),
            },
        };
        let _ = tx.send(ev);
    });
}

/// 把时区写进系统（§3.3）。
#[cfg(target_os = "linux")]
pub(crate) fn write_timezone(tx: mpsc::Sender<AiEvent>, name: String) {
    std::thread::spawn(move || {
        let ev = match admin_request(&Request::SetTimezone { name }) {
            Ok(Response::SettingAck { ok, message, .. }) => AiEvent::TimezoneSet { ok, message },
            Ok(Response::Error { code, message }) => {
                AiEvent::TimezoneSet { ok: false, message: format!("被拒绝（{code}）：{message}") }
            }
            Ok(_) => AiEvent::TimezoneSet { ok: false, message: "写时区：收到意外响应".into() },
            Err(e) => AiEvent::TimezoneSet { ok: false, message: format!("连接 aetherd 失败：{e}") },
        };
        let _ = tx.send(ev);
    });
}

/// 发一个"管理类"请求并读回执（时间、快照这些共用同一段接线）。
///
/// 原本叫 `time_request` —— 快照也用它之后就改名了：名字要跟着职责走，
/// 否则下一个人会以为它只能问时间。
#[cfg(target_os = "linux")]
pub(crate) fn admin_request(req: &Request) -> anyhow::Result<Response> {
    let mut stream = IpcStream::connect(Duration::from_secs(2))?;
    // 对时要等网络（服务端最长几秒），给足读超时
    stream.set_read_timeout(Some(Duration::from_secs(20))).ok();
    let mut reader = BufReader::new(stream.try_clone()?);
    register_ui(&mut stream, &mut reader)?;
    stream.write_all(aether_ipc::encode(req).as_bytes())?;
    let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
    aether_ipc::decode::<Response>(&line)
}

/// 取一次权限策略（§5.3）。与 `set_dns` 同一套路：独立线程 + 超时 + 事件回执。
///
/// 需要已注册的 UI 通道（服务端会 403）—— 策略决定"什么能自动执行"，
/// 能读它就知道系统的安全边界长什么样。
#[cfg(target_os = "linux")]
pub(crate) fn fetch_policy(tx: mpsc::Sender<AiEvent>) {
    std::thread::spawn(move || {
        let run = || -> anyhow::Result<Response> {
            let mut stream = IpcStream::connect(Duration::from_secs(2))?;
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut reader = BufReader::new(stream.try_clone()?);
            register_ui(&mut stream, &mut reader)?;
            stream.write_all(aether_ipc::encode(&Request::GetPolicy).as_bytes())?;
            let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
            serde_json::from_str::<Response>(line.trim()).map_err(|e| anyhow::anyhow!("解析响应失败: {e}"))
        };
        let ev = match run() {
            Ok(Response::PolicyList { entries }) => AiEvent::PolicyLoaded(entries),
            Ok(Response::Error { code, message }) => {
                AiEvent::PolicyFailed(format!("被拒绝（{code}）：{message}"))
            }
            Ok(_) => AiEvent::PolicyFailed("收到意外响应".into()),
            Err(e) => AiEvent::PolicyFailed(format!("连接 aetherd 失败：{e}")),
        };
        let _ = tx.send(ev);
    });
}

/// 写一个工具的策略（§5.3）。回执里带上"写成了什么"，视图据此更新那一行 ——
/// **本地不先改**：显示成已生效而服务端没写成功，是最难查的一类问题。
#[cfg(target_os = "linux")]
pub(crate) fn save_tool_policy(
    tx: mpsc::Sender<AiEvent>,
    tool: String,
    policy: aether_ipc::ToolPolicyWire,
) {
    std::thread::spawn(move || {
        let value = tool.clone();
        let run = || -> anyhow::Result<Response> {
            let mut stream = IpcStream::connect(Duration::from_secs(2))?;
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut reader = BufReader::new(stream.try_clone()?);
            register_ui(&mut stream, &mut reader)?;
            stream.write_all(
                aether_ipc::encode(&Request::SetToolPolicy { tool: value, policy }).as_bytes(),
            )?;
            let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
            serde_json::from_str::<Response>(line.trim()).map_err(|e| anyhow::anyhow!("解析响应失败: {e}"))
        };
        let ev = match run() {
            Ok(Response::PolicyAck { ok, message, tool: t2 }) => AiEvent::PolicySaved {
                ok,
                message,
                tool: t2,
                policy,
            },
            Ok(Response::Error { code, message }) => AiEvent::PolicyFailed(format!(
                "被拒绝（{code}）：{message}（策略未改变）"
            )),
            Ok(_) => AiEvent::PolicyFailed("收到意外响应".into()),
            Err(e) => AiEvent::PolicyFailed(format!("连接 aetherd 失败：{e}")),
        };
        let _ = tx.send(ev);
    });
}

/// 把 DNS 设置写进系统（§2.4 网络写入的界面侧出口）。
///
/// **只在 Linux 下编译**：唯一调用者是 `handle_dns_key`（同样只在 fbdev 路径）。
///
/// **为什么不在合成器里直接写 `/etc/resolv.conf`**：改系统配置是 aetherd 的职责
/// （它做校验、原子写入、审计），合成器只画界面。与「重启网络服务」同一条路子。
///
/// 与剪贴板/服务控制同一套路：**独立线程 + 超时 + 结果回主循环**，绝不阻塞渲染。
/// 服务端会要求"已注册的 UI 通道"，所以先 `register_ui`。
///
/// 结果用 `AiEvent::DnsSaved` 回到主循环 —— **不复用 `ToolDone`**：那会让
/// 一次手动保存显示成 AI 回复。
#[cfg(target_os = "linux")]
pub(crate) fn set_dns(tx: mpsc::Sender<AiEvent>, value: String) {
    std::thread::spawn(move || {
        let run = || -> anyhow::Result<Response> {
            let mut stream = IpcStream::connect(Duration::from_secs(2))?;
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut reader = BufReader::new(stream.try_clone()?);
            register_ui(&mut stream, &mut reader)?;
            stream.write_all(
                aether_ipc::encode(&Request::SetSetting {
                    key: aether_ipc::SettingKey::Dns,
                    value,
                })
                .as_bytes(),
            )?;
            let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
            serde_json::from_str::<Response>(line.trim()).map_err(|e| anyhow::anyhow!("解析响应失败: {e}"))
        };
        let ev = match run() {
            Ok(Response::SettingAck { ok, message, .. }) => AiEvent::DnsSaved { ok, message },
            Ok(Response::Error { code, message }) => AiEvent::DnsSaved {
                ok: false,
                message: format!("被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::DnsSaved { ok: false, message: "收到意外响应".into() },
            Err(e) => AiEvent::DnsSaved { ok: false, message: format!("连接 aetherd 失败：{e}") },
        };
        let _ = tx.send(ev);
    });
}
