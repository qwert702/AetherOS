//! 安装向导与 aetherd 注册（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 启动安装线程（按钮/键盘共用）；返回是否真正启动。
#[cfg(target_os = "linux")]
pub(crate) fn begin_install(installer: &mut Installer, tx: &mpsc::Sender<AiEvent>) -> bool {
    if installer.running || installer.disks.is_empty() {
        return false;
    }
    // 已成功完成时禁止再次发起（防误点造成二次整盘擦除）；失败后允许重试
    if matches!(&installer.message, Some((_, false))) {
        return false;
    }
    let disk = installer.disks[installer.selected].0.clone();
    installer.running = true;
    installer.message = None;
    let tx = tx.clone();
    std::thread::spawn(move || run_install(disk, tx));
    true
}

/// 安装向导状态（仅 Live ISO 会话；run_fbdev 持有）。
#[cfg(target_os = "linux")]
pub(crate) struct Installer {
    pub(crate) open: bool,
    pub(crate) disks: Vec<(String, u64)>,
    pub(crate) selected: usize,
    pub(crate) running: bool,
    /// (结果文案, 是否错误)
    pub(crate) message: Option<(String, bool)>,
}

#[cfg(target_os = "linux")]
impl Installer {
    pub(crate) fn new() -> Self {
        Self { open: false, disks: Vec::new(), selected: 0, running: false, message: None }
    }

    /// 打开向导并扫描磁盘（每次打开重扫，热插拔友好）。
    pub(crate) fn open(&mut self) {
        self.disks = scan_disks();
        if self.selected >= self.disks.len() {
            self.selected = 0;
        }
        self.open = true;
        tty_log(&format!("安装向导打开，发现 {} 块磁盘", self.disks.len()));
    }

    pub(crate) fn snapshot(&self) -> Option<InstallerUi<'_>> {
        if !self.open {
            return None;
        }
        let phase = if self.running {
            InstallerPhase::Running
        } else {
            match &self.message {
                Some((_, false)) => InstallerPhase::Done,
                Some((_, true)) => InstallerPhase::Failed,
                None => InstallerPhase::Idle,
            }
        };
        Some(InstallerUi {
            disks: &self.disks,
            selected: self.selected,
            phase,
            message: self.message.as_ref().map(|(m, _)| m.as_str()),
        })
    }
}

/// 扫描候选安装盘：/sys/block，排除 loop/ram/zram/sr/fd/dm。
#[cfg(target_os = "linux")]
pub(crate) fn scan_disks() -> Vec<(String, u64)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/block") {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let skip = name.starts_with("loop")
                || name.starts_with("ram")
                || name.starts_with("zram")
                || name.starts_with("sr")
                || name.starts_with("fd")
                || name.starts_with("dm-");
            if skip {
                continue;
            }
            if let Ok(sz) = std::fs::read_to_string(format!("/sys/block/{name}/size")) {
                if let Ok(sectors) = sz.trim().parse::<u64>() {
                    let mb = sectors * 512 / 1024 / 1024;
                    if mb > 0 {
                        out.push((format!("/dev/{name}"), mb));
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// UI 通道密钥（P1-8）：与 aetherd 同源 —— 环境变量优先，否则读 `/run/aether/ui.key`。
///
/// 路径在 2026-10-02 安全审计（H-1）中从 `/var/log/aether/` 迁出：旧位置在
/// `read_file` 的读取白名单内，任意本机进程可用 AI 工具把密钥取走。
pub(crate) fn ui_key() -> Option<String> {
    if let Ok(k) = std::env::var("AETHER_UI_KEY") {
        let k = k.trim().to_string();
        if !k.is_empty() {
            return Some(k);
        }
    }
    std::fs::read_to_string(aether_ipc::UI_KEY_PATH)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 在已建立的连接上注册为 UI 通道。
///
/// 这是 P1-8 的客户端侧配套：服务端只把确认令牌下发给**已注册的 UI 通道**，
/// 也只接受已注册通道的兑现请求。没有这一步，L2+ 操作会被服务端直接拒绝，
/// 令牌也不再有"任何人都能兑现"的漏洞。
pub(crate) fn register_ui(stream: &mut IpcStream, reader: &mut BufReader<IpcStream>) -> anyhow::Result<()> {
    let key = ui_key().ok_or_else(|| {
        anyhow::anyhow!(
            "未找到 UI 通道密钥（设置 AETHER_UI_KEY，或确认 aetherd 已生成 /run/aether/ui.key）"
        )
    })?;
    stream.write_all(aether_ipc::encode(&Request::RegisterUi {
        key,
        en: crate::i18n::is_en(),
    })
    .as_bytes())?;
    let line = read_line_capped(reader, MAX_IPC_LINE)?;
    match aether_ipc::decode::<Response>(&line)? {
        Response::UiRegistered => Ok(()),
        Response::Error { message, .. } => anyhow::bail!("UI 通道注册失败：{message}"),
        other => anyhow::bail!("UI 通道注册收到意外响应：{other:?}"),
    }
}

/// 用户拒绝：把"拒绝"回传服务端（撤销令牌 + 落 `denied_by_user` 审计 + 记入拒绝冷却）。
///
/// 此前"拒绝"只存在于本地 UI 状态里：服务端的令牌会继续存活到过期，审计也无法
/// 区分"用户拒绝过"与"从未回答"（P1-9）。回传失败不阻断界面——日志会说明
/// 令牌将在 5 分钟后自然过期。
pub(crate) fn cancel_confirm(token: &str) {
    let token = token.to_string();
    std::thread::spawn(move || {
        let run = || -> anyhow::Result<()> {
            let mut stream = IpcStream::connect(Duration::from_secs(3))?;
            stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut reader = BufReader::new(stream.try_clone()?);
            register_ui(&mut stream, &mut reader)?;
            stream.write_all(aether_ipc::encode(&Request::ConfirmCancel { token }).as_bytes())?;
            let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
            match aether_ipc::decode::<Response>(&line)? {
                Response::ConfirmCancelled { .. } => Ok(()),
                Response::Error { message, .. } => anyhow::bail!("{message}"),
                other => anyhow::bail!("意外响应：{other:?}"),
            }
        };
        match run() {
            Ok(()) => println!("aether-compositor: 拒绝已回传服务端（令牌已撤销）"),
            Err(e) => println!("aether-compositor: 拒绝回传失败（{e}）；令牌将在 5 分钟后自然过期"),
        }
    });
}

/// 经 aetherd ToolCall 执行整盘安装。安装向导与 AI 走同一条通路：
/// 首次请求不带 approval（闸门必拦，L3 需确认），拿到确认令牌后由主循环
/// 在用户完成回显输入后重发——这样"用户在向导里点了按钮"不再等于"已授权"。
#[cfg(target_os = "linux")]
pub(crate) fn run_install(disk: String, tx: mpsc::Sender<AiEvent>) {
    let result = send_tool_call(
        "install_disk".to_string(),
        serde_json::json!({ "disk": disk.clone(), "confirm": disk }),
        None,
        ConfirmOrigin::Installer,
        &tx,
    );
    if let Err(e) = result {
        println!("aether-compositor: 安装器 → 失败: {e}");
        let _ = tx.send(AiEvent::ToolDone {
            ok: false,
            output: e.to_string(),
            origin: ConfirmOrigin::Installer,
        });
    }
}
