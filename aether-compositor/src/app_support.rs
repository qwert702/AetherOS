//! 桌面辅助函数（从 main.rs 拆出，2026-10-24；行为不变）。

use super::*;

// 预览/走查分辨率：仅非 Linux 路径使用（系统内走 fbdev 真实分辨率）
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) const WIDTH: usize = 1280;
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) const HEIGHT: usize = 760;

/// 生成窗口身份。用 `AtomicU64` 而不是 `Desktop` 上的计数器：窗口在
/// `spaces` 之间搬来搬去、撤销托盘里还会暂时脱离 `wins`，计数器必须比
/// 单个数组活得久；而 `Desktop` 的构造点不止一处（演示、截图、真实启动）。
static NEXT_WIN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn new_win_id() -> u64 {
    NEXT_WIN_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// 把一行诊断写到 VGA 文本控制台（/dev/tty0）。
/// VBox 等环境的串口不可用时，这是唯一能在屏幕上看到启动失败原因的通路。
///
/// 内容**必须过滤控制字符**（2026-10-02 审计 L-13）：`msg` 里可能带 IPC 来源字符串
/// 或错误信息，而这些是外部可控的 —— 原样写进真终端就是转义序列注入
/// （清屏、藏光标、改标题），在一个"救援用"的通路上尤其糟糕。
#[cfg(target_os = "linux")]
pub(crate) fn tty_log(msg: &str) {
    use std::io::Write;
    let clean = sanitize_for_tty(msg);
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/tty0") {
        let _ = write!(f, "\r\n[AETHER compositor] {clean}\r\n");
    }
}

/// 非 Linux（开发机预览/单测）没有 VGA 文本控制台：**空实现**。
///
/// 为什么给空实现而不是让每个调用点写 `#[cfg(target_os = "linux")]`：
/// 调用点关心的是"记一笔"，不是"记到哪个设备"。散落的 cfg 会让主循环更难读，
/// 而且会让"这些代码在 Windows 上根本不参与编译"—— 那意味着拼写错误要等 CI
/// 才发现（本项目已经在别处吃过这个亏）。空实现让它们始终参与编译。
#[cfg(not(target_os = "linux"))]
pub(crate) fn tty_log(_msg: &str) {}

/// 净化一段要写进终端的文本：丢弃 ESC 序列、C0 与 **C1** 控制字符。
///
/// 与 `aether-init::logtee::sanitize_for_display` 同一套规则（那个在另一个 crate，
/// 不能直接复用；**两处都有各自的单测** —— 这里的测试在 `mod tests` 里）。
///
/// 这里是**字符级**（输入已是合法 UTF-8），所以 C1 区（U+0080–U+009F）可以安全丢弃：
/// `\u{9b}` 就是 8 位 CSI、`\u{9d}` 是 8 位 OSC。字节级那份不能这么做 ——
/// 直接丢 0x80–0x9F 的**字节**会把中文（UTF-8 续字节落在 0x80–0xBF）切碎。
///
/// 非 Linux 平台不写 `/dev/tty0`（没有 VGA 文本控制台），故允许 dead_code ——
/// 但**测试照跑**（测试在 `mod tests` 里，Windows 上也会验证它）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn sanitize_for_tty(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    // CSI：参数/中间字节后跟终止字节（0x40..=0x7E）
                    for c2 in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c2) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC：吃到 BEL 或 ESC \
                    while let Some(c2) = chars.next() {
                        if c2 == '\x07' {
                            break;
                        }
                        if c2 == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' | '\r' | '\t' => out.push(c),
            // C0（含 DEL）与 C1 一律丢弃
            c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => {}
            c => out.push(c),
        }
    }
    out
}

/// 单条 IPC 响应行的长度上限（与 aetherd 的 `MAX_LINE_BYTES` 对齐）。
///
/// 2026-10-02 审计 L-14：合成器里 6 处 `read_line` 都没有上限 ——
/// `BufRead::read_line` 是"对端发多少读多少"，一个失控的对端（或模型返回了
/// 超大 JSON）就能让**以 root 运行的合成器**把内存吃光。
pub(crate) const MAX_IPC_LINE: usize = 1024 * 1024;

/// AI 回复累计长度上限（多轮 ChatChunk 拼起来的总量）。
pub(crate) const MAX_CHAT_BYTES: usize = 4 * 1024 * 1024;

