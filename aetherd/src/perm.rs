//! 权限模型与审计日志 —— docs/AI权限模型（AI-PERMISSIONS）-2026-09-05.md 的实现。
//!
//! 原则：AI 无所不知（可读），但不会不问就动手（受控可写）。

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    /// 只读：查状态、读文件
    L0 = 0,
    /// 可逆写：改壁纸、开关服务
    L1 = 1,
    /// 敏感写：装卸软件、改设置、删用户文件（需确认）
    L2 = 2,
    /// 危险：格式化、改内核参数、批量删除（双重确认）
    L3 = 3,
}

impl fmt::Display for Level {
    /// 审计日志里存的是**稳定 token**（`L0`…`L3`），不是人话名（§3.5）。
    ///
    /// 理由：这一列是**写进日志**的（`Gate::audit_call`），写进去那一刻就定死了；
    /// 若写的是「L2 敏感写」，日志就永久绑定了中文（或者英文），
    /// 而审计页要给人看。所以存 token，显示时用 `label(en)` 取词。
    /// 兼容：旧日志里已是「L2 敏感写」，显示层对不认识的值原样透传。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Level::L0 => "L0",
            Level::L1 => "L1",
            Level::L2 => "L2",
            Level::L3 => "L3",
        })
    }
}


/// 工具执行请求经过的权限闸门。
pub struct Gate {
    /// 审计日志路径（追加写）
    audit_path: PathBuf,
    /// 允许的最高自动通过等级。
    ///
    /// **私有**（2026-10-02 审计 I-9）：此前是 `pub` 字段，任何模块都能
    /// `gate.auto_approve_below = Level::L3` 把闸门整体拆掉，而审计日志里
    /// 看不出"是谁改的、什么时候改的"。现在只能通过构造器设定，外部只读。
    auto_approve_below: Level,
    /// 被用户**明确拒绝**过的操作指纹 → 拒绝时刻。
    ///
    /// 存在意义：让"用户拒绝了"成为服务端的一个持久事实。在此之前，
    /// 合成器的"拒绝"只是本地 UI 状态（不发 IPC），服务端既不撤销令牌，
    /// 也不知道发生过拒绝，`Verdict::Denied` 因此永远不可达。
    denied: Mutex<HashMap<String, Instant>>,
    /// 逐工具策略（§5.3）。**放在闸门里**而不是调用方：判定与策略必须在一起，
    /// 分开放迟早会出现"某条路径忘了看策略"的口子。
    policy: Mutex<crate::policy::Policy>,
}

impl Gate {
    /// 当前自动放行阈值（只读）。
    pub fn auto_approve_below(&self) -> Level {
        self.auto_approve_below
    }
}

/// 用户拒绝后，同一操作在此时长内不再重复询问（直接 Denied）。
const DENY_TTL: Duration = Duration::from_secs(300);

/// 审计日志大小上限（与服务日志的 `logtee::MAX_LOG_BYTES` 取同一值，便于记忆）。
const MAX_AUDIT_BYTES: u64 = 8 * 1024 * 1024;

/// 测试专用：轮转上限调小，让测试**不依赖磁盘空间**。
///
/// 为什么需要它（第三遍审计实测发现）：原来的轮转测试用 `set_len(8MB+1)` 造超限文件，
/// 而 NTFS 的 `set_len` 是**真分配**（不是稀疏文件）—— 在 C 盘只剩 0 字节的机器上
/// 直接 `StorageFull` 失败，测试变红。一个"逻辑测试"不该因为宿主磁盘空间而红，
/// 更不该逼着 CI 准备 8MB 连续空间。测试用 1KB 足够验证轮转逻辑。
#[cfg(test)]
const TEST_AUDIT_BYTES: u64 = 1024;

/// 轮转上限：测试用 1KB，生产用 8MB。
///
/// 注意不能用 `if cfg!(test) { A } else { B }` —— `cfg!` 是**值**层面的条件，
/// 两个分支仍会被名字解析，而 `TEST_AUDIT_BYTES` 只在 test 下存在（构建会报 E0425）。
/// 用 `#[cfg]` 分开的语句块才是"只编译一支"。
fn audit_limit() -> u64 {
    #[cfg(test)]
    {
        TEST_AUDIT_BYTES
    }
    #[cfg(not(test))]
    {
        MAX_AUDIT_BYTES
    }
}

