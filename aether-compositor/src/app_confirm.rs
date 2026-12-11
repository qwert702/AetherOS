//! L2+ 确认弹窗与待批请求（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// L2+ 操作待用户确认（aetherd 签发的一次性令牌）。
/// 部分字段只在 fbdev 路径（Linux）被读取，Windows 预览构建下允许未使用。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct ConfirmRequest {
    pub(crate) tool: String,
    pub(crate) level: u8,
    /// 参数（已转成展示用的键值对）
    pub(crate) arguments: Vec<(String, String)>,
    /// 原始参数：重发时必须逐字不变（令牌绑定参数）
    pub(crate) raw_arguments: serde_json::Value,
    pub(crate) consequence: String,
    /// L3 需原样输入的目标；None = 只需点确认
    pub(crate) echo_required: Option<String>,
    /// 一次性确认令牌
    pub(crate) token: String,
    /// 发起方：决定执行结果回填给谁
    pub(crate) origin: ConfirmOrigin,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum ConfirmOrigin {
    /// AI 对话触发（结果进气泡）
    Ai,
    /// 安装向导触发（结果回填向导）
    Installer,
    /// 控制中心的电源入口触发（结果只进 toast —— 没有对话气泡可挂）
    Power,
    /// 「应用商店」点「安装」触发（结果进 toast，并刷新该行的状态）
    Store,
    /// 文件管理器的复制/剪切/粘贴触发（A5）：结果进 toast，
    /// 成功时**重新读一遍当前目录**（文件真的在不在，以磁盘为准）
    Files,
}

/// 控制中心交回给主循环的**意图**。
///
/// 为什么不让 `control_center_click` 直接执行：那个函数是纯逻辑、被单测覆盖
/// （Windows 上也会跑），而"关机"要发 IPC、"注销"要退出进程 —— 两件事都不该
/// 在单测里发生。所以它只**判定**，由主循环执行（与设置中心的动作类命中同一套规矩：
/// `settings.rs::apply_hit` 对 `RestartService` 也是只占位不执行）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum UiIntent {
    /// 关机 / 重启（经 system_power 工具 → 确认卡片 → aetherd → PID 1）
    Power(aether_ipc::PowerAction),
    /// 注销：重启合成器（由 aether-init 按 compositor.json 的 restart:true 拉起）
    Logout,
    /// 设定音量（0..=100）：由点击音量轨道的位置算出（批次 K-2）
    SetVolume(u8),
    /// 新增一个虚拟桌面（§5.4）。与电源同理：**判定与执行分开** ——
    /// `control_center_click` 是纯逻辑（单测覆盖、Windows 上也跑），
    /// 而增删要碰事件循环里的 `spaces` 与窗口数组。
    AddSpace,
    /// 移除当前虚拟桌面（§5.4）。里面有窗口时会被拒绝（并把原因告诉用户）。
    RemoveSpace,
}

impl ConfirmRequest {
    /// 从 IPC 响应构造（参数值统一转成字符串展示）
    pub(crate) fn from_ipc(tool: String, level: u8, arguments: serde_json::Value, consequence: String, echo_required: Option<String>, token: String, origin: ConfirmOrigin) -> Self {
        let pairs = match &arguments {
            serde_json::Value::Object(map) => map
                .iter()
                .map(|(k, v)| {
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    (k.clone(), s)
                })
                .collect(),
            other => vec![("value".to_string(), other.to_string())],
        };
        Self { tool, level, arguments: pairs, raw_arguments: arguments, consequence, echo_required, token, origin }
    }

    /// L3 回显是否匹配（L2 恒为 true）。
    pub(crate) fn echo_ok_input(&self, echo: &str) -> bool {
        match &self.echo_required {
            Some(target) => echo.trim() == target,
            None => true,
        }
    }
}

/// 用户点"允许一次"：带一次性令牌重发工具调用。
/// 令牌由服务端签发并绑定 (tool, 参数)，服务端校验通过才真正执行——UI 这一步
/// 只是把"用户看过并同意"转达给闸门，而不是绕过闸门。
pub(crate) fn dispatch_approved(req: ConfirmRequest, tx: &mpsc::Sender<AiEvent>) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        let origin = req.origin;
        if let Err(e) = send_tool_call(req.tool.clone(), req.raw_arguments.clone(), Some(req.token.clone()), origin, &tx) {
            let _ = tx.send(AiEvent::ToolDone { ok: false, output: e.to_string(), origin });
        }
    });
}