/// 读一行 IPC 响应，**带长度上限**：超限即报错断开，而不是继续吃内存。
///
/// EOF 时返回空串（与 `read_line` 的行为一致，调用方按空串判结束）。
pub(crate) fn read_line_capped<R: BufRead + ?Sized>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<String> {
    let mut line = String::new();
    let n = (&mut *reader).take(max as u64).read_line(&mut line)?;
    if n >= max && !line.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            pick_zh_en_1(
                "IPC 响应超过 {} 字节上限，已断开",
                "IPC response exceeded the {} byte cap, disconnecting",
                max,
            ),
        ));
    }
    Ok(line)
}

// 非 Linux 上不会被调用：设置命中的处理块在 Linux 专属路径里（非 Linux 不连 aetherd）。
// 如实标注而不是删掉功能 —— 这一页在目标平台上是要用的。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// §3.7：读一次外设检测（只读）。
///
/// 与 `fetch_removables` 同一架构：开一个线程发一次请求，把结果包成事件送回主循环。
pub(crate) fn fetch_peripherals(tx: mpsc::Sender<AiEvent>) {
    #[cfg(not(target_os = "linux"))]
    {
        // 非 Linux 不连 aetherd —— 如实报"检测不到"，而不是假装成功
        let _ = tx.send(AiEvent::PeripheralsLoaded { list: Vec::new() });
    }
    #[cfg(target_os = "linux")]
    std::thread::spawn(move || {
        let ev = match crate::app_service::admin_request(&Request::ListPeripherals) {
            Ok(Response::PeripheralList { list }) => AiEvent::PeripheralsLoaded { list },
            _ => AiEvent::PeripheralsLoaded { list: Vec::new() },
        };
        let _ = tx.send(ev);
    });
}

// 非 Linux 上不会被调用：设置命中的处理块在 Linux 专属路径里（非 Linux 不连 aetherd）。
// 如实标注而不是删掉功能 —— 这一页在目标平台上是要用的。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// §2.3：读一次账户列表。
///
/// 与 `fetch_removables` 同一架构：**开一个线程发一次请求**，把结果包成事件送回主循环。
pub(crate) fn fetch_users(tx: mpsc::Sender<AiEvent>) {
    // `admin_request` 是 Linux 专属（要走 Unix socket 连 aetherd）——
    // 非 Linux 上如实回一句"不适用"，而不是假装成功。
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tx.send(AiEvent::PasswordAck {
            ok: false,
            message: "账户列表需要 aetherd（本平台不连它）".to_string(),
        });
    }
    #[cfg(target_os = "linux")]
    std::thread::spawn(move || {
        let ev = match crate::app_service::admin_request(&Request::ListUsers) {
            Ok(Response::UserList { list }) => AiEvent::UsersLoaded { list },
            Ok(Response::Error { code, message }) => AiEvent::PasswordAck {
                ok: false,
                message: format!("读取账户列表被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::PasswordAck {
                ok: false,
                message: "读取账户列表得到意料之外的回复".to_string(),
            },
            Err(e) => AiEvent::PasswordAck {
                ok: false,
                message: format!("读取账户列表失败：{e}"),
            },
        };
        let _ = tx.send(ev);
    });
}

