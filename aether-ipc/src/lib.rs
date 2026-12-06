//! aether-ipc — AetherOS 全系统通信协议。
//!
//! 所有组件（aether-shell、aetherd、aether-ops、aether-init）之间
//! 通过这里定义的消息类型通信。传输层当前为 JSON over Unix socket，
//! 未来可平滑升级为二进制编码，消息类型保持不变。

use serde::{Deserialize, Serialize};

/// 客户端 → 系统服务的请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum Request {
    /// 存活探测。
    Ping,
    /// 与 AI 中枢对话。
    Chat {
        session_id: String,
        text: String,
        /// 请求方界面是否英文（§3.5）。
        ///
        /// 为什么放在协议里而不是让 `aetherd` 去读设置文件：
        /// 合成器**就是**语言的来源，随请求带过来是显式的；让两个进程各读一份
        /// 同一文件则是隐式耦合。`#[serde(default)]` 保证旧请求（不带此字段）
        /// 仍然可用，默认中文。
        #[serde(default)]
        en: bool,
        /// 用户界面附带的屏幕快照（「AI 可见屏幕」）。
        ///
        /// **为什么是消息字段而不是工具**：快照是"这句话的旁证"，不是 AI 发起的动作 ——
        /// 用户说"这个怎么点"时，屏幕就是上下文的一部分。做成工具就要 `aetherd`
        /// 反向连回合成器（那条通道现在不存在，也不该为一张图开），而且工具只能
        /// "事后要图"，补不上"说话那一刻"的样子。
        ///
        /// 只有用户**开启了设置**才会带；`#[serde(default)]` 保证不带此字段的旧客户端
        /// 与关闭该设置时**线上形状完全不变**（`skip_serializing_if` 连空字段都不写）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        frame: Option<FrameWire>,
    },
    /// 请求 AI 执行一个已授权的工具调用。
    ToolCall {
        session_id: String,
        tool: String,
        arguments: serde_json::Value,
        /// 用户确认令牌：由 aetherd 在 `Response::NeedsConfirmation` 里签发，
        /// UI 在用户点"允许一次"后原样带回。缺省（默认）表示未经确认——
        /// L2+ 工具会被权限闸门拦下。令牌只发给 IPC 客户端，不进 LLM 上下文，
        /// 因此 AI 无法自我授权。
        ///
        /// **只有已注册的 UI 通道**（见 `Request::RegisterUi`）才能兑现令牌；
        /// 未注册连接带令牌一律 403。这是"令牌绑定确认方"的落地点：令牌本身
        /// 不再等价于放行权，必须同时来自可信的确认通道。
        #[serde(default)]
        approval: Option<String>,
    },
    /// 注册为 UI（交互式确认）通道。
    ///
    /// 确认令牌的兑现权与"已注册"绑定：aetherd 在启动时确定一个 UI 密钥
    /// （`AETHER_UI_KEY` 环境变量优先，否则生成随机值并写入
    /// `/run/aether/ui.key`，Unix 下 chmod 0600）。合成器读取同一来源并注册。
    ///
    /// 路径在 2026-10-02 安全审计（H-1）中从 `/var/log/aether/` 迁出：旧位置
    /// 在 `read_file` 的读取白名单内，任意本机进程可用 AI 工具把密钥取走。
    ///
    /// 这挡不住"能读到密钥的本机进程"，但它把攻击面从"任何能连 7311 的进程"
    /// 收窄到"能读到 0600 密钥文件的进程"，并且让"确认方"成为服务端可断言的事实。
    RegisterUi {
        /// UI 密钥。
        key: String,
        /// 界面的语言（§3.5）。语言是**连接**的属性（一个合成器 = 一种语言），
        /// 所以在这里带一次，之后的回执文案都用它 —— 不必给每个请求都加字段。
        #[serde(default)]
        en: bool,
    },
    /// 用户在确认卡片上点了"拒绝"：撤销令牌并留痕。
    ///
    /// 没有这条消息时，"拒绝"只存在于合成器的本地状态里，服务端的令牌会
    /// 继续存活到 TTL 到期，审计日志也无法区分"用户拒绝"与"从未回答"。
    ConfirmCancel {
        /// 被拒绝的确认令牌（原样回传）。
        token: String,
    },
    /// 查询系统状态（CPU/内存/磁盘/服务列表等）。
    /// 写入跨进程剪贴板（上限见 aetherd clipboard::MAX_BYTES；超长整体拒绝）。
    ClipboardSet {
        text: String,
    },
    /// 读取跨进程剪贴板。
    ClipboardGet,
    /// 重新加载模型配置（0.6）。
    ///
    /// **只有已注册的 UI 通道**能发起（改配置等于改 AI 的能力边界）。
    /// aetherd 收到后会**退出进程**，由 aether-init 带新配置重新拉起 ——
    /// 不做热替换：让"配置生效"这条路径只有一条，不会出现"改了但只改了一半"。
    ReloadConfig,
    SysInfo {
        scope: SysInfoScope,
    },
    /// 向 init 请求启动/停止/重启一个服务。
    ServiceControl {
        unit: String,
        action: ServiceAction,
        /// 请求方界面是否英文（§3.5，理由同 `Chat::en`）。
        #[serde(default)]
        en: bool,
    },
    /// 电源动作（**不可逆**）：关机 / 重启。
    ///
    /// 与 `ServiceControl` 分开而不是复用（"保留单元名 power"）的理由：电源动作的
    /// 语义、鉴权与后果都和"重启某个服务"不同 —— 它是**整机级且不可逆**的，
    /// 混在服务控制里会让"服务名白名单"这种保护失效（power 不是服务）。
    ///
    /// 谁可以发：只有已注册的 UI 通道，且**必须**经确认卡片（见 `aetherd` 的
    /// `system_power` 工具，L3）。执行在 `aether-init`（PID 1）里：
    /// 停服务 → `sync()` → `reboot(2)`。
    SystemPower {
        action: PowerAction,
    },
    /// 写入一项系统设置（**会改系统配置**，必须经确认）。
    ///
    /// 键是 [`SettingKey`] 白名单（不是任意字符串）：未知键在**解码阶段**就被拒绝 ——
    /// "任何字符串都能当键"的实现里，键名会一路流到拼路径/拼命令的地方，
    /// 那正是路径遍历与配置注入的入口。
    SetSetting {
        key: SettingKey,
        value: String,
    },
    /// 读取逐工具权限策略（§5.3 权限策略编辑器）。
    ///
    /// 只允许已注册的 UI 通道：策略决定"什么能自动执行"，能读它就知道系统的
    /// 安全边界长什么样（属于侦察信息）。
    GetPolicy,
    /// 立刻对一次时（§3.3）。服务端会发 SNTP 查询并按偏移决定"平滑/跳变"。
    SyncTime,
    /// 把时区写进系统（§3.3）。`name` 是 IANA 名（如 `Asia/Shanghai`），
    /// 服务端会校验合法性（**它是路径的一部分**）。
    SetTimezone {
        name: String,
    },
    /// 查询时间同步状态（上次偏移、当前系统时区）。
    GetTimeStatus,
    /// 列举配置快照（§5.6）。
    GetSnapshots,
    /// 立刻创建一个配置快照。
    CreateSnapshot,
    /// 回滚到某个快照。
    RestoreSnapshot {
        id: String,
    },
    /// 列出投递目录里待处理的更新包（§3.1）。
    ListUpdates,
    /// 校验并暂存一个更新包（`name` 是投递目录里的直接子目录名，不是路径）。
    StageUpdate {
        name: String,
    },
    /// 列出显示输出（§3.8 最小切片：如实报告，不驱动第二个输出）。
    GetDisplays,
    /// 列出检测到的外设（§3.7 最小切片，**只读**）。
    ///
    /// 与 `GetDisplays` / `ListRemovable` 同一性质：只报告"看到了什么"，
    /// 不做任何动作。蓝牙的配对与打印的作业提交都**不在本版范围**。
    ListPeripherals,
    /// 列出人类账户（§2.3，**只读**）。
    ///
    /// 范围说明：项目自己的决定是「先做单用户 + 口令；多用户留 M3」，
    /// 所以这里只**看**，增删用户不在本批范围内。
    ListUsers,
    /// 改某个账户的口令（§2.3）。
    ///
    /// **旧口令的校验在合成器侧**（它已经有 `sha512crypt`，锁屏在用；aetherd 没有）。
    /// 也就是：合成器先证明"你就是这个人"，再让 aetherd 写新口令。
    /// 与其它 UI 通道请求一样，本请求也**要求已注册的 UI 通道**。
    SetPassword {
        user: String,
        /// 新口令。**不进审计日志**（`audit_args` 白名单制，默认脱敏），
        /// 也**不进 argv**（走 `chpasswd` 的 stdin —— argv 在 `ps` 里可见）。
        new_password: String,
        /// 界面是否英文（§3.5）：回执文案跟着语言。
        #[serde(default)]
        en: bool,
    },
    /// 列出可移动存储设备（§3.7 最小切片）。
    ListRemovable,
    /// 只读挂载一个可移动设备（`dev` 必须是**扫描到的**设备名）。
    MountRemovable {
        dev: String,
    },
    /// 卸载一个由本系统挂载的可移动设备。
    UnmountRemovable {
        dev: String,
    },
    /// 设置某个工具的策略。**工具名必须存在于注册表**（服务端会校验）——
    /// 允许写入不存在的工具名会留下"死配置"：用户以为禁了某个东西，其实没有。
    SetToolPolicy {
        tool: String,
        policy: ToolPolicyWire,
    },
    /// 抓取一个网页（浏览器窗口用）。
    ///
    /// **与 AI 的 `fetch_url` 工具走同一套三道闸**（`aetherd::net_fetch`）：
    /// 地址闸、跳转闸、体积闸一条不少。发起者是不是模型与该用哪道闸无关 ——
    /// 公网 302 跳到 `192.168.1.1` 时，用户点进去和模型拼出来一样危险。
    ///
    /// 合成器自己不做 HTTP：它没有 TLS 栈（也不该为此多链一套），
    /// 网络出口只有 aetherd 这一处，审计与闸门才不会各算一套。
    FetchPage {
        /// 用户输入的原始地址。**允许省略协议**（`example.com` 按 https 处理）。
        url: String,
        /// 正文保留多少字符。`None` 用服务端默认（阅读器上限，比 AI 上下文宽）。
        #[serde(default)]
        max_chars: Option<usize>,
    },
}

