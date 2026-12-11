//! 文件管理器的「复制 / 剪切 / 粘贴」（A5，2026-12-05）。
//!
//! **粘贴不在这里执行**：与删除同一条规矩 —— 所有文件系统写操作走 aetherd 的
//! 闸门（`file_copy` / `file_rename` 都是 L2，需要用户点一次确认）与审计。
//! 本地直接 `fs::copy` 会绕开这两样，正是权限模型里最不能接受的那种绕行。
//!
//! 所以本模块只做两件事：维护"登记"（哪一项、复制还是剪切），以及把请求
//! 组装成一次工具调用。

// 唯一的调用点在 `run_fbdev`（`#[cfg(target_os = "linux")]`），Windows 构建
// 看不到它 → 非 Linux 上这几个函数"未使用"是正常的，不是死代码。
// 与 `app_confirm::ConfirmRequest` 同一处理方式（否则 clippy -D warnings 直接红）。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::*;

/// Ctrl+C / Ctrl+X / Ctrl+V。
///
/// 返回 `None` = 这三个键不归文件管理器（调用方继续按原来的路处理，例如
/// 终端里的 Ctrl+C 是中断、指令条里的 Ctrl+V 是粘贴文本）。这一点很重要：
/// 无脑拦下 Ctrl+V 会让终端和输入框都粘不进东西。
pub(crate) fn file_clip_key(
    desktop: &mut Desktop,
    c: char,
    shift: bool,
    tx: &mpsc::Sender<AiEvent>,
) -> Option<ToastMsg> {
    if shift {
        return None;
    }
    // 只在"活动窗口确实是文件管理器"时接管。最小化的窗口不算 ——
    // 否则用户在一个看不见的窗口上按 Ctrl+V，文件悄悄变了。
    let win = desktop.wins.get(desktop.active)?;
    if win.kind != draw::WinKind::Files || is_minimized(win) {
        return None;
    }
    match c {
        'c' | 'x' => {
            let i = desktop.sel.cursor()?;
            let e = desktop.entries.get(i)?.clone();
            let cut = c == 'x';
            let path = draw::join_path(&desktop.cwd, &e.name);
            desktop.file_clip = Some(draw::FileClip {
                path,
                name: e.name.clone(),
                cut,
            });
            Some(if cut {
                toast_msg_1(
                    "已剪切「{}」（Ctrl+V 粘贴）",
                    "Cut \"{}\" (Ctrl+V to paste)",
                    e.name,
                )
            } else {
                toast_msg_1(
                    "已复制「{}」（Ctrl+V 粘贴）",
                    "Copied \"{}\" (Ctrl+V to paste)",
                    e.name,
                )
            })
        }
        'v' => {
            // 没有登记、或"剪切到原地"时都要**说一句**：静默无反应会让人
            // 以为快捷键坏了（Ctrl+V 在文件管理器里本可以有别的含义）。
            let Some(clip) = desktop.file_clip.clone() else {
                return Some(ToastMsg::new("没有可粘贴的文件", "Nothing to paste"));
            };
            let Some(dst) = paste_target(&desktop.cwd, &clip) else {
                return Some(toast_msg_1(
                    "「{}」已经在这个目录里了",
                    "\"{}\" is already in this folder",
                    clip.name,
                ));
            };
            let from = clip.path.clone();
            let to = dst.clone();
            let tool = if clip.cut { "file_rename" } else { "file_copy" };
            let args = serde_json::json!({ "from": from, "to": to });
            let tool_name = tool.to_string();
            let tx = tx.clone();
            // 与删除一致：先发起，确认卡片由主循环弹；结果回 `ToolDone{Files}`
            std::thread::spawn(move || {
                if let Err(e) =
                    send_tool_call(tool_name, args, None, ConfirmOrigin::Files, &tx)
                {
                    let _ = tx.send(AiEvent::ToolDone {
                        ok: false,
                        output: e.to_string(),
                        origin: ConfirmOrigin::Files,
                    });
                }
            });
            Some(if clip.cut {
                toast_msg_1("请求移动「{}」…", "Requesting move of \"{}\"…", clip.name)
            } else {
                toast_msg_1("请求复制「{}」…", "Requesting copy of \"{}\"…", clip.name)
            })
        }
        _ => None,
    }
}