/// 审计裁决列取值。
///
/// 前 5 个与 `docs/AI权限模型（AI-PERMISSIONS）-2026-09-05.md` 的表格一致；`REJECTED_NO_UI` 是第四轮审查
/// 新增的第 6 个 —— "未注册通道访问剪贴板"这类**入侵尝试**必须能与
/// "用户拒绝过"（`denied`）区分开，否则审计无法回答"有没有人在敲门"。
pub mod verdict {
    pub const ALLOWED: &str = "allowed";
    pub const NEEDS_CONFIRMATION: &str = "needs_confirmation";
    pub const DENIED_BY_USER: &str = "denied_by_user";
    pub const DENIED: &str = "denied";
    pub const FAILED: &str = "failed";
    /// 未注册为 UI 通道的连接发起了受限请求（剪贴板 / L2+ 令牌兑现）。
    pub const REJECTED_NO_UI: &str = "rejected_no_ui";
}

/// 闸门裁决结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 直接执行
    Allowed,
    /// 需要用户确认（UI 弹卡片；确认后带 approval token 重试）
    NeedsConfirmation,
    /// 拒绝执行（用户已明确拒绝过同一操作）
    Denied(String),
}

/// (tool, arguments) 的规范化指纹。`serde_json::Value::Object` 是 BTreeMap，
/// 键序稳定，因此同样的参数总是得到同样的指纹。
fn deny_key(tool: &str, args: &serde_json::Value) -> String {
    format!("{tool}\u{1}{args}")
}

/// 把目录权限收紧到 `mode`，**不跟随符号链接**。
///
/// 为什么需要它（对抗审查发现）：`set_permissions` 会跟随符号链接 —— `/var` 挂在
/// 外部持久分区上时，攻击者放一个 `log -> /etc`，root 就会把 `/etc` 改成 0700。
/// 这里先判"路径本身是不是链接"，是就拒绝。
///
/// 说明：Linux 上更彻底的做法是 `O_NOFOLLOW|O_DIRECTORY` 打开再 fchmod（无竞态，
/// 见 `aether-init::logtee::set_dir_mode_no_follow`）。aetherd 不为此引入 libc 依赖，
/// 因此这里保留一个很小的 TOCTOU 窗口 —— 利用它需要能在外部分区上预置链接（物理接触前提）。
#[cfg(unix)]
fn set_dir_mode_no_follow(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "目标是符号链接，拒绝改权限",
        ));
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