/// 策略的**线上表示**（四态，与 aetherd 的 `ToolPolicy` 一一对应）。
///
/// 为什么不直接复用 aetherd 的类型：`aether-ipc` 是共享协议 crate，
/// 不该依赖服务端实现。转换写在一处并有测试保证成对。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicyWire {
    /// 按等级闸门（未设置时的状态）
    Default,
    /// 每次询问（连 L0 也问）
    Ask,
    /// 允许（受等级上限与"L3 永不自动放行"约束）
    Allow,
    /// 禁止（优先于一切）
    Deny,
}

/// 一张屏幕快照（「AI 可见屏幕」）。
///
/// **只带 PNG 的 base64，不带原始像素**：原始 1024×768 的 `u32` 缓冲是 3 MB，
/// 而同一帧的 PNG 在合成器侧压完通常只有几十 KB —— IPC 行长上限是 1 MiB
/// （见 `aetherd` 的 `MAX_LINE_BYTES`），传原始像素会直接被判超长。
///
/// `w`/`h` 是**被缩放到**之后的尺寸（不是物理分辨率）：模型只需要看清布局与文字，
/// 1280 宽足够，而原尺寸会让 base64 体积翻几倍。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameWire {
    /// PNG 字节的**标准 base64**（带 `=` 填充）。
    pub png_b64: String,
    /// 图像宽（像素，缩放后）。
    pub w: u32,
    /// 图像高（像素，缩放后）。
    pub h: u32,
}

/// 一个显示输出（界面要显示的信息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayWire {
    pub index: u32,
    pub name: String,
    pub xres: u32,
    pub yres: u32,
    pub bpp: u32,
}

// ---------------------------------------------------------------------------
// 口令策略（§2.3）：**两侧共用一份**。
//
// 与 `parse_dns_list` 同一个道理：界面与服务端各写一套必然分叉，
// 而分叉的后果是"界面说可以、服务端拒绝"（或更糟的反过来）。
// 所以策略住在这里，合成器与 aetherd 都调它。
// ---------------------------------------------------------------------------

/// 口令长度下限。定 8 位是**有意取一个业界常见下限**，不是随便挑的数：
/// 再短的话"改口令"这个功能等于没意义；再长会在真机软键盘上难输入。
pub const MIN_PASSWORD_CHARS: usize = 8;
/// 上限：挡住"把一兆字节塞进 shadow"这类误用。
pub const MAX_PASSWORD_CHARS: usize = 128;

/// 新口令不合规的**原因码**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordProblem {
    Empty,
    TooShort,
    TooLong,
    /// 含换行 —— `chpasswd` 的输入是"每行一个 `用户:口令`"，换行会把一行拆成两行。
    ContainsNewline,
    /// 含冒号 —— `chpasswd` 用第一个冒号分隔用户名与口令，多一个冒号会被截断。
    ContainsColon,
}