// 非 Linux 上不会被调用：设置命中的处理块在 Linux 专属路径里（非 Linux 不连 aetherd）。
// 如实标注而不是删掉功能 —— 这一页在目标平台上是要用的。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// §2.3：提交改口令。
///
/// **旧口令在这一侧校验**（合成器有 `sha512crypt`，锁屏在用）：
/// 先证明"你是这个人"，再让 aetherd 写新口令。
pub(crate) fn submit_password(
    renderer: &mut draw::Renderer,
    toast: &mut Option<(ToastMsg, Instant)>,
    tx: mpsc::Sender<AiEvent>,
) {
    if renderer.pass_form.pending {
        return;
    }
    // ① 本地表单校验（纯函数，规则与服务端共用同一份）
    if let Err(problem) = renderer.pass_form.check() {
        let msg = toast_msg_lang(|l| form_problem_text(l, problem));
        renderer.pass_form.feedback = Some(msg.text().to_string());
        push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Err);
        return;
    }
    // ② 目标账户：单用户模型下就是第一个人类账户
    let Some(user) = renderer.users.first().map(|u| u.name.clone()) else {
        let msg = toast_msg(
            "还没读到账户列表，请先点「重新读取」",
            "The account list is not loaded yet; click Reload first",
        );
        renderer.pass_form.feedback = Some(msg.text().to_string());
        push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Err);
        return;
    };
    // ③ 旧口令校验：读 shadow → 解析 → 判定（与锁屏同一套 `auth`）
    let old = renderer.pass_form.old.text.clone();
    let shadow = std::fs::read_to_string("/etc/shadow").unwrap_or_default();
    let entry = crate::auth::parse_shadow(&shadow, &user);
    let mut lockout = crate::auth::Lockout::default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match crate::auth::decide(&entry, &old, &mut lockout, now) {
        crate::auth::Decision::Allow | crate::auth::Decision::AllowWithReason(_) => {}
        crate::auth::Decision::Deny(why) => {
            let msg = toast_msg_1("旧口令不对：{}", "current password rejected: {}", why);
            renderer.pass_form.feedback = Some(msg.text().to_string());
            push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Err);
            return;
        }
        crate::auth::Decision::Wait(secs) => {
            let msg = toast_msg_1("尝试过于频繁，请等 {} 秒", "too many attempts, wait {}s", secs);
            renderer.pass_form.feedback = Some(msg.text().to_string());
            push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Err);
            return;
        }
    }
    // ④ 交给 aetherd 写（新口令只在这条**已注册的 UI 通道**上传输）
    renderer.pass_form.pending = true;
    renderer.pass_form.feedback = Some(crate::i18n::tr("正在提交…", "Submitting…").to_string());
    let new_password = renderer.pass_form.new.text.clone();
    let en = crate::i18n::is_en();
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (user, new_password, en, tx);
        renderer.pass_form.pending = false;
        let msg = toast_msg(
            "改口令需要 aetherd（本平台不连它）",
            "Changing a password needs aetherd (not connected on this platform)",
        );
        renderer.pass_form.feedback = Some(msg.text().to_string());
        push_toast(toast, &mut renderer.notifs, msg, notifications::Kind::Err);
    }
    #[cfg(target_os = "linux")]
    std::thread::spawn(move || {
        let req = Request::SetPassword {
            user,
            new_password,
            en,
        };
        let ev = match crate::app_service::admin_request(&req) {
            Ok(Response::PasswordAck { ok, message }) => AiEvent::PasswordAck { ok, message },
            Ok(Response::Error { code, message }) => AiEvent::PasswordAck {
                ok: false,
                message: format!("改口令被拒绝（{code}）：{message}"),
            },
            Ok(_) => AiEvent::PasswordAck {
                ok: false,
                message: "改口令得到意料之外的回复".to_string(),
            },
            Err(e) => AiEvent::PasswordAck {
                ok: false,
                message: format!("改口令失败：{e}"),
            },
        };
        let _ = tx.send(ev);
    });
}

