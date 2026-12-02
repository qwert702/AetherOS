//! Toast 文案助手与审计导出（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 导出审计日志（§5.2）：写到审计日志同目录，返回**确切路径**。
///
/// 与审计日志同目录而不是 `/tmp`：Live ISO 的 `/tmp` 是内存盘，
/// 重启即失，而"导出给别人看"通常要跨越一次重启。
///
/// 非 Linux 目标**如实报错**而不是悄悄写到某个 Windows 路径 ——
/// 预览机上写出来的文件对用户没有任何意义，还可能在他机器上留下垃圾。
#[cfg(target_os = "linux")]
pub(crate) fn export_audit() -> Result<String, String> {
    let now = crate::text::now_utc_secs().max(0) as u64;
    let info = crate::audit::read(crate::audit::AUDIT_PATH, 200);
    // §3.5：导出也要跟着界面语言 —— 否则会出现「页面英文、导出中文」的错位
    let text = crate::audit::export_text(&info, now, crate::i18n::is_en());
    let dir = std::path::Path::new(crate::audit::AUDIT_PATH)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("/var/log/aether"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建 {}：{e}", dir.display()))?;
    let path = dir.join(format!("audit-export-{now}.txt"));
    std::fs::write(&path, text).map_err(|e| format!("写入失败：{e}"))?;
    Ok(path.display().to_string())
}

#[cfg(not(target_os = "linux"))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn export_audit() -> Result<String, String> {
    Err("导出仅在目标系统上可用（预览机没有审计日志目录）".into())
}

/// 设置一条 toast，**同时记入通知历史**（§3.2）。
///
/// 为什么不直接在 47 个产生点各写两行：那样迟早会有人只改一处（新加的提示不进历史），
/// 而"历史不全"比"没有历史"更糟 —— 用户会以为没发生过。统一走这个函数，
/// 新增提示只要用它就自动进历史。
///
/// `kind` 由调用点给：历史里失败必须与成功**可区分**（标记 + 颜色），
/// 而"这条是不是失败"只有产生点知道，不该在这里猜文本。
pub(crate) fn push_toast(
    toast: &mut Option<(ToastMsg, Instant)>,
    notifs: &mut notifications::Notifications,
    msg: ToastMsg,
    kind: notifications::Kind,
) {
    notifs.push(msg.clone(), kind, crate::text::now_utc_secs());
    *toast = Some((msg, Instant::now()));
}

/// 同 `crate::i18n::tr`，但**带一个占位符**（模板里写 `{}`）。
///
/// **注意：参数是按值收的** —— 传 `String` 字段会把字段移动走。
/// 若后面还要用它（或它来自 `&[T]` 切片），调用点要 `clone()`。
/// （这个坑只在 Linux 目标上编译才会暴露：`format!` 是按引用取参，而本助手不是 —— musl 检查抓到过。）
///
/// 存在的理由：`format!` 的模板必须是**字面量**，所以不能把模板当变量传 ——
/// 只能按语言各写一次。这个助手让两种语言的模板**并排在调用点**上，
/// 改一处不会漏另一处（代价是多一次 String 分配，可忽略）。
pub(crate) fn pick_zh_en_1(zh: &'static str, en: &'static str, arg: impl std::fmt::Display) -> String {
    crate::i18n::pick(crate::i18n::lang(), zh, en).replacen("{}", &arg.to_string(), 1)
}

/// 通知正文的构造助手（FEATURE-GAPS §3.5 遗留项 #43）。
///
/// 存在的理由与上面的 `pick_zh_en*` 一样（两种语言并排写在调用点上），
/// 区别是**返回结构化类型** `ToastMsg`：通知要被记进历史、还可能中途切语言，
/// 所以不能当场渲染成 `String`。
///
/// 为什么不直接把 `push_toast` 的参数写成 `impl Into<String>` 了事：
/// 那样"忘了英文"在编译期仍然看不见 —— 实测 117 个调用点里就有 5 处只有中文。
pub(crate) fn toast_msg(zh: &'static str, en: &'static str) -> ToastMsg {
    ToastMsg::new(zh, en)
}

/// 一个占位符。见 [`toast_msg`]。
pub(crate) fn toast_msg_1(zh: &'static str, en: &'static str, a: impl std::fmt::Display) -> ToastMsg {
    ToastMsg::new_1(zh, en, a)
}

/// 由"按语言生成文案"的函数造一条双语正文（`f` 被调用两次：中、英）。
///
/// 本仓库有一批「`fn xxx_text(lang, …) -> String`」形态的文案函数
/// （`form_problem_text`、`dns_error_text`、`preview_error_text` …），
/// 它们只认一种语言。用它就能把这些函数的产出**一次凑齐两种语言**，
/// 而不必在每个调用点把中文文案抄第二遍。
pub(crate) fn toast_msg_lang(f: impl Fn(crate::i18n::Lang) -> String) -> ToastMsg {
    ToastMsg::new(f(crate::i18n::Lang::Zh), f(crate::i18n::Lang::En))
}