impl PasswordProblem {
    pub fn code(self) -> &'static str {
        match self {
            PasswordProblem::Empty => "empty",
            PasswordProblem::TooShort => "too_short",
            PasswordProblem::TooLong => "too_long",
            PasswordProblem::ContainsNewline => "contains_newline",
            PasswordProblem::ContainsColon => "contains_colon",
        }
    }
}

/// 校验新口令（**纯函数**）。注意校验的是**字符数**不是字节数：
/// 中文口令按字节算会莫名"太长"。
pub fn check_new_password(new: &str) -> Result<(), PasswordProblem> {
    if new.is_empty() {
        return Err(PasswordProblem::Empty);
    }
    if new.contains('\n') || new.contains('\r') {
        return Err(PasswordProblem::ContainsNewline);
    }
    if new.contains(':') {
        return Err(PasswordProblem::ContainsColon);
    }
    let n = new.chars().count();
    if n < MIN_PASSWORD_CHARS {
        return Err(PasswordProblem::TooShort);
    }
    if n > MAX_PASSWORD_CHARS {
        return Err(PasswordProblem::TooLong);
    }
    Ok(())
}

/// 用户名是否**可以安全地交给 `chpasswd`**。
///
/// 只允许小写字母/数字/下划线/连字符，且首字符是字母或下划线。
/// 这不是"防注入"（我们本来就不经过 shell），而是"别把任意文本当成用户名写进 shadow"。
pub fn is_valid_user_name(name: &str) -> bool {
    let mut it = name.chars();
    match it.next() {
        Some(c) if c.is_ascii_lowercase() || c == '_' => {}
        _ => return false,
    }
    name.chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// 一条**检测到的外设**（§3.7 最小切片）。
///
/// **只读**：这里没有任何"配对/打印"的动作，只有"看到了什么"。
/// 字段按种类分开（不用一个 `detail` 打包成文本）—— 措辞由界面渲染，协议只带事实。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeripheralWire {
    /// 种类：`"bluetooth"` / `"printing"`。
    pub kind: String,
    /// 蓝牙是适配器名（`hci0`）；打印是 `"CUPS"`。
    pub name: String,
    /// 蓝牙：设备地址（sysfs 不一定给，所以是 `Option`）。
    #[serde(default)]
    pub address: Option<String>,
    /// 打印：`printers.conf` 里配置的队列名。
    #[serde(default)]
    pub queues: Vec<String>,
    /// 打印：CUPS 是否在（socket 或配置存在）。
    #[serde(default)]
    pub cups: bool,
}

/// 一个**人类账户**的只读信息（§2.3）。
///
/// 只带"看得见的事实"：名字、uid、登录 shell。
/// **不带**任何口令相关内容 —— 口令哈希永远不出 `/etc/shadow`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserInfo {
    pub name: String,
    pub uid: u32,
    /// 登录 shell（`/bin/sh` / `/sbin/nologin` 之类）。
    pub shell: String,
}

/// 网页里的一个链接：页面上显示的**字** + 已绝对化的地址。
///
/// 不带位置（理由见 `Response::PageFetched` 的 `links` 字段注释）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageLink {
    pub text: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovableWire {
    pub dev: String,
    pub bytes: u64,
    /// 已挂载的位置（没挂载为 `None`）
    pub mounted_at: Option<String>,
}

/// 一条快照（只带界面要显示的信息）。
///
/// **名字里带"配置"**：它是配置文件快照，不是盘镜像 —— 界面上也要这么写，
/// 否则用户会以为"回滚能救回我删掉的照片"。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotWire {
    pub id: String,
    pub created_unix: i64,
    /// 覆盖了几个"快照时存在的"文件
    pub file_count: usize,
    /// 一共列出多少个受管文件（含当时不存在的）
    pub total: usize,
}

/// 编辑器要的一行：工具名 + 等级 + 当前策略。
///
/// 只带**原始数据**，不带展示文案 —— 文案与语言属于界面（i18n 在那边）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEntryWire {
    pub tool: String,
    /// 等级 0~3（L0 只读 … L3 危险）。
    pub level: u8,
    pub policy: ToolPolicyWire,
}

/// 允许的 DNS 服务器数量上限。
pub const MAX_DNS: usize = 3;

/// 解析 DNS 服务器列表：逗号或空白分隔，1~[`MAX_DNS`] 个 IPv4 地址。
///
/// **为什么放在共享 crate**：写入侧（`aetherd`）要先校验再落盘，界面侧要"边输边判"
/// 给即时反馈。两边各写一份就是**两份会分叉的校验** —— 安全审计 S-2 的教训。
/// 这里只有一份，且 `aether-ipc` 在 musl 检查范围内（两侧的编译都会被查）。
///
/// **纯函数**（收字符串、不碰文件），所以边界能在开发机上全部测到。
/// 拒绝的理由都写进返回值 —— 界面要把它原样显示给用户，不能只说"格式错误"。
/// DNS 列表校验失败的原因（§3.5）。
///
/// **为什么是枚举而不是中文句子**：项目要中英文两种界面文案，而这一层是协议层 ——
/// 让它依赖 `i18n` 会把分层搞坏，让它在内部维护中英对照表则是"同一事实两处维护"。
/// 所以协议层只回答「**为什么**失败」（连参数一起带上），**措辞交给界面**。
///
/// `Display` 用的是**中性英文**：它的用途是 `?` 与 `anyhow` 的错误链、
/// 以及日志 —— 不是给最终用户看的文案。给用户看的中文/英文由界面层渲染。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsError {
    /// 一个地址都没填
    Empty,
    /// 超过上限
    TooMany { got: usize },
    /// 填了 IPv6（本版只写 IPv4 的 nameserver 行）
    Ipv6 { got: String },
    /// 不是合法的 IPv4
    NotIpv4 { got: String },
    /// 是回环地址（接受它只会让解析静默失败）
    Loopback { got: String },
}

impl DnsError {
    /// 机器可读的名字（写日志 / IPC 回执用，**不是**用户文案）。
    pub fn as_str(&self) -> &'static str {
        match self {
            DnsError::Empty => "empty",
            DnsError::TooMany { .. } => "too_many",
            DnsError::Ipv6 { .. } => "ipv6_unsupported",
            DnsError::NotIpv4 { .. } => "not_ipv4",
            DnsError::Loopback { .. } => "loopback",
        }
    }
}

impl std::fmt::Display for DnsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DnsError::Empty => write!(f, "no DNS server given"),
            DnsError::TooMany { got } => {
                write!(f, "too many DNS servers: {got} (max {MAX_DNS})")
            }
            DnsError::Ipv6 { got } => write!(f, "IPv6 DNS not supported: {got}"),
            DnsError::NotIpv4 { got } => write!(f, "not a valid IPv4 address: {got}"),
            DnsError::Loopback { got } => {
                write!(f, "loopback address cannot be an upstream DNS: {got}")
            }
        }
    }
}

impl std::error::Error for DnsError {}