/// 非 Linux 上，**有几个变体不会被构造**：它们都来自"要连 aetherd"的路径
/// （`admin_request` 是 Linux 专属）。这是事实，不是缺陷 —— 标注清楚，
/// 免得后来的人以为可以把它们删掉。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum AiEvent {
    /// 回复文本 + 推理通道（Some("local")/Some("cloud")；None = 未知）。
    /// 顶栏 AI 三态（本地青/云端紫/离线灰）据此更新（ui-design-handover 4.1）。
    Reply(String, Option<String>),
    Action(String, serde_json::Value),
    Error(String),
    /// 工具调用需要用户确认（L2+）
    Confirm(Box<ConfirmRequest>),
    /// 确认后执行的结果（或安装结果）
    ToolDone {
        ok: bool,
        output: String,
        /// 只在 Linux 的 fbdev 循环里被读（非 Linux 上是 dead code）——
        /// 如实标注而不是删掉：这是**目标平台**上要用的字段。
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        origin: ConfirmOrigin,
    },

    /// DNS 写入的回执（§2.4）。**单独一个变体**，不复用 `ToolDone`：
    /// 那是"AI 工具调用完成"的语义，会让设置页的一次保存显示成 AI 回复。
    /// 只在 `set_dns` 里被构造，而它依赖 Linux 专属的 `admin_request`。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    DnsSaved { ok: bool, message: String },
    /// 权限策略列表取回来了（§5.3）。
    PolicyLoaded(Vec<aether_ipc::PolicyEntryWire>),
    /// 权限策略写入的回执（带上"写成了什么"，视图据此更新那一行）。
    PolicySaved {
        ok: bool,
        message: String,
        tool: String,
        policy: aether_ipc::ToolPolicyWire,
    },
    /// 取/写权限策略失败。
    PolicyFailed(String),
    /// 时间同步状态取回来了（§3.3）。
    TimeStatus {
        timezone: String,
        last_offset_ms: i64,
        last_sync_unix: i64,
    },
    /// 对时完成（或失败）。
    ///
    /// 不带偏移数值：服务端已经把它格式化进 `message`（如「偏移 12 ms · 已平滑调整」），
    /// 界面要的是那句话；而"上次偏移"另由 `TimeStatus` 提供（那才是要显示在页面上的）。
    TimeSynced {
        ok: bool,
        message: String,
    },
    /// 系统时区写入结果。
    TimezoneSet {
        ok: bool,
        message: String,
    },
    /// 快照清单取回来了（§5.6）。
    SnapshotsLoaded(Vec<aether_ipc::SnapshotWire>),
    /// 快照创建/回滚的回执（`notes` 是回滚时逐文件的说明）。
    SnapshotDone {
        ok: bool,
        message: String,
        notes: Vec<String>,
    },
    /// 更新列表取回来了（§3.1）。
    UpdatesLoaded {
        packages: Vec<String>,
        current: String,
        staged: Option<String>,
    },
    /// 暂存更新的回执。
    UpdateResult {
        ok: bool,
        message: String,
        version: Option<String>,
    },
    /// 显示输出取回来了（§3.8 只读报告）。
    DisplaysLoaded {
        driven_index: u32,
        outputs: Vec<aether_ipc::DisplayWire>,
    },
    /// 可移动设备扫描结果（§3.7）。
    /// §2.3：账户列表读到了
    ///
    /// 非 Linux 上不会被构造（不连 aetherd）—— 如实标注，不删。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    UsersLoaded { list: Vec<aether_ipc::UserInfo> },
    /// §2.3：改口令的结果（同上：非 Linux 不构造）
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    PasswordAck { ok: bool, message: String },
    /// §3.7：外设（蓝牙适配器 / 打印子系统）检测结果
    PeripheralsLoaded { list: Vec<aether_ipc::PeripheralWire> },
    RemovablesLoaded {
        devices: Vec<aether_ipc::RemovableWire>,
    },
    /// 挂载/卸载的回执（§3.7）。
    RemovableAck {
        ok: bool,
        message: String,
    },
    /// 主目录占用统计回来了（§3.9 存储页）。
    ///
    /// 两个平台都会构造（扫目录只用 `std::fs`，不像其他变体要连 aetherd），
    /// 所以这里**不加** `allow(dead_code)`。
    StorageScanned {
        root: String,
        items: Vec<(String, u64)>,
        truncated: bool,
        /// 失败原因；`Some` 时 `items` 一定为空（不混"读了一半"与"读不到"）。
        error: Option<String>,
    },
    /// 网页抓回来了（浏览器通道，`Request::FetchPage` 的应答）。
    ///
    /// 五个字段原样带着：**标题与最终地址要显示**（用户必须知道自己在看哪一页，
    /// 尤其是跳转之后），失败原因也是界面文案的一部分。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    PageFetched {
        ok: bool,
        final_url: String,
        title: String,
        text: String,
        /// 页面上能点的链接（已绝对化）：`(可见文字, 地址)`。
        ///
        /// 只带文字不带位置 —— 正文经过空白规范化，位置对不上；显示层按行匹配，
        /// 匹配不上的链接就当它不存在（被折行切断的链接、图片链接都属于这类）。
        links: Vec<(String, String)>,
        message: String,
    },
}