/// 算出粘贴的完整目标路径。
///
/// 两条规则，都是"不这么做用户会困惑"的类型：
/// - **剪切到原目录**：什么都不做（返回 `None`，界面给一句提示）。发出去
///   也只会得到"目标已存在"，但那是一条看起来像出错的回执。
/// - **复制到原目录**：自动改名成 `名字 (副本).ext`、`名字 (副本 2).ext`…
///   这是 macOS/Finder 的行为。若直接拒绝，用户想"留一份副本"就做不到。
fn paste_target(cwd: &str, clip: &draw::FileClip) -> Option<String> {
    let plain = draw::join_path(cwd, &clip.name);
    // 源所在目录：`path` 去掉末尾文件名
    let src_dir = clip
        .path
        .rsplit_once(['/', '\\'])
        .map(|(d, _)| d.to_string())
        .unwrap_or_default();
    if same_dir(&src_dir, cwd) {
        if clip.cut {
            return None; // 移到原地 = 无操作
        }
        // 复制到原地：找第一个没被占用的「(副本 N)」名
        for n in 1..=999 {
            let cand = if n == 1 {
                copy_name(&clip.name, 1)
            } else {
                copy_name(&clip.name, n)
            };
            let full = draw::join_path(cwd, &cand);
            if !std::path::Path::new(&full).exists() {
                return Some(full);
            }
        }
        return Some(draw::join_path(cwd, &copy_name(&clip.name, 1)));
    }
    Some(plain)
}

/// 两个目录是否是同一个（容忍结尾斜杠与反斜杠差异）。
fn same_dir(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.trim_end_matches(['/', '\\'])
            .replace('\\', "/")
    };
    norm(a) == norm(b)
}

/// `report.pdf` + 2 → `report (副本 2).pdf`；没有扩展名就不加后缀段。
///
/// 扩展名的判定用"最后一个点之后没有分隔符且不超过 8 个字符" —— 与
/// `Path::extension` 的直觉一致，但不用构造 `Path`（本函数是纯字符串，
/// 好测且跨平台）。
fn copy_name(name: &str, n: usize) -> String {
    let tag = if n <= 1 {
        if crate::i18n::is_en() {
            " copy".to_string()
        } else {
            " (副本)".to_string()
        }
    } else if crate::i18n::is_en() {
        format!(" copy {n}")
    } else {
        format!(" (副本 {n})")
    };
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8
            && !ext.contains(['/', '\\']) =>
        {
            format!("{stem}{tag}.{ext}")
        }
        _ => format!("{name}{tag}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(name: &str, dir: &str, cut: bool) -> draw::FileClip {
        draw::FileClip {
            path: format!("{dir}/{name}"),
            name: name.to_string(),
            cut,
        }
    }

    #[test]
    fn copy_into_another_dir_keeps_the_name() {
        let c = clip("a.txt", "/home/u/a", false);
        assert_eq!(paste_target("/home/u/b", &c).unwrap(), "/home/u/b/a.txt");
    }

    #[test]
    fn cut_into_the_same_dir_is_a_no_op() {
        let c = clip("a.txt", "/home/u/a", true);
        assert!(paste_target("/home/u/a", &c).is_none(), "移到原地应返回 None");
        // 结尾斜杠不能让它误判成"不同目录"
        assert!(paste_target("/home/u/a/", &c).is_none());
    }

    #[test]
    fn copy_into_the_same_dir_gets_a_copy_suffix() {
        let c = clip("report.pdf", "/home/u/a", false);
        let out = paste_target("/home/u/a", &c).expect("同目录复制应给出新名");
        assert!(out.contains("副本") || out.contains("copy"), "实得: {out}");
        assert!(out.ends_with(".pdf"), "扩展名要保住: {out}");
    }

    #[test]
    fn copy_name_handles_no_extension_and_dotfiles() {
        assert!(copy_name("README", 1).starts_with("README"));
        assert!(!copy_name("README", 1).contains('.'));
        // `.bashrc` 不应被当成"扩展名 bashrc"
        assert!(copy_name(".bashrc", 1).starts_with(".bashrc"));
        assert!(copy_name("a.tar.gz", 2).ends_with(".gz"));
    }

    #[test]
    fn same_dir_normalises_separators() {
        assert!(same_dir("/a/b", "/a/b/"));
        assert!(same_dir("/a/b", "/a/b"));
        assert!(!same_dir("/a/b", "/a/bc"), "前缀相同但不是同一目录");
    }
}