pub fn parse_dns_list(input: &str) -> Result<Vec<std::net::Ipv4Addr>, DnsError> {
    let parts: Vec<&str> = input
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Err(DnsError::Empty);
    }
    if parts.len() > MAX_DNS {
        return Err(DnsError::TooMany { got: parts.len() });
    }
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        // 含冒号的多半是想填 IPv6：明确说明，别让用户对着"格式错误"猜
        if p.contains(':') {
            return Err(DnsError::Ipv6 { got: p.to_string() });
        }
        match p.parse::<std::net::Ipv4Addr>() {
            Ok(ip) => {
                // 回环地址不是有效的上游 DNS：接受它只会让解析静默失败
                if ip.is_loopback() {
                    return Err(DnsError::Loopback { got: p.to_string() });
                }
                out.push(ip);
            }
            Err(_) => {
                return Err(DnsError::NotIpv4 { got: p.to_string() })
            }
        }
    }
    Ok(out)
}

/// 可写的系统设置项（**白名单**）。
///
/// 只列真正有消费者、能立即生效的项。静态 IP 暂不列入：它需要 aether-init 侧
/// 开机读取并配置，否则写了没人读 —— 那是假功能，不是"未完成的功能"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingKey {
    /// DNS 服务器列表（写入 `/etc/resolv.conf`，立即生效）。
    Dns,
}

impl SettingKey {
    /// 线上表示（与 `serde` 的 rename 保持一致；两侧各写一份必然分叉，故有断言钉住）。
    pub fn as_str(self) -> &'static str {
        match self {
            SettingKey::Dns => "dns",
        }
    }

    /// 从字符串解析（白名单；**未知一律 `None`**）。
    pub fn parse(s: &str) -> Option<SettingKey> {
        match s {
            "dns" => Some(SettingKey::Dns),
            _ => None,
        }
    }
}

/// 系统服务 → 客户端的响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum Response {
    Pong,
    /// AI 的文本回复（流式场景下会多次下发增量）。
    ChatChunk {
        session_id: String,
        delta: String,
        done: bool,
        /// 本轮回答实际使用的推理通道（"local"/"cloud"；None = 旧客户端/未知，
        /// 顶栏 AI 三态据此渲染）。`#[serde(default)]` 保证向后兼容：
        /// 旧客户端收新包、新客户端收旧包都不崩。
        #[serde(default)]
        channel: Option<String>,
    },
    ToolResult {
        tool: String,
        ok: bool,
        output: String,
    },
    SysInfo(SysReport),
    /// 设置写入回执（`Request::SetSetting` 的应答）。
    ///
    /// `ok = false` 时 `message` 说的是**为什么拒绝**（校验不过 / 权限不足 / 写失败），
    /// 而不是空话 —— 设置页要把它原样显示给用户。
    SettingAck {
        key: String,
        ok: bool,
        message: String,
    },
    /// 策略列表（`Request::GetPolicy` 的应答）。
    PolicyList {
        entries: Vec<PolicyEntryWire>,
    },
    /// 对时结果（`Request::SyncTime` 的应答）。
    TimeSync {
        ok: bool,
        message: String,
        /// 相对系统时钟的偏移（毫秒，正 = 服务器比本机快）
        offset_ms: i64,
    },
    /// 时间同步状态（`Request::GetTimeStatus` 的应答）。
    TimeStatus {
        /// 当前系统时区名（读不到就是空串）
        timezone: String,
        /// 上次对时的偏移（毫秒）；从未对过时为 `i64::MIN`（**不假装是 0**）
        last_offset_ms: i64,
        /// 上次对时的 Unix 秒；从未对过为 0
        last_sync_unix: i64,
    },
    /// 投递目录里的更新包名（`Request::ListUpdates` 的应答）。
    UpdateList {
        packages: Vec<String>,
        /// 当前版本（供界面判断"这个包能不能装"）
        current_version: String,
        /// 是否有已暂存、等待重启应用的包
        staged_version: Option<String>,
    },
    /// 显示输出列表（`Request::GetDisplays` 的应答）。
    DisplayList {
        /// 合成器实际驱动的输出下标（约定见 `aetherd::display::DRIVEN_INDEX`）
        driven_index: u32,
        outputs: Vec<crate::DisplayWire>,
    },
    /// 可移动设备列表（`Request::ListRemovable` 的应答）。
    /// 检测到的外设列表（§3.7 最小切片，只读）。
    PeripheralList {
        list: Vec<PeripheralWire>,
    },
    /// 人类账户列表（§2.3，只读）。
    UserList {
        list: Vec<UserInfo>,
    },
    RemovableList {
        devices: Vec<crate::RemovableWire>,
    },
    /// 挂载/卸载的回执。
    RemovableAck {
        ok: bool,
        message: String,
    },
    /// 暂存更新的回执。
    UpdateStaged {
        ok: bool,
        message: String,
        version: Option<String>,
    },
    /// 快照列表（`Request::GetSnapshots` 的应答）。
    SnapshotList {
        items: Vec<SnapshotWire>,
    },
    /// 快照创建/回滚的回执。
    SnapshotAck {
        ok: bool,
        message: String,
        /// 回滚时每个文件一行说明（创建时为空）
        notes: Vec<String>,
    },
    /// 策略写入回执（`Request::SetToolPolicy` 的应答）。
    PolicyAck {
        tool: String,
        ok: bool,
        message: String,
    },
    /// 网页抓取结果（`Request::FetchPage` 的应答）。
    ///
    /// `ok = false` 时 `message` 是**为什么**（DNS 失败 / 内网地址被拒 /
    /// HTTP 非 200 / 内容类型不支持 / 跳转过多），界面原样显示 ——
    /// 浏览器窗口报一句"加载失败"而不说原因，用户连换个地址试都不知道该改什么。
    PageFetched {
        ok: bool,
        /// 跟完跳转之后的最终地址；失败时是清洗后的输入（可能被补了 `https://`）
        final_url: String,
        /// `<title>`；没有就是空串
        title: String,
        /// 正文（去标签、空白规范化、按 `max_chars` 截断）
        text: String,
        /// 页面上抽出来的链接（已绝对化）。
        ///
        /// **不带位置**：正文经过空白规范化，扫描 HTML 时记的字符偏移
        /// 在规范化之后全都对不上；带可见文字由显示层按行匹配更诚实 ——
        /// 被折行切断的链接就匹配不上，宁可不点，也不要让用户点到一个错的目标。
        #[serde(default)]
        links: Vec<PageLink>,
        /// 截断/跳过说明；没有就是空串
        message: String,
    },
    ServiceAck {
        unit: String,
        ok: bool,
        message: String,
    },
    /// 电源动作受理回执（`Request::SystemPower` 的应答）。
    ///
    /// 注意语义：`accepted = true` 只表示**受理**，不表示"已经关机了" ——
    /// 关机过程中进程会消失，不可能再回一条"完成"。调用方据此提示用户
    /// "正在关机"，而不是"已关机"。
    /// 改口令的结果（§2.3）。`message` 里**不含口令**。
    PasswordAck {
        ok: bool,
        message: String,
    },
    PowerAck {
        action: PowerAction,
        accepted: bool,
        message: String,
    },
    /// 剪贴板内容（`Request::ClipboardGet` 的应答）。
    ClipboardText {
        text: String,
    },
    /// 剪贴板写入确认（`Request::ClipboardSet` 的应答），`bytes` 为写入字节数。
    ClipboardWritten {
        bytes: usize,
    },
    /// 配置重载已受理（aetherd 即将退出，由 aether-init 用新配置重启它）。
    ConfigReloading,
    /// 桌面行为指令（aetherd → Shell/合成器）：切换布局、开关通知等。
    /// Shell 收到后执行本地动作，这是"AI 操作桌面"的正道。
    Action {
        name: String,
        arguments: serde_json::Value,
    },
    /// L2+ 操作待用户确认：UI 应弹确认卡片，展示参数与后果；
    /// 用户允许后带 `approval` 令牌重发 `Request::ToolCall`。
    NeedsConfirmation {
        tool: String,
        /// 权限等级：2 = L2 敏感写，3 = L3 危险
        level: u8,
        /// 参数明文（原样展示给用户，不做美化）
        arguments: serde_json::Value,
        /// 一句话后果说明
        consequence: String,
        /// L3 需回显确认的**目标值**（如 "/dev/vda"）；None = 只需点确认
        echo_required: Option<String>,
        /// 一次性确认令牌（5 分钟内有效，用后即废）
        token: String,
    },
    /// UI 通道注册成功：此后本连接可以兑现确认令牌。
    UiRegistered,
    /// 用户拒绝确认的回执（令牌已撤销，审计已落 `denied_by_user`）。
    ConfirmCancelled {
        /// 被撤销的令牌
        token: String,
    },
    Error {
        code: u32,
        message: String,
    },
}