/// 应用来自 aetherd 的桌面行为（AI 操作桌面的落地端）。
pub(crate) fn apply_action(
    desktop: &mut Desktop,
    name: &str,
    args: &serde_json::Value,
    undo: &mut UndoStack,
) -> Option<ToastMsg> {
    // 每个分支在**改动之前**记逆操作（改完再记，记到的就是新状态）
    match name {
        "layout_set" => {
            let lay = match args.get("layout").and_then(|v| v.as_str())? {
                "two_col" => Layout::TwoCol,
                "three_col" => Layout::ThreeCol,
                "monocle" => Layout::Monocle,
                "float" => Layout::Float,
                _ => return None,
            };
            if !record_layout_change(undo, desktop, lay) {
                // 目标布局与当前相同：不压空撤销步，也不谎称改过布局。
                return Some(toast_msg("布局没有变化", "Layout unchanged"));
            }
            // 走 set_layout 的同一份实现：它会跳过最小化窗口、清掉最大化恢复状态。
            // 旧写法在这里直接清 `floating`，会把最小化窗口的“原归属”抹成平铺，
            // 恢复后就被重新塞进网格。
            let msg = set_layout(desktop, lay).unwrap_or_else(|| {
                ToastMsg::new(format!("布局：{}", lay.label_in(crate::i18n::Lang::Zh)), format!("Layout: {}", lay.label_in(crate::i18n::Lang::En)))
            });
            Some(msg)
        }
        "open_app" => {
            let app = args.get("app").and_then(|v| v.as_str())?;
            let icon = APP_TITLES.iter().position(|t| *t == app)?;
            // open_app 返回 Some 时是拒绝/上限提示，不能谎报"已打开"（P3-3）
            let before = desktop.wins.len();
            let msg = open_app(desktop, icon);
            // **只在真的多了一个窗口时**才记：被拒绝/达上限时记了会变成
            // "撤销一次什么都没发生"，那种撤销比没有更让人困惑
            if msg.is_none() && desktop.wins.len() > before {
                let idx = desktop.wins.len() - 1;
                let id = desktop.wins[idx].id;
                let title = desktop.wins[idx].title.clone();
                undo.push(UndoStep::OpenedWindow { idx, id, title });
            }
            Some(msg.unwrap_or_else(|| ToastMsg::new(format!("已打开「{app}」"), format!("Opened \"{app}\""))))
        }
        "close_active" => {
            // 关窗**不可撤销**（窗口含活的终端会话，存不下来）——记标记，如实告知
            // §5.1：关窗**可撤销** —— 窗口进"最近关闭"托盘（连活会话）。
            if desktop.wins.len() > 1 {
                // 统一走 close_window：它有索引边界检查与 active 夹取，
                // 且不会像裸 pop 那样在"拖拽中"留下失效的 drag 索引（0.8 审计）
                let idx = desktop.active;
                match close_window(desktop, idx) {
                    Some((at, message, win)) => {
                        let title = win.title.clone();
                        let id = win.id;
                        let _ = undo.keep_closed(win);
                        undo.push(UndoStep::ClosedWindow { at, id, title });
                        Some(message)
                    }
                    None => None,
                }
            } else {
                Some(toast_msg("至少保留一个窗口", "At least one window must remain"))
            }
        }
        _ => None,
    }
}

/// 应用某个 Dock 图标 / 菜单项对应的应用窗口。
pub(crate) const APP_TITLES: [&str; 5] = [
    text::strings::WIN_FILES,
    text::strings::WIN_TERM,
    text::strings::WIN_BROWSER,
    text::strings::WIN_MUSIC,
    text::strings::WIN_SETTINGS,
];

/// 命中测试要靠 `DOCK_BUILTINS` 算"已装应用"的图标区间，两边必须一致。
const _: () = assert!(APP_TITLES.len() == draw::DOCK_BUILTINS);

/// 桌面图标点击：命中就打开对应应用（复用 `open_app` 的真实路径）。返回 `true` = 已消费。
///
/// 与 Dock 的差别：Dock 点已开的应用会**聚焦**，桌面图标一律**打开**
/// （桌面图标是"启动器"，不是"任务栏"）。
///
/// 调用点在 Linux 的 fbdev 循环里，非 Linux 目标允许未使用（逻辑由单测覆盖）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn desktop_icon_click(
    renderer: &draw::Renderer,
    desktop: &mut Desktop,
    mx: f32,
    my: f32,
    pressed: bool,
) -> bool {
    if !pressed {
        return false;
    }
    let hit = renderer
        .desktop_icons
        .iter()
        .find(|(r, _)| r.contains(mx, my))
        .map(|(_, i)| *i);
    match hit {
        Some(idx) => {
            // 与 Dock 同一语义：已有同类窗口就恢复/抬到最前，别再叠一扇。
            let _ = open_or_focus_builtin(desktop, idx);
            true
        }
        None => false,
    }
}