impl Gate {
    /// 审计日志固定在 /var/log/aether/（持久化分区挂载点），跨重启保留。
    ///
    /// 权限：审计日志含工具参数（路径、探针名等），虽已对剪贴板/文件内容脱敏
    /// （见 `tools::audit_args`），仍不该让同机其它用户读到 —— 目录 0700、文件 0600。
    /// 2026-10-02 审计 M-2：此前两者都靠 umask（推定 0644），与 `ui.key`/`model.json`
    /// 的显式 0600 不一致。
    pub fn new(audit_path: PathBuf) -> Self {
        if let Some(parent) = audit_path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            if let Err(e) = set_dir_mode_no_follow(parent, 0o700) {
                eprintln!("[aetherd] 提示：收紧审计目录权限失败（{e}）—— 已跳过（不跟随符号链接）");
            }
        }
        // 策略文件读不到/坏掉 → 全默认（按等级），并在日志里说明。
        // **不因此启动失败**：把"配置写错"升级成"服务起不来"更糟。
        let (policy, warn) = crate::policy::Policy::load(std::path::Path::new(
            crate::policy::POLICY_PATH,
        ));
        if let Some(w) = warn {
            eprintln!("[aetherd] 权限策略读取失败，已退回默认（按等级）：{w}");
        }
        Self {
            audit_path,
            auto_approve_below: Level::L2,
            denied: Mutex::new(HashMap::new()),
            policy: Mutex::new(policy),
        }
    }

    /// 测试专用：不落盘审计日志。
    #[cfg(test)]
    pub fn for_test() -> Self {
        Self {
            audit_path: PathBuf::from(""),
            auto_approve_below: Level::L2,
            denied: Mutex::new(HashMap::new()),
            policy: Mutex::new(crate::policy::Policy::default()),
        }
    }

    /// 记下"用户拒绝了这个操作"，并清理过期项。
    pub fn mark_denied(&self, tool: &str, args: &serde_json::Value) {
        let mut map = self.denied.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, t| t.elapsed() < DENY_TTL);
        map.insert(deny_key(tool, args), Instant::now());
    }

    /// 该操作是否处于"已被用户拒绝"的冷却期内。
    pub fn is_denied(&self, tool: &str, args: &serde_json::Value) -> bool {
        let mut map = self.denied.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, t| t.elapsed() < DENY_TTL);
        map.contains_key(&deny_key(tool, args))
    }

    /// 裁决一次工具调用。
    ///
    /// 顺序要紧：**先看"用户是否已经拒绝过"**，再走等级闸门。否则被拒绝的
    /// 操作会立刻重新弹卡片，用户永远摆脱不掉同一个请求。
    pub fn judge(&self, tool: &str, level: Level, args: &serde_json::Value, approved: bool) -> Verdict {
        if !approved && self.is_denied(tool, args) {
            // §3.5：存**码 + 秒数**（工具名在审计的另一列里，不在这里重复）
            return Verdict::Denied(format!("user_denied:{}", DENY_TTL.as_secs()));
        }
        // 逐工具策略（§5.3）。顺序：**先看策略**，再落到等级闸门 ——
        // 因为策略里可能有"禁止"（优先于一切）或"允许"（用户显式放宽）。
        let effect = {
            let p = self.policy.lock().unwrap_or_else(|e| e.into_inner());
            p.effective(tool, level, self.auto_approve_below)
        };
        match effect {
            // §3.5：`why` 的 Display 就是码（`policy_deny`）—— 工具名另一列已有
            crate::policy::Effect::Deny(why) => Verdict::Denied(why.to_string()),
            crate::policy::Effect::Allow => Verdict::Allowed,
            crate::policy::Effect::Ask(_) => {
                if approved {
                    Verdict::Allowed
                } else {
                    Verdict::NeedsConfirmation
                }
            }
        }
    }

    /// 当前策略的快照（给界面读取）。
    pub fn policy_snapshot(&self) -> crate::policy::Policy {
        self.policy.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 设置某个工具的策略并存盘。
    ///
    /// **存盘失败必须报出来**：用户改完看到"已保存"而其实没写下去，
    /// 是最难查的一类问题（重启后设置没了，用户只能怀疑自己）。
    pub fn set_tool_policy(
        &self,
        tool: &str,
        p: crate::policy::ToolPolicy,
        path: &std::path::Path,
    ) -> std::io::Result<()> {
        let snapshot = {
            let mut guard = self.policy.lock().unwrap_or_else(|e| e.into_inner());
            guard.set(tool, p);
            guard.clone()
        };
        snapshot.save(path)
    }

    /// 追加一条**带工具参数**的审计记录（参数在内部统一脱敏）。
    ///
    /// 为什么不暴露"传字符串"的入口（代码审查建议，治本）：M-1 修好后又漏过一次 ——
    /// 脱敏只加在 `tools::execute` 一处，`ConfirmCancel` 那条路照样把 `file_write`
    /// 的全文写进日志。**靠"记得调用脱敏函数"是不成立的**（H-2 的教训：按入口手写
    /// 必然漏）。所以这里收 `&Value`，脱敏在方法内部做，调用方**没有**办法传明文。
    pub fn audit_call(
        &self,
        tool: &str,
        level: Level,
        args: &serde_json::Value,
        verdict: &str,
    ) -> std::io::Result<()> {
        self.audit(tool, level, &crate::tools::audit_args(tool, args), verdict)
    }

    /// 追加一条**不带参数**的审计记录（拒绝、注册失败这类没有可记录参数的事件）。
    pub fn audit_note(&self, tool: &str, level: Level, verdict: &str) -> std::io::Result<()> {
        self.audit(tool, level, "", verdict)
    }

    /// 追加一条审计记录。审计失败不阻断执行，但会显式报错给调用方记录。
    ///
    /// `docs/AI权限模型（AI-PERMISSIONS）-2026-09-05.md` 的承诺是"审计写入失败不阻断执行，但**不允许静默
    /// 零留痕**" —— 所以调用方**不应**忽略这里的返回值：至少要在失败时打一条
    /// stderr，否则"审计静默停止"会变成一个查不出原因的现象。
    ///
    /// **私有**：外部只能走 `audit_call`（自动脱敏）或 `audit_note`（无参数），
    /// 这样"忘了脱敏"在类型层面就不可能出现。
    fn audit(&self, tool: &str, level: Level, args: &str, verdict: &str) -> std::io::Result<()> {
        self.rotate_if_needed();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // 目标是符号链接就拒绝：`/var/log/aether` 可能在外部持久分区上，一个
        // `aether-audit.log -> /etc/shadow` 就能让 root 的审计行被追加进任意文件。
        // （与 aether-init 的 logtee 同一类问题 —— 审计自查补齐，不只修日志那一侧。）
        if let Ok(md) = std::fs::symlink_metadata(&self.audit_path) {
            if md.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("审计日志路径是符号链接，拒绝写入: {}", self.audit_path.display()),
                ));
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        // 只在**创建**时生效。
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&self.audit_path)?;
        // **不再对已存在的文件 chmod**（对抗审查发现）：chmod 会跟随符号链接，
        // 等于给出一个"root 改任意文件权限"的原语。新建文件已由 `mode(0o600)` 保证；
        // 若是从旧版本升上来的、权限偏宽的日志文件，手工 `chmod 600` 一次即可。
        writeln!(f, "{ts}\t{level}\t{tool}\t{args}\t{verdict}")
    }

    /// 审计日志超过上限就轮转（旧档只留一份）。
    ///
    /// 为什么需要：审计日志是**追加写且无上限**的，而 aetherd 是常驻守护进程
    /// （`restart` 默认 true）。长期运行必然撑满持久化分区，届时 `audit()` 会
    /// 开始失败 —— 若调用方忽略返回值，安全机制就静默蒸发了。
    /// 第四轮审查（P2-2）发现：服务日志有 8MB 轮转，**安全关键的审计日志反而没有**。
    ///
    /// 与 `aether-init/src/logtee.rs::rotate_in` **同构**（同一形态：单文件按字节改名）。
    ///
    /// **为什么没提取成共享工具**（2026-10-06 复核，附录 HC）：
    /// 这里原先写的是"若将来出现第三处，就该提取"。后来确实出现了第三处
    /// （`aether-ops` 的 `/var/diag` 目录上限），**但它是另一个形态** ——
    /// "目录按数量裁剪"，不是"单文件按字节改名"。所以那条规则的**触发条件是错的**：
    /// 该按**形态**触发，不是按**数量**触发。
    ///
    /// 而同形态这两处也没提取，理由：
    /// * 共同内核只有两行（删 `.1`、把当前改名成 `.1`）；
    /// * **大小检查的位置不同**（logtee 在调用方、这里在函数内）—— 提取就得统一它，**是行为变更**；
    /// * 两者都已有测试；
    /// * 提取要动 **PID 1（`aether-init`）**，回归代价是整个系统起不来 —— 收益不抵风险。
    ///
    /// **若将来再出现"单文件按字节轮转"的第四处，那时才值得提取。**
    ///
    /// 轮转失败不阻断本次写入（下一次写入会再试）；`for_test()` 的空路径直接跳过。
    fn rotate_if_needed(&self) {
        if self.audit_path.as_os_str().is_empty() {
            return;
        }
        let Ok(meta) = std::fs::metadata(&self.audit_path) else {
            return; // 文件还不存在：本次写入会创建它
        };
        let limit = audit_limit();
        if meta.len() <= limit {
            return;
        }
        let old = PathBuf::from(format!("{}.1", self.audit_path.display()));
        let _ = std::fs::remove_file(&old); // 旧档只留一份
        let _ = std::fs::rename(&self.audit_path, &old);
    }
}