/// aetherd serve 的默认监听端口。
pub const DEFAULT_PORT: u16 = 7311;

/// aether-init 服务控制（PID 1）的监听端口。
pub const INIT_PORT: u16 = 7312;

/// aether-init 服务控制通道的 Unix socket 路径（Linux，0600 root-only）。
///
/// 同 `UNIX_SOCKET_PATH` 的理由：**连接侧与监听侧必须一致**。此前这个字面量
/// 在三个 crate 里各写了一份（`aether-init/src/ipc.rs`、`aetherd/src/main.rs`、
/// `aether-ops`），任何一处改动都会变成"连不上"这种最难查的故障。
/// 2026-10-02 功能批次 I 收拢到这里（协议 crate 是"跨组件契约"的家）。
///
/// 权限由 aether-init 在 bind 后设为 0600，且 `peer_uid` 只接受 root/同 uid ——
/// 因此"谁能改系统服务"由内核保证，不依赖调用方自觉。
pub const INIT_SOCKET_PATH: &str = "/run/aether-init.sock";

/// aetherd 的 Unix socket 路径（**默认通道**，0600）。
///
/// 放在协议 crate 里而不是各组件各写一遍：aetherd（监听侧）与合成器（连接侧）
/// 必须用同一条路径，两处字面量一旦漂开就变成"连不上"这种最难查的故障。
/// 0600 由 aetherd 在 bind 后设置；`/run` 属 root，因此非 root 进程既建不了也连不上 ——
/// 这正是 `RegisterUi` 需要的"对端身份"保证（2026-10-02 审计 M-17）。
pub const UNIX_SOCKET_PATH: &str = "/run/aetherd.sock";

/// UI 通道密钥的落盘位置（aetherd 生成、合成器读取，0600）。
///
/// 同 `UNIX_SOCKET_PATH`：两侧必须一致，所以定义在这里。
/// **它不在 AI 的读取白名单内**（`aetherd::tools::READ_DENY_SUBPATHS` 明确拒绝 `ui.key`）——
/// 2026-10-02 审计 H-1：放在 `/var/log/aether/` 时，`read_file` 能把密钥交给任意本机进程。
pub const UI_KEY_PATH: &str = "/run/aether/ui.key";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SysInfoScope {
    Cpu,
    Memory,
    Disk,
    Network,
    Services,
    All,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
    Status,
}

/// 电源动作。
///
/// **没有 `Logout`**：注销 = 重启合成器（`compositor.json` 的 `restart:true` 会让
/// aether-init 拉起它），那是合成器自己的事，不需要经过 PID 1 —— 放进这里
/// 会让人以为"注销"也要整机权限。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// 关机（`reboot(RB_POWER_OFF)`）
    PowerOff,
    /// 重启（`reboot(RB_AUTOBOOT)`）
    Reboot,
}

impl PowerAction {
    /// 稳定的字符串标识：**用于回显确认与审计**（两种用途都要求跨版本稳定，
    /// 所以不用 `Debug` 格式 —— 那个会随代码改动而变）。
    pub fn as_str(&self) -> &'static str {
        match self {
            PowerAction::PowerOff => "poweroff",
            PowerAction::Reboot => "reboot",
        }
    }

    /// 从字符串解析（大小写不敏感）。未知值返回 None —— 调用方负责报错。
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "poweroff" | "power_off" | "shutdown" => Some(PowerAction::PowerOff),
            "reboot" | "restart" => Some(PowerAction::Reboot),
            _ => None,
        }
    }
}

/// 系统状态汇报（M4/M5 由 aetherd 与 aether-ops 填充真实数据）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SysReport {
    pub cpu_percent: Option<f32>,
    pub mem_used_mb: Option<u64>,
    pub mem_total_mb: Option<u64>,
    pub uptime_secs: Option<u64>,
    pub services: Vec<ServiceStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub unit: String,
    pub state: String,
    pub pid: Option<u32>,
    /// 服务定义的重启策略：巡检方据此统一 restart 行为（默认 true 兼容旧端点）
    #[serde(default = "default_true")]
    pub restart: bool,
    /// 关键服务标记：崩溃时告警升级
    #[serde(default)]
    pub essential: bool,
}

fn default_true() -> bool {
    true
}

/// 把一条请求编码为一行 JSON（newline-delimited JSON，socket 帧协议）。
pub fn encode<T: Serialize>(msg: &T) -> String {
    let mut s = serde_json::to_string(msg).expect("aether-ipc: 序列化失败");
    s.push('\n');
    s
}

/// 从一行 JSON 解码一条消息。
pub fn decode<'a, T: Deserialize<'a>>(line: &'a str) -> anyhow::Result<T> {
    Ok(serde_json::from_str(line.trim())?)
}