/// 切换主题：改全局 `MODE`（色板只读、每帧生效）+ 标记背景缓存作废。
///
/// 两个入口共用：设置中心「外观」页与控制中心的深色开关。
/// **不改 `settings.dark_mode`** —— 那是调用方的事（设置中心走 `apply_hit`，控制中心自己翻）。
pub(crate) fn apply_theme(renderer: &mut draw::Renderer, dark: bool, high_contrast: bool) {
    draw::theme::color::set_mode(if dark {
        draw::theme::color::Mode::Dark
    } else {
        draw::theme::color::Mode::Light
    });
    // 高对比度与主题模式**正交**：两种主题都能开（§3.4）。
    draw::theme::color::set_high_contrast(high_contrast);
    renderer.bg_dirty = true; // 壁纸与投影合成层都依赖主题，必须重建
}

/// 一个输入事件该交给谁 —— **守卫顺序的唯一真相**（§4.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Linux 事件循环（fbdev_app）使用；Windows 构建只有测试引用。
pub enum KeyRoute {
    /// 锁屏：**最高优先级**，吞掉一切输入（这是"锁屏"的定义）。
    Lock,
    /// 首次启动向导（模态，高于命令面板与 DNS）。
    Setup,
    /// 命令面板（模态）。
    Palette,
    /// DNS 输入框（设置页里正在编辑）。
    Dns,
    /// 终端（终端有焦点时按键归 shell，否则 Ctrl+C 会被当成关窗）。
    Terminal,
    /// 其余：全局快捷键、窗口操作、AI 条。
    Global,
}

/// 决定一个输入事件交给谁。
///
/// **顺序本身就是安全决策**，不是随手排的：
///
/// 1. **锁屏在最前** —— 它必须排在终端之前。原来终端守卫在最上面，
///    结果是"锁着屏但终端有焦点"时按键进到背后的 shell：既是**锁屏旁路**
///    （锁屏状态下能执行命令），又让用户按不出解锁密码（见安全审计附录 K）；
/// 2. 向导与面板是**模态**：开着的时候别的浮层不该抢键；
/// 3. DNS 是**编辑态**：正在输入框里打字时按键不该跑到别处；
/// 4. 终端只在前四者都不成立时接手 —— 但**只要没有模态弹窗**（`modal_open` 为假）
///    它就接手，因为终端有焦点时 Ctrl+C 等该归 shell。
#[allow(dead_code)] // 同上：Windows 构建没有 fbdev 事件循环调用点。
pub fn key_route(
    locked: bool,
    setup_open: bool,
    palette_open: bool,
    dns_editing: bool,
    modal_open: bool,
    terminal_focused: bool,
) -> KeyRoute {
    if locked {
        return KeyRoute::Lock;
    }
    if setup_open {
        return KeyRoute::Setup;
    }
    if palette_open {
        return KeyRoute::Palette;
    }
    if dns_editing {
        return KeyRoute::Dns;
    }
    if terminal_focused && !modal_open {
        return KeyRoute::Terminal;
    }
    KeyRoute::Global
}