/// 一次性确认令牌表。
///
/// 存在意义是让"用户确认过"成为 AI 无法伪造的事实：令牌只经 IPC 发给
/// UI 客户端，绝不进入 LLM 上下文，因此模型无法自我授权。校验时绑定
/// (tool, arguments)，用后即废，并有 5 分钟时效。
#[derive(Default)]
pub struct Approvals {
    inner: Mutex<HashMap<String, Pending>>,
}

struct Pending {
    tool: String,
    args: serde_json::Value,
    issued: Instant,
}

/// 令牌有效期：超过即失效（用户离开后回来点确认不应仍然生效）。
const TOKEN_TTL: Duration = Duration::from_secs(300);

impl Approvals {
    pub fn new() -> Self {
        Self::default()
    }

    /// 签发一次性令牌（同时清理过期项，避免长期运行内存增长）。
    pub fn issue(&self, tool: &str, args: &serde_json::Value) -> String {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, p| p.issued.elapsed() < TOKEN_TTL);
        let token = random_token();
        map.insert(
            token.clone(),
            Pending { tool: tool.to_string(), args: args.clone(), issued: Instant::now() },
        );
        token
    }

    /// 校验并消费令牌。绑定 (tool, arguments)：换个工具或改一个参数都算不匹配。
    pub fn redeem(&self, token: &str, tool: &str, args: &serde_json::Value) -> Result<(), String> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = map.remove(token) else {
            return Err("确认令牌无效或已被使用".into());
        };
        if p.issued.elapsed() >= TOKEN_TTL {
            return Err("确认令牌已过期，请重新确认".into());
        }
        if p.tool != tool {
            return Err(format!("确认令牌与工具不匹配（令牌 {} ≠ 请求 {tool}）", p.tool));
        }
        if p.args != *args {
            return Err("确认令牌与参数不匹配（参数在确认后被改动）".into());
        }
        Ok(())
    }

    /// 撤销令牌（用户点了"拒绝"）。
    ///
    /// 返回被撤销的 (tool, arguments)：上层据此落一条 `denied_by_user` 审计，
    /// 并把该操作记入 Gate 的拒绝冷却。令牌不存在时返回 None（重复拒绝/已过期）。
    pub fn revoke(&self, token: &str) -> Option<(String, serde_json::Value)> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(token).map(|p| (p.tool, p.args))
    }
}