// ---------------------------------------------------------------------------
// 对端身份（SO_PEERCRED）
// ---------------------------------------------------------------------------

/// 是否允许该 uid 连接本机 IPC（**纯函数，跨平台可测**）。
///
/// 只允许 root（uid 0）：当前没有用户模型，合成器与 CLI 都以 root 运行。
/// **读不到对端身份时一律拒绝**（fail-closed）—— "不知道对方是谁"不等于"可以放行"。
///
/// 判据**只有这一处**：aetherd 与 aether-init 共用它。两处各写一份迟早会分叉，
/// 而"一个入口严、另一个松"正是这类检查最容易出的问题。
pub fn peer_uid_allowed_with(uid: Option<u32>, trusted_uid: u32) -> bool {
    matches!(uid, Some(u) if u == 0 || u == trusted_uid)
}

/// 以**本进程自身的 uid** 为可信身份（Linux）。
///
/// 语义：root 永远放行；此外只放行"与本进程同一个用户"的连接 ——
/// 服务若以非 root 用户运行，接受同用户连接是自然的，而它也造不出 root-only 的 socket。
/// 这是 aetherd 与 aether-init 统一后的判据（原先两处写法不同，见审计 M-17 残余）。
#[cfg(target_os = "linux")]
pub fn peer_uid_allowed(uid: Option<u32>) -> bool {
    // SAFETY: getuid 不会失败、无副作用、无参数。
    let me = unsafe { libc::getuid() };
    peer_uid_allowed_with(uid, me)
}

/// 读取 Unix socket 对端的 uid（`SO_PEERCRED`）。读不到返回 `None`。
///
/// **不用 `UnixStream::peer_cred()`**：它在 rustc 1.98 上仍是 unstable
/// （`peer_credentials_unix_socket`）—— 这个坑只有 musl 静态检查能发现，
/// 因为 Windows 编译不到这段代码。改用 `libc::getsockopt`（与 aether-init 同一套）。
#[cfg(target_os = "linux")]
pub fn peer_uid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `cred` 是 POD，先清零再交给内核填写；长度按类型给出。
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc == 0 {
        Some(cred.uid)
    } else {
        None
    }
}

/// 校验对端身份，**不通过时返回拒绝原因**（便于调用方打印统一格式的日志）。
///
/// 返回 `Err(reason)` 即应断开该连接。**读不到身份不是"跳过检查"**，而是拒绝。
#[cfg(target_os = "linux")]
pub fn check_peer(stream: &std::os::unix::net::UnixStream) -> Result<(), String> {
    let uid = peer_uid(stream);
    if peer_uid_allowed(uid) {
        Ok(())
    } else {
        // 中性英文：这一层是协议/日志层，不该替用户选语言（同 `DnsError::Display`）
        Err(format!("peer uid {uid:?} is not root (SO_PEERCRED)"))
    }
}

