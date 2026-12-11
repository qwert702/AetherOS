//! 剪贴板：本地复制/粘贴，以及与 aetherd 的跨进程同步。
//!
//! 从 `app_main.rs` 拆出（2026-12-02），**行为不变**：函数体逐字未改，
//! 只是换了所在模块。拆分依据是这一块与窗口/事件状态几乎没有耦合，
//! 只依赖 `Desktop` 的三个字段（`active` / `wins` / `clipboard`）。

use super::*;

/// 把本地剪贴板同步给 aetherd（2.2 跨进程剪贴板的落地点）。
///
/// 尽力而为：连不上/超时都**静默放弃** —— 剪贴板同步失败不该打扰用户，
/// 更不该在交互线程里等网络。AI 的 `clipboard_read` 工具读的就是这份状态。
pub(crate) fn sync_clipboard_to_daemon(text: String) {
    std::thread::spawn(move || {
        let run = || -> anyhow::Result<()> {
            let mut stream = IpcStream::connect(Duration::from_secs(2))?;
            stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
            let mut reader = BufReader::new(stream.try_clone()?);
            // 剪贴板 IPC 要求已注册 UI 通道（第四轮审查 P1-1）：不注册会被 403。
            //
            // 顺带消掉了"端口劫持"（P2-3）：注册需要 ui.key，冒充 aetherd 的本机进程
            // 拿不到密钥，所以即便抢到 7311 也无法让这条推送成功 —— 服务端那侧会
            // 因密钥不匹配而拒绝。此前这里是"连上就发"，对端身份完全不校验。
            register_ui(&mut stream, &mut reader)?;
            stream.write_all(aether_ipc::encode(&Request::ClipboardSet { text }).as_bytes())?;
            // 读掉一条响应（内容用不上，但必须消费掉才符合"一问一答"的协议）
            read_line_capped(&mut reader, MAX_IPC_LINE)?;
            Ok(())
        };
        let _ = run();
    });
}

/// 复制到剪贴板。目标是终端就复制可见内容，是文件管理器就复制选中项路径。
/// 返回 toast 文案。
pub(crate) fn clipboard_copy(desktop: &mut Desktop) -> Option<ToastMsg> {
    // 终端优先：它的"内容"就是屏幕
    if let Some(t) = desktop.wins.get(desktop.active).and_then(|w| w.term.as_ref()) {
        // 有拖选复制选区，没有则退化为整屏（两条路都不让 Ctrl+Shift+C 落空）
        let text = t.selection_text();
        let trimmed = text.trim_end().to_string();
        let lines = trimmed.lines().count();
        let explicit = t.sel.is_some();
        // 两种语言的"复制了什么"要各写一份 —— 不能把中文的「选区」拼进英文句子
        let (what_zh, what_en) = if explicit { ("选区", "selection") } else { ("终端内容", "terminal contents") };
        desktop.clipboard = trimmed;
        // 只有**显式拖选**的内容才同步给 aetherd。
        //
        // 为什么：无选区时复制的是**整屏**，而终端里出现 `cat /etc/shadow` 的输出、
        // 密码提示、环境变量打印都不罕见。用户随手按一下 Ctrl+Shift+C 不该等于
        // "授权 AI 读取这一屏"（第四轮审查 P3-2）。
        // 本地粘贴不受影响 —— 用户仍能从 desktop.clipboard 粘贴整屏内容。
        if explicit {
            sync_clipboard_to_daemon(desktop.clipboard.clone());
        }
        return Some(ToastMsg::new(
            format!("已复制{what_zh}（{lines} 行）"),
            format!("Copied {what_en} ({lines} lines)"),
        ));
    }
    // 文件管理器：复制选中项的完整路径（比复制文件名有用得多）
    if let Some(i) = desktop.sel.cursor() {
        if let Some(e) = desktop.entries.get(i) {
            desktop.clipboard = draw::join_path(&desktop.cwd, &e.name);
            sync_clipboard_to_daemon(desktop.clipboard.clone());
            return Some(ToastMsg::new(
                format!("已复制路径「{}」", e.name),
                format!("Copied path \"{}\"", e.name),
            ));
        }
    }
    None
}

/// 粘贴。目标是终端就直接送进 PTY（返回 None 表示已消费）；
/// 否则把文本交回调用方插入输入框。
///
/// 返回的是**剪贴板文本本身**（不是提示文案）—— 类型上必须与
/// `clipboard_copy` 的 `Option<ToastMsg>` 区分开，否则这里会被误当成"已双语"。
pub(crate) fn clipboard_paste(desktop: &mut Desktop) -> Option<String> {
    if desktop.clipboard.is_empty() {
        return None;
    }
    let text = desktop.clipboard.clone();
    if let Some(t) = desktop.wins.get_mut(desktop.active).and_then(|w| w.term.as_mut()) {
        // 应用声明了括号粘贴（DECSET 2004）就用它：多行文本进编辑缓冲，
        // 不会被逐行执行。没声明则退回老行为（见 term::paste_bytes 的说明）。
        // 2026-10-02 审计 M-13：两种模式都会先剥掉控制字符。
        let bracketed = t.bracketed_paste();
        t.write(&term::paste_bytes(&text, bracketed));
        return None;
    }
    Some(text)
}