/// 128 位随机令牌（标准库随机哈希种子，无额外依赖）。
pub(crate) fn random_token() -> String {
        // 优先用**操作系统熵源**：`RandomState` 的文档明确说它不用于密码学用途，
    // 而确认令牌是安全边界（批准一次 L2/L3 操作）—— 附录 GB 的审计发现。
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let mut b = [0u8; 16];
        if f.read_exact(&mut b).is_ok() {
            return b.iter().map(|x| format!("{x:02x}")).collect();
        }
    }
    eprintln!("[aetherd] 警告：/dev/urandom 不可用，确认令牌退回非密码学随机源");
    use std::hash::{BuildHasher, Hasher};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut h1 = std::collections::hash_map::RandomState::new().build_hasher();
    h1.write_u64(now);
    let a = h1.finish();
    let mut h2 = std::collections::hash_map::RandomState::new().build_hasher();
    h2.write_u64(!a);
    format!("{a:016x}{:016x}", h2.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 确认令牌是32位十六进制且每次不同() {
        // 附录 GB：令牌是安全边界（批准一次 L2/L3 操作）。
        // 这里锁住两点：**格式不变**（32 个十六进制字符）与**每次不同**（不重复）。
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 32, "令牌长度应为 32");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "令牌应只含十六进制字符");
        assert_ne!(a, b, "两次签发的令牌不应相同");
    }

    fn gate() -> Gate {
        Gate::for_test()
    }

    fn args() -> serde_json::Value {
        serde_json::json!({"disk": "/dev/vda"})
    }

    #[test]
    fn read_ops_pass_through() {
        let g = gate();
        assert_eq!(g.judge("read_file", Level::L0, &args(), false), Verdict::Allowed);
        assert_eq!(g.judge("desktop", Level::L1, &args(), false), Verdict::Allowed);
    }

    #[test]
    fn sensitive_ops_need_confirmation() {
        let g = gate();
        assert_eq!(g.judge("install_disk", Level::L2, &args(), false), Verdict::NeedsConfirmation);
        assert_eq!(g.judge("install_disk", Level::L3, &args(), false), Verdict::NeedsConfirmation);
        assert_eq!(g.judge("install_disk", Level::L2, &args(), true), Verdict::Allowed);
    }

    #[test]
    fn order_is_total() {
        assert!(Level::L0 < Level::L1 && Level::L1 < Level::L2 && Level::L2 < Level::L3);
    }

    /// P1-9：`Verdict::Denied` 必须可达 —— 用户拒绝过同一操作后，
    /// 该操作在冷却期内直接 Denied，而不是再次弹卡片。
    #[test]
    fn user_denial_makes_denied_reachable() {
        let g = gate();
        let a = args();
        // 拒绝前：L3 走确认流程
        assert_eq!(g.judge("install_disk", Level::L3, &a, false), Verdict::NeedsConfirmation);
        // 用户拒绝
        g.mark_denied("install_disk", &a);
        // 拒绝后：同工具同参数 → Denied（带原因）
        match g.judge("install_disk", Level::L3, &a, false) {
            // §3.5：断言**码**而不是措辞（措辞改了不该让测试红）
            Verdict::Denied(reason) => assert!(
                reason.starts_with("user_denied:"),
                "应带 user_denied 码与秒数，实得 {reason}"
            ),
            other => panic!("应被拒绝，实得 {other:?}"),
        }
        // 换参数不受影响（只拒绝被拒过的那一个操作）
        let other = serde_json::json!({"disk": "/dev/sdb"});
        assert_eq!(g.judge("install_disk", Level::L3, &other, false), Verdict::NeedsConfirmation);
        // 已获令牌的放行不受冷却影响（approved 优先）
        assert_eq!(g.judge("install_disk", Level::L3, &a, true), Verdict::Allowed);
    }

    #[test]
    fn token_redeems_once_and_binds_tool_and_args() {
        let a = Approvals::new();
        let args = serde_json::json!({"disk": "/dev/vda", "confirm": "/dev/vda"});
        let tok = a.issue("install_disk", &args);
        assert!(a.redeem(&tok, "install_disk", &args).is_ok());
        // 一次性：再次使用必须失败（防重放）
        assert!(a.redeem(&tok, "install_disk", &args).is_err());
    }

    #[test]
    fn token_rejects_changed_args_or_tool() {
        let a = Approvals::new();
        let args = serde_json::json!({"disk": "/dev/vda"});
        let tok = a.issue("install_disk", &args);
        // 同令牌换目标盘：必须拒绝（参数在确认后被改动）
        let other = serde_json::json!({"disk": "/dev/sda"});
        assert!(a.redeem(&tok, "install_disk", &other).is_err());
        assert!(a.redeem(&tok, "desktop", &args).is_err());
    }

    #[test]
    fn unknown_token_rejected() {
        let a = Approvals::new();
        assert!(a.redeem("deadbeef", "install_disk", &serde_json::json!({})).is_err());
    }

    #[test]
    fn tokens_are_distinct() {
        let a = Approvals::new();
        let args = serde_json::json!({});
        assert_ne!(a.issue("t", &args), a.issue("t", &args));
    }

    /// P1-9：撤销后令牌立即失效，且 revoke 回传被拒操作的完整身份（供审计）。
    #[test]
    fn revoke_invalidates_token_and_reports_identity() {
        let a = Approvals::new();
        let args = serde_json::json!({"disk": "/dev/vda"});
        let tok = a.issue("install_disk", &args);
        let (tool, got_args) = a.revoke(&tok).expect("撤销应返回被拒操作");
        assert_eq!(tool, "install_disk");
        assert_eq!(got_args, args);
        // 撤销后不可兑现（不能"拒绝完又放行"）
        assert!(a.redeem(&tok, "install_disk", &args).is_err());
        // 重复撤销：返回 None，不 panic
        assert!(a.revoke(&tok).is_none());
    }

    /// 生产轮转上限必须是 8MB（与服务日志同值）。
    ///
    /// 这条断言除了钉住数值，还有个副作用：让 `MAX_AUDIT_BYTES` 在 test 构建里
    /// **仍被引用**（否则测试专用的小上限会让它在 `cargo test` 下变成 dead_code 警告）。
    #[test]
    fn production_audit_limit_is_eight_megabytes() {
        assert_eq!(MAX_AUDIT_BYTES, 8 * 1024 * 1024);
        // 编译期即可判定：写成 const 断言，构建失败比测试失败更早、更响。
        const _: () = assert!(
            TEST_AUDIT_BYTES < MAX_AUDIT_BYTES,
            "测试上限必须远小于生产上限（测试要跑得快、不占磁盘）"
        );
    }

    /// P2-2：审计日志超过上限要轮转，且轮转后**新日志只含新记录**。
    #[test]
    fn audit_rotates_when_oversized() {
        let dir = std::env::temp_dir().join("aether_audit_rotate_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("aether-audit.log");
        let g = Gate::new(path.clone());

        // set_len 造超限文件是 O(1) 的**逻辑**操作，但 NTFS 上是真分配 ——
        // 所以测试用 1KB 上限（TEST_AUDIT_BYTES），既快又不依赖磁盘空间。
        std::fs::File::create(&path)
            .expect("建日志文件")
            .set_len(TEST_AUDIT_BYTES + 1)
            .expect("扩容");

        g.audit("read_file", Level::L0, "", "allowed").expect("审计应成功");

        let archived = std::fs::metadata(format!("{}.1", path.display()))
            .expect("旧内容应被归档到 .1");
        assert_eq!(archived.len(), TEST_AUDIT_BYTES + 1, "旧内容应整体归档");
        let now = std::fs::read_to_string(&path).expect("新日志可读");
        assert!(now.contains("read_file"), "新日志应含新写入的一条：{now:?}");
        assert!(now.len() < 1000, "新日志不应含旧内容（只有一条记录）：{now:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 审计文件不存在时不应因轮转检查而失败 —— 首次写入要能正常创建。
    #[test]
    fn audit_creates_file_when_absent() {
        let dir = std::env::temp_dir().join("aether_audit_create_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let path = dir.join("aether-audit.log");
        let g = Gate::new(path.clone());

        g.audit("clipboard_get", Level::L1, "", "allowed").expect("首次写入应成功");
        assert!(path.exists(), "审计文件应被创建");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("clipboard_get"), "实得 {content:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// M-2：审计日志与它的目录必须是属主独占（0600 / 0700）。
    ///
    /// 只在 Unix 上可测（Windows 没有 POSIX 权限位），因此这条在开发机上是
    /// "编译期存在、运行期不执行" —— 构建机/目标机上才会真正跑。
    #[cfg(unix)]
    #[test]
    fn audit_file_and_dir_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join("aether_audit_perm_test");
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("aether-audit.log");
        let g = Gate::new(path.clone());
        g.audit("read_file", Level::L0, "{}", "allowed").expect("审计应成功");

        let file_mode = std::fs::metadata(&path).expect("文件应存在").permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "审计文件应为 0600，实得 {file_mode:o}");
        let dir_mode = std::fs::metadata(&dir).expect("目录应存在").permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "审计目录应为 0700，实得 {dir_mode:o}");

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// H-4 回归（审计 #17）：aetherd 侧用 `symlink_metadata` **预检**符号链接
    /// （而不是跟随链接后 chmod —— 那会变成"root 改任意文件权限"的原语）。
    ///
    /// 同样用源码扫描：断言"预检"这个动作还在。去掉它会让这条变红。
    #[test]
    fn symlink_precheck_is_still_in_place() {
        let src = include_str!("perm.rs");
        assert!(
            src.contains("symlink_metadata"),
            "必须用 symlink_metadata 预检（is_symlink 判定不跟随链接）"
        );
        assert!(
            src.contains("file_type().is_symlink()"),
            "必须有明确的 is_symlink 判定，而不是只看 metadata"
        );
    }

    /// §5.3：策略**真的**影响判定（不是"存了不用"）。
    #[test]
    fn policy_actually_changes_the_verdict() {
        let g = Gate::for_test();
        let args = args();
        // 默认：按等级（L0 放行、L2 需确认）
        assert_eq!(g.judge("read_file", Level::L0, &args, false), Verdict::Allowed);
        assert_eq!(g.judge("read_file", Level::L2, &args, false), Verdict::NeedsConfirmation);
        // 设成「禁止」：**连 L0 也拒绝**，且理由里要提到策略
        {
            let mut p = g.policy.lock().unwrap();
            p.set("read_file", crate::policy::ToolPolicy::Deny);
        }
        match g.judge("read_file", Level::L0, &args, false) {
            // §3.5：断言**码**（`policy_deny`），措辞由显示层决定
            Verdict::Denied(why) => assert_eq!(why, "policy_deny", "理由应是策略禁止的码"),
            other => panic!("禁止策略应给出 Denied，实得 {other:?}"),
        }
        // **已确认也拒绝**：禁止优先于一切
        assert!(matches!(
            g.judge("read_file", Level::L0, &args, true),
            Verdict::Denied(_)
        ));
        // 设成「每次询问」：连 L0 都要确认
        {
            let mut p = g.policy.lock().unwrap();
            p.set("read_file", crate::policy::ToolPolicy::Ask);
        }
        assert_eq!(g.judge("read_file", Level::L0, &args, false), Verdict::NeedsConfirmation);
        assert_eq!(g.judge("read_file", Level::L0, &args, true), Verdict::Allowed);
        // 设成「允许」：L2 也自动放行（用户显式放宽），但 **L3 仍要确认**
        {
            let mut p = g.policy.lock().unwrap();
            p.set("install_disk", crate::policy::ToolPolicy::Allow);
        }
        assert_eq!(g.judge("install_disk", Level::L2, &args, false), Verdict::Allowed);
        assert_eq!(
            g.judge("install_disk", Level::L3, &args, false),
            Verdict::NeedsConfirmation,
            "L3 永远不能免确认（审计结论）"
        );
    }

    /// 策略**只影响那一个工具**（设了 A 不该动 B）。
    #[test]
    fn policy_does_not_leak_to_other_tools() {
        let g = Gate::for_test();
        let args = args();
        {
            let mut p = g.policy.lock().unwrap();
            p.set("read_file", crate::policy::ToolPolicy::Deny);
        }
        assert!(matches!(g.judge("read_file", Level::L0, &args, false), Verdict::Denied(_)));
        assert_eq!(g.judge("clipboard_read", Level::L0, &args, false), Verdict::Allowed);
    }

    /// 快照与设置走同一条路（界面读到的就是判定用的那份）。
    #[test]
    fn policy_snapshot_reflects_changes() {
        let g = Gate::for_test();
        assert_eq!(g.policy_snapshot().customized(), 0);
        {
            let mut p = g.policy.lock().unwrap();
            p.set("x", crate::policy::ToolPolicy::Allow);
        }
        assert_eq!(g.policy_snapshot().customized(), 1);
        assert_eq!(
            g.policy_snapshot().get("x"),
            crate::policy::ToolPolicy::Allow
        );
    }

    /// §5.3：`set_tool_policy` 要**真的写盘**，且写出来的能被读回。
    ///
    /// "改完显示已保存、其实没写下去"是最难查的一类问题（重启后设置没了，
    /// 用户只能怀疑自己），所以这条测试落在**文件**上而不是内存上。
    #[test]
    fn set_tool_policy_persists_to_disk() {
        let dir = std::env::temp_dir().join(format!(
            "aether-gate-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("policy.json");
        let g = Gate::for_test();
        g.set_tool_policy("system_power", crate::policy::ToolPolicy::Deny, &path)
            .expect("写盘应成功");
        let (back, warn) = crate::policy::Policy::load(&path);
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(back.get("system_power"), crate::policy::ToolPolicy::Deny);
        // 内存里的那份也变了（下次判定立刻生效，不必重启）
        assert_eq!(g.policy_snapshot().get("system_power"), crate::policy::ToolPolicy::Deny);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