/// 请求删除文件管理器里选中的项（4.1）。
///
/// **只发起，不执行**：服务端把 `file_delete` 判为 L2 → 回 `NeedsConfirmation`
/// 并附一次性令牌 → 主循环弹确认卡片 → 用户点「允许一次」才真的删。
/// 所以这个函数做的事只有"把请求发出去"。
///
/// 不复用 `apply_nav`：那里拿不到 `ai_tx`，而删除必须走 IPC（不能本地直接删 ——
/// 那会绕开闸门与审计）。
pub(crate) fn request_delete(desktop: &Desktop, tx: &mpsc::Sender<AiEvent>) -> Option<ToastMsg> {
    // 只有真正的文件管理器窗口能发删除：终端/设置/预览里的 Delete 属于它们自己。
    // 不校验的话，用户在别处按下 Delete 会拿文件管理器里残留的选中项发删除请求。
    let win = desktop.wins.get(desktop.active)?;
    if win.kind != draw::WinKind::Files
        || is_minimized(win)
        || !matches!(&win.app, Some(draw::AppId::Builtin(0)))
    {
        return None;
    }
    // §5.12 多选：一次选中的**全部**走同一次调用 —— 一项一张确认卡的话，
    // 用户要连点 N 次，"看过并同意"就退化成肌肉记忆，那比不多选更危险。
    // 服务端 `file_delete` 因此支持 `paths`（上限 64，超过整批拒绝而不是静默截断）。
    let idxs = desktop.sel.indices(desktop.entries.len());
    let names: Vec<String> = idxs
        .iter()
        .filter_map(|i| desktop.entries.get(*i).map(|e| e.name.clone()))
        .collect();
    let (args, n) = delete_args(&desktop.cwd, &names)?;
    let first = names.first().cloned().unwrap_or_default();
    let tx = tx.clone();
    std::thread::spawn(move || {
        if let Err(err) = send_tool_call("file_delete".into(), args, None, ConfirmOrigin::Ai, &tx) {
            let _ = tx.send(AiEvent::ToolDone {
                ok: false,
                output: err.to_string(),
                origin: ConfirmOrigin::Ai,
            });
        }
    });
    Some(if n == 1 {
        ToastMsg::new(
            format!("请求删除「{first}」…"),
            format!("Requesting deletion of \"{first}\"…"),
        )
    } else {
        ToastMsg::new(
            format!("请求删除 {n} 项…"),
            format!("Requesting deletion of {n} items…"),
        )
    })
}

/// 把"要删哪些"装配成工具参数：一项走 `path`，多项走 `paths`。
///
/// 抽成纯函数是为了**能测**：这里决定了"用户圈了 5 个，服务端收到几个"。
/// 顺序按选择集的升序（界面上的阅读顺序），回执里列出来的也就是这个顺序。
pub(crate) fn delete_args(cwd: &str, names: &[String]) -> Option<(serde_json::Value, usize)> {
    let paths: Vec<String> = names
        .iter()
        .filter(|n| !n.is_empty())
        .map(|n| draw::join_path(cwd, n))
        .collect();
    match paths.as_slice() {
        [] => None,
        [one] => Some((serde_json::json!({ "path": one }), 1)),
        many => Some((serde_json::json!({ "paths": many }), many.len())),
    }
}

/// AI 事件（后台线程 → 渲染主循环）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// §2.3：口令表单不合规的**文案**（措辞按界面语言渲染，码来自 `settings`）。
pub(crate) fn form_problem_text(lang: crate::i18n::Lang, p: crate::settings::FormProblem) -> String {
    use crate::i18n::Lang;
    use crate::settings::FormProblem as F;
    match (p, lang) {
        (F::OldEmpty, Lang::En) => "enter your current password".to_string(),
        (F::OldEmpty, Lang::Zh) => "请先填旧口令".to_string(),
        (F::NewEmpty, Lang::En) => "enter a new password".to_string(),
        (F::NewEmpty, Lang::Zh) => "请填新口令".to_string(),
        (F::Mismatch, Lang::En) => "the two new passwords do not match".to_string(),
        (F::Mismatch, Lang::Zh) => "两次输入的新口令不一致".to_string(),
        (F::SameAsOld, Lang::En) => "the new password is the same as the old one".to_string(),
        (F::SameAsOld, Lang::Zh) => "新口令与旧口令相同（等于没改）".to_string(),
        (F::Policy(p), Lang::En) => format!("password rejected: {}", p.code()),
        (F::Policy(p), Lang::Zh) => format!("口令不合规：{}", p.code()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_args_uses_path_for_one_and_paths_for_many() {
        let one = delete_args("/home/u", &["a.txt".to_string()]).unwrap();
        assert_eq!(one.1, 1);
        assert_eq!(one.0["path"], "/home/u/a.txt");
        assert!(one.0.get("paths").is_none(), "单项不该给 paths");

        let many = delete_args(
            "/home/u",
            &["a.txt".to_string(), "b".to_string(), "c.png".to_string()],
        )
        .unwrap();
        assert_eq!(many.1, 3);
        let list = many.0["paths"].as_array().unwrap();
        assert_eq!(list.len(), 3);
        // 顺序 = 选择集的升序 = 界面上的阅读顺序（回执按这个顺序列）
        assert_eq!(list[0], "/home/u/a.txt");
        assert_eq!(list[2], "/home/u/c.png");
        assert!(many.0.get("path").is_none(), "多项不该只给一个 path");
    }

    #[test]
    fn delete_args_rejects_empty_input() {
        assert!(delete_args("/home/u", &[]).is_none());
        assert!(delete_args("/home/u", &[String::new()]).is_none(), "空名字不能变成「删当前目录」");
    }
}