/// 执行控制中心交回来的意图（**有副作用的部分**）。
///
/// 与 `control_center_click` 分开的理由见 `UiIntent`：判定要能在单测里跑，
/// 而"发 IPC / 退出进程"不能。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn apply_ui_intent(
    intent: UiIntent,
    ai_tx: &mpsc::Sender<AiEvent>,
    toast: &mut Option<(ToastMsg, Instant)>,
    renderer: &mut draw::Renderer,
    audio: &mut audio::Audio,
) {
    match intent {
        // 这两个意图**在调用点处理**（见那里的注释）：它们要动的是循环里的
        // `desktop`/`spaces`/`drag`/`snap_zone`，本函数一个都拿不到。
        // 这里显式列出并忽略 —— 不是"忘了处理"，而是**明确说明它们不属于这里**；
        // 若将来有人直接调用本函数传入它们，编译器不会拦，但代码里写着它不做。
        UiIntent::AddSpace | UiIntent::RemoveSpace => {
            debug_assert!(false, "这两个意图应当在调用点处理（见 fbdev 循环里的注释）");
        }
        UiIntent::Power(action) => {
            let a = action.as_str();
            // label 同时给日志与通知用：日志是中文（串口/本机诊断），通知要双语
            let (label, label_en) = if action == aether_ipc::PowerAction::PowerOff {
                ("关机", "Shut down")
            } else {
                ("重启", "Restart")
            };
            // 关掉控制中心：确认卡片要盖在最上层，面板留着会挡住它（也会让人以为没反应）
            renderer.control_open = false;
            // 中英的**占位内容不同**（动作名各用各的语言），所以这里不能用 `toast_msg_2`
            // 的"同一批参数填两个模板" —— 直接构造两条完整文案。
            push_toast(
                toast,
                &mut renderer.notifs,
                ToastMsg::new(
                    format!("{label}：请在确认卡片里输入 {a} 以确认"),
                    format!("{label_en}: type {a} in the confirmation card to confirm"),
                ),
                notifications::Kind::Info,
            );
            tty_log(&format!("控制中心电源入口 → {label}（等待确认卡片）"));
            spawn_power_tool(action, ai_tx);
        }
        UiIntent::SetVolume(pct) => {
            // 写真实 mixer；**失败必须如实提示**（不假装"音量已调"）
            match audio.set_volume(pct) {
                Ok(()) => {
                    push_toast(
                        toast,
                        &mut renderer.notifs,
                        toast_msg_1("音量 {}%", "Volume {}%", audio.volume_pct()),
                        notifications::Kind::Ok,
                    );
                }
                Err(e) => {
                    push_toast(
                        toast,
                        &mut renderer.notifs,
                        // 错误文本来自 alsa 子进程（外部），两种语言同一份
                        ToastMsg::from_external(format!("音量未改变：{e}")),
                        notifications::Kind::Err,
                    );
                }
            }
        }
        UiIntent::Logout => {
            // 注销 = 重启合成器：**不经过 IPC**（这是合成器自己的生命周期，
            // 不需要整机权限）。aether-init 按 `compositor.json` 的 `restart: true`
            // 会把它拉起来，所以用户看到的是"桌面重新出现"。
            //
            // 诚实边界：当前**没有账户体系**（见 FEATURE-GAPS §2.3），所以这不是
            // "切换用户"，而是"把桌面重启一遍" —— 窗口会没，但不会有任何隐私边界。
            tty_log("注销：退出合成器，由 aether-init 重新拉起（当前无账户体系）");
            std::process::exit(0);
        }
    }
}

/// 指针位置更新（与"事件交给谁"无关的**纯状态**）。
///
/// 为什么单独抽出来：主循环里 KeyRoute::Lock / KeyRoute::Setup 这类分支会 continue 掉事件 ——
/// 位置更新原本只在下面的 match ev 里做，于是**向导或锁屏开着时光标完全不动**
/// （2026-10-17 实测：首启向导吞掉全部输入，鼠标键盘都像失灵，桌面却照常显示）。
/// 这些分支必须也调用它。注意只在 continue 的分支里调用，避免与 match 里的更新重复（否则速度翻倍）。
// 与 input.rs 同一约定：该函数只在 Linux 目标的主循环里被调用，
// Windows 上编译测试目标时它没有调用点 —— 用 allow 而不是 #[cfg] 保持定义可见。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn apply_pointer(ev: &input::UiEvent, mouse: &mut (f32, f32), spd: f32, w: usize, h: usize) {
    match ev {
        input::UiEvent::MouseMove { dx, dy } => {
            mouse.0 = (mouse.0 + *dx as f32 * spd).clamp(0.0, (w - 1) as f32);
            mouse.1 = (mouse.1 + *dy as f32 * spd).clamp(0.0, (h - 1) as f32);
        }
        input::UiEvent::MouseAbs { x, y, min_x, max_x, min_y, max_y } => {
            let (sx, sy) = ((*max_x - *min_x) as f32, (*max_y - *min_y) as f32);
            if sx > 0.0 && sy > 0.0 {
                mouse.0 = ((*x - *min_x) as f32 / sx * (w - 1) as f32).clamp(0.0, (w - 1) as f32);
                mouse.1 = ((*y - *min_y) as f32 / sy * (h - 1) as f32).clamp(0.0, (h - 1) as f32);
            }
        }
        _ => {}
    }
}