/// 非 Linux 的 unix（如 macOS）：没有 `SO_PEERCRED`（那边是 `LOCAL_PEERCRED`，语义不同）。
///
/// **不假装检查过** —— 明确返回错误（fail-closed）。当前部署目标只有 Linux，
/// 若将来要支持别的 unix，应在这里补对应实现，而不是悄悄放行。
#[cfg(all(unix, not(target_os = "linux")))]
pub fn check_peer(_stream: &std::os::unix::net::UnixStream) -> Result<(), String> {
    Err("no SO_PEERCRED on this platform; cannot verify the peer (rejecting)".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// §3.5：`en` 是后加的字段，**旧版本发来的请求里没有它**也必须能解析。
    ///
    /// 不手写 JSON：协议是 `type` 内部标签的形式，手写容易写成别的形状
    /// （第一版我就写错了，是这条测试自己报的错）。
    /// 这里从 `encode` 的真实输出里**删掉 `en` 字段**，得到"旧版本会发的东西"。
    #[test]
    fn chat_request_without_lang_field_still_decodes() {
        let line = encode(&Request::Chat {
            session_id: "s1".into(),
            text: "hi".into(),
            en: false,
            frame: None,
        });
        let without = line.replace(",\"en\":false", "");
        assert_ne!(line, without, "删不掉 en 字段说明编码形状变了，测试需要更新");
        match decode(&without).expect("旧请求应当能解析") {
            Request::Chat { en, text, .. } => {
                assert!(!en, "缺省应当是中文（en=false）");
                assert_eq!(text, "hi");
            }
            other => panic!("应是 Chat，实得 {other:?}"),
        }
    }

    /// 「AI 可见屏幕」：不带快照时，**线上形状必须与加字段之前一字不差**。
    ///
    /// 这条比"能解析"更严：`skip_serializing_if` 一旦漏写，就会多出 `"frame":null`，
    /// 整条 IPC 线的字节跟着变 —— 而线上还有不认这个字段的旧版 `aetherd`。
    #[test]
    fn chat_without_frame_has_no_frame_key() {
        let line = encode(&Request::Chat {
            session_id: "s1".into(),
            text: "hi".into(),
            en: true,
            frame: None,
        });
        assert!(!line.contains("frame"), "关闭设置时不该出现 frame 键：{line}");
        match decode(&line).unwrap() {
            Request::Chat { frame, .. } => assert!(frame.is_none()),
            other => panic!("应是 Chat，实得 {other:?}"),
        }
    }

    /// 带快照时 base64 原样往返（它是二进制，不该被任何一层重编码）。
    #[test]
    fn chat_frame_roundtrip() {
        let frame = FrameWire {
            png_b64: "iVBORw0KGgo=".into(),
            w: 1024,
            h: 768,
        };
        let line = encode(&Request::Chat {
            session_id: "s1".into(),
            text: "这个按钮在哪".into(),
            en: false,
            frame: Some(frame.clone()),
        });
        match decode(&line).unwrap() {
            Request::Chat { frame: got, text, .. } => {
                assert_eq!(got, Some(frame));
                assert_eq!(text, "这个按钮在哪");
            }
            other => panic!("应是 Chat，实得 {other:?}"),
        }
    }

    #[test]
    fn request_roundtrip() {
        let req = Request::Chat {
            session_id: "s1".into(),
            text: "把窗口排成两列".into(),
            en: false,
            frame: None,
        };
        let line = encode(&req);
        assert!(line.ends_with('\n'));
        let back: Request = decode(&line).unwrap();
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            serde_json::to_value(&back).unwrap()
        );
    }

    #[test]
    fn response_decodes() {
        let r: Response = decode(r#"{"type":"pong","payload":null}"#).unwrap();
        assert!(matches!(r, Response::Pong));
    }

    /// 浏览器通道：请求能省 `max_chars`，应答的五个字段原样往返。
    ///
    /// 「省字段」这条要测：合成器写的是 `max_chars: None`，序列化成 `null`；
    /// 但**手写**协议包 / 更老的客户端可能直接不写这个键 —— 两种都要能解。
    #[test]
    fn fetch_page_messages_round_trip() {
        let req = Request::FetchPage {
            url: "example.com".into(),
            max_chars: Some(40_000),
        };
        let back: Request = decode(&encode(&req)).unwrap();
        assert!(matches!(back, Request::FetchPage { max_chars: Some(40_000), .. }));
        let bare: Request =
            decode("{\"type\":\"fetch_page\",\"payload\":{\"url\":\"example.com\"}}\n").unwrap();
        assert!(matches!(bare, Request::FetchPage { max_chars: None, .. }));

        let resp = Response::PageFetched {
            ok: false,
            final_url: "https://example.com/".into(),
            title: String::new(),
            text: String::new(),
            links: Vec::new(),
            message: "服务器返回 HTTP 404".into(),
        };
        let back: Response = decode(&encode(&resp)).unwrap();
        match back {
            Response::PageFetched { ok: false, message, .. } => {
                assert!(message.contains("404"), "原因要原样带回来：{message}")
            }
            other => panic!("解出来的不是 PageFetched：{other:?}"),
        }
    }

    #[test]
    fn chat_chunk_roundtrip_with_channel() {
        let r = Response::ChatChunk {
            session_id: "s1".into(),
            delta: "好的".into(),
            done: true,
            channel: Some("local".into()),
        };
        let back: Response = decode(&encode(&r)).unwrap();
        match back {
            Response::ChatChunk { channel, delta, done, .. } => {
                assert_eq!(channel.as_deref(), Some("local"));
                assert_eq!(delta, "好的");
                assert!(done);
            }
            other => panic!("应为 ChatChunk，实得 {other:?}"),
        }
    }

    #[test]
    fn chat_chunk_without_channel_decodes_to_none() {
        // 向后兼容：旧服务端下发的无 channel 包也能解析
        let r: Response = decode(r#"{"type":"chat_chunk","payload":{"session_id":"s1","delta":"hi","done":false}}"#).unwrap();
        match r {
            Response::ChatChunk { channel, .. } => assert_eq!(channel, None),
            other => panic!("应为 ChatChunk，实得 {other:?}"),
        }
    }

    /// 电源动作的协议往返 + `as_str`/`parse` 必须互逆。
    ///
    /// `as_str` 用于**回显确认与审计**：如果它和 `parse` 不互逆，就会出现
    /// "卡片让你输入 poweroff、实际却不认"这种自相矛盾的交互。
    #[test]
    fn power_action_roundtrip_and_string_contract() {
        for a in [PowerAction::PowerOff, PowerAction::Reboot] {
            let r = Request::SystemPower { action: a };
            match decode::<Request>(&encode(&r)).unwrap() {
                Request::SystemPower { action } => assert_eq!(action, a),
                other => panic!("应为 SystemPower，实得 {other:?}"),
            }
            assert_eq!(
                PowerAction::parse(a.as_str()),
                Some(a),
                "as_str 与 parse 必须互逆：{a:?}"
            );
        }
        // 大小写与常见别名（用户手输的可能带空格/大写）
        assert_eq!(PowerAction::parse(" PowerOff "), Some(PowerAction::PowerOff));
        assert_eq!(PowerAction::parse("REBOOT"), Some(PowerAction::Reboot));
        // 未知值必须返回 None（调用方据此报错，不能默默当成关机）
        assert_eq!(PowerAction::parse("sleep"), None);
        assert_eq!(PowerAction::parse(""), None);
        // 序列化形态稳定（审计与回显都依赖它）
        assert_eq!(
            serde_json::to_string(&PowerAction::PowerOff).unwrap(),
            "\"power_off\""
        );
    }

    #[test]
    fn ui_registration_and_cancel_roundtrip() {
        // 令牌绑定确认方（P1-8）与拒绝通路（P1-9）的协议面
        let r = Request::RegisterUi { key: "deadbeef".into(), en: false };
        match decode::<Request>(&encode(&r)).unwrap() {
            Request::RegisterUi { key, .. } => assert_eq!(key, "deadbeef"),
            other => panic!("应为 RegisterUi，实得 {other:?}"),
        }
        let c = Request::ConfirmCancel { token: "abc".into() };
        match decode::<Request>(&encode(&c)).unwrap() {
            Request::ConfirmCancel { token } => assert_eq!(token, "abc"),
            other => panic!("应为 ConfirmCancel，实得 {other:?}"),
        }
        let u = Response::UiRegistered;
        assert!(matches!(decode::<Response>(&encode(&u)).unwrap(), Response::UiRegistered));
        let cc = Response::ConfirmCancelled { token: "abc".into() };
        match decode::<Response>(&encode(&cc)).unwrap() {
            Response::ConfirmCancelled { token } => assert_eq!(token, "abc"),
            other => panic!("应为 ConfirmCancelled，实得 {other:?}"),
        }
    }

    /// 剪贴板请求/应答的编解码往返。
    ///
    /// 单独成测试而不是塞进上面的 UI 注册用例：失败时的报错才会指向正确的地方
    /// （第四轮审查 P3-5 —— 之前它被插在 `ui_registration_and_cancel_roundtrip`
    /// 里，名字与内容不符）。
    #[test]
    fn clipboard_roundtrip() {
        let req = Request::ClipboardSet { text: "跨进程\n内容".into() };
        match decode::<Request>(&encode(&req)).unwrap() {
            Request::ClipboardSet { text } => assert_eq!(text, "跨进程\n内容"),
            other => panic!("应为 ClipboardSet，实得 {other:?}"),
        }
        match decode::<Request>(&encode(&Request::ClipboardGet)).unwrap() {
            Request::ClipboardGet => {}
            other => panic!("应为 ClipboardGet，实得 {other:?}"),
        }
        let resp = Response::ClipboardText { text: "abc".into() };
        match decode::<Response>(&encode(&resp)).unwrap() {
            Response::ClipboardText { text } => assert_eq!(text, "abc"),
            other => panic!("应为 ClipboardText，实得 {other:?}"),
        }
        let resp = Response::ClipboardWritten { bytes: 42 };
        match decode::<Response>(&encode(&resp)).unwrap() {
            Response::ClipboardWritten { bytes } => assert_eq!(bytes, 42),
            other => panic!("应为 ClipboardWritten，实得 {other:?}"),
        }
    }

    #[test]
    fn tool_call_without_approval_decodes_to_none() {
        // 向后兼容：不带 approval 字段的 ToolCall 仍可解析（默认 None）
        let r: Request = decode(
            r#"{"type":"tool_call","payload":{"session_id":"s","tool":"read_file","arguments":{"path":"/tmp/a"}}}"#,
        )
        .unwrap();
        match r {
            Request::ToolCall { approval, tool, .. } => {
                assert_eq!(approval, None);
                assert_eq!(tool, "read_file");
            }
            other => panic!("应为 ToolCall，实得 {other:?}"),
        }
    }
    /// 对端身份判据：只放行 root，且**未知身份一律拒绝**。
    ///
    /// 这条测试的意义是把"fail-closed"钉死：改成 `uid != Some(1000)` 那种
    /// 黑名单式写法（常见错误方向）会立刻变红。
    #[test]
    fn peer_uid_must_be_root_or_same_user_and_unknown_is_rejected() {
        // root 永远放行（无论本进程是谁）
        assert!(peer_uid_allowed_with(Some(0), 0));
        assert!(peer_uid_allowed_with(Some(0), 1000), "root 应无条件放行");
        // 本进程自身的 uid 放行（服务以非 root 运行时接受同用户连接）
        assert!(peer_uid_allowed_with(Some(1000), 1000));
        // 其它 uid 一律拒绝
        assert!(!peer_uid_allowed_with(Some(1000), 0), "普通用户不得连 root 的 IPC");
        assert!(!peer_uid_allowed_with(Some(1), 1000));
        // **fail-closed**：读不到身份必须拒绝（最关键的一条）
        assert!(!peer_uid_allowed_with(None, 0));
        assert!(!peer_uid_allowed_with(None, 1000));
    }

    #[test]
    fn setting_key_whitelist_rejects_unknown_and_matches_wire_form() {
        // 白名单：只有已知键能解析
        assert_eq!(SettingKey::parse("dns"), Some(SettingKey::Dns));
        assert_eq!(SettingKey::parse(""), None);
        assert_eq!(SettingKey::parse("DNS"), None, "大小写不敏感会扩大攻击面，明确要求小写");
        // 危险形状一律拒绝（这些是"任意字符串当键"实现里最容易出事的形式）
        for evil in ["../etc/passwd", "dns\n", "dns ", " dns", "dns;reboot", "aetherd.sock"] {
            assert_eq!(SettingKey::parse(evil), None, "不该接受 {evil:?}");
        }
        // 线上表示必须与 as_str 一致（两侧各写一份必然分叉）
        let json = serde_json::to_string(&SettingKey::Dns).unwrap();
        assert_eq!(json, format!("\"{}\"", SettingKey::Dns.as_str()));
        // 未知键在**解码阶段**就被拒（不是等到用的时候才检查）
        assert!(serde_json::from_str::<SettingKey>("\"nope\"").is_err());
    }

    #[test]
    fn dns_validator_is_shared_and_strict() {
        assert_eq!(parse_dns_list("1.1.1.1").unwrap().len(), 1);
        assert_eq!(parse_dns_list("1.1.1.1, 8.8.8.8").unwrap().len(), 2);
        // 顺序即优先级，不能被改动
        let v = parse_dns_list("9.9.9.9, 1.1.1.1").unwrap();
        assert_eq!(v[0].to_string(), "9.9.9.9");
        // 拒绝路径（每条理由都要非空 —— 界面直接显示它）
        for (bad, why) in [
            ("", "空"),
            ("1.1.1.1, 8.8.8.8, 9.9.9.9, 4.4.4.4", "超 3 个"),
            ("::1", "IPv6"),
            ("1.1.1", "段数不足"),
            ("999.1.1.1", "越界"),
            ("01.2.3.4", "前导零"),
            ("1.1.1.1; reboot", "注入形状"),
            ("127.0.0.1", "回环"),
            ("localhost", "域名不是地址"),
        ] {
            let r = parse_dns_list(bad);
            assert!(r.is_err(), "{bad:?}（{why}）应被拒绝");
            // 现在断言的是**枚举**（不再绑定文案措辞）：既能说清理由，
            // 也不会因为改一句话就让测试红
            let e = r.unwrap_err();
            assert!(
                !e.to_string().is_empty() && !e.as_str().is_empty(),
                "{bad:?} 的理由不能为空（Display 与机器名都要有）"
            );
        }
    }

    #[test]
    fn tool_policy_wire_round_trips_and_matches_serde_names() {
        for (p, name) in [
            (ToolPolicyWire::Default, "default"),
            (ToolPolicyWire::Ask, "ask"),
            (ToolPolicyWire::Allow, "allow"),
            (ToolPolicyWire::Deny, "deny"),
        ] {
            let json = serde_json::to_string(&p).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            assert_eq!(serde_json::from_str::<ToolPolicyWire>(&json).unwrap(), p);
        }
        // 不认识的值必须解码失败（否则会静默退回默认，把"禁了"变成"按等级"）
        assert!(serde_json::from_str::<ToolPolicyWire>("\"maybe\"").is_err());
    }

    #[test]
    fn policy_entry_round_trips() {
        let e = PolicyEntryWire {
            tool: "system_power".to_string(),
            level: 3,
            policy: ToolPolicyWire::Deny,
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<PolicyEntryWire>(&json).unwrap(), e);
    }

    #[test]
    fn time_messages_round_trip() {
        // 本 crate 内部的测试用 `crate::`（不能用 `aether_ipc::` —— 那是外部视角）
        // `Request`/`Response` **没有实现 `PartialEq`**（也不该为了测试加一个 derive），
        // 所以这里用"解码后再编码、与原串比对"+ 逐字段匹配来验往返。
        let req = Request::SetTimezone { name: "Asia/Shanghai".into() };
        let s = crate::encode(&req);
        match crate::decode::<Request>(&s).expect("应当能解码") {
            Request::SetTimezone { name } => assert_eq!(name, "Asia/Shanghai"),
            other => panic!("解错了：{other:?}"),
        }
        assert_eq!(crate::encode(&crate::decode::<Request>(&s).unwrap()), s, "编码要稳定");

        let st = Response::TimeStatus {
            timezone: "Asia/Shanghai".into(),
            last_offset_ms: i64::MIN,
            last_sync_unix: 0,
        };
        let s2 = crate::encode(&st);
        // 「从未对过」用 i64::MIN 表示：0 是一个合法的偏移（完全准），两者不能混
        match crate::decode::<Response>(&s2).expect("应当能解码") {
            Response::TimeStatus { timezone, last_offset_ms, last_sync_unix } => {
                assert_eq!(timezone, "Asia/Shanghai");
                assert_eq!(last_offset_ms, i64::MIN);
                assert_eq!(last_sync_unix, 0);
            }
            other => panic!("解错了：{other:?}"),
        }
        // 对时回执也要能往返
        let ts = Response::TimeSync { ok: true, message: "偏移 12 ms".into(), offset_ms: 12 };
        let s3 = crate::encode(&ts);
        assert_eq!(crate::encode(&crate::decode::<Response>(&s3).unwrap()), s3);
    }

}
