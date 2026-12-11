//! 文件管理器的「复制 / 剪切 / 粘贴」（A5，2026-12-05）。
//!
//! **粘贴不在这里执行**：与删除同一条规矩 —— 所有文件系统写操作走 aetherd 的
//! 闸门（`file_copy` / `file_rename` 都是 L2，需要用户点一次确认）与审计。
//! 本地直接 `fs::copy` 会绕开这两样，正是权限模型里最不能接受的那种绕行。
//!
//! 所以本模块只做两件事：维护"登记"（哪些项、复制还是剪切），以及把请求
//! 组装成**一次**工具调用（多选时走 `pairs`，N 项 = 一张确认卡）。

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
            // **按选择集登记，不是按光标**：多选之后 Ctrl+C 圈了 5 个却只复制
            // 光标那一个，是最难发现的一类错（选中态画得清清楚楚，动作却只对
            // 一个生效）。
            let items: Vec<draw::FileClipItem> = desktop
                .sel
                .indices(desktop.entries.len())
                .into_iter()
                .filter_map(|i| desktop.entries.get(i))
                .map(|e| draw::FileClipItem {
                    path: draw::join_path(&desktop.cwd, &e.name),
                    name: e.name.clone(),
                })
                .collect();
            let first = items.first()?.clone();
            let cut = c == 'x';
            let n = items.len();
            desktop.file_clip = Some(draw::FileClip { items, cut });
            Some(if n == 1 {
                if cut {
                    toast_msg_1(
                        "已剪切「{}」（Ctrl+V 粘贴）",
                        "Cut \"{}\" (Ctrl+V to paste)",
                        first.name,
                    )
                } else {
                    toast_msg_1(
                        "已复制「{}」（Ctrl+V 粘贴）",
                        "Copied \"{}\" (Ctrl+V to paste)",
                        first.name,
                    )
                }
            } else if cut {
                toast_msg_1(
                    "已剪切 {} 项（Ctrl+V 粘贴）",
                    "Cut {} items (Ctrl+V to paste)",
                    n,
                )
            } else {
                toast_msg_1(
                    "已复制 {} 项（Ctrl+V 粘贴）",
                    "Copied {} items (Ctrl+V to paste)",
                    n,
                )
            })
        }
        'v' => {
            // 没有登记、或"剪切到原地"时都要**说一句**：静默无反应会让人
            // 以为快捷键坏了（Ctrl+V 在文件管理器里本可以有别的含义）。
            let Some(clip) = desktop.file_clip.clone() else {
                return Some(ToastMsg::new("没有可粘贴的文件", "Nothing to paste"));
            };
            let plan = paste_plan(&desktop.cwd, &clip.items, clip.cut);
            if plan.is_empty() {
                return Some(if clip.items.len() == 1 {
                    toast_msg_1(
                        "「{}」已经在这个目录里了",
                        "\"{}\" is already in this folder",
                        clip.items[0].name.clone(),
                    )
                } else {
                    toast_msg_1(
                        "这 {} 项都已经在这个目录里了",
                        "All {} items are already in this folder",
                        clip.items.len(),
                    )
                });
            }
            let tool = if clip.cut { "file_rename" } else { "file_copy" };
            let args = paste_args(&plan);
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
            let n = plan.len();
            Some(if n == 1 {
                let name = clip.items[0].name.clone();
                if clip.cut {
                    toast_msg_1("请求移动「{}」…", "Requesting move of \"{}\"…", name)
                } else {
                    toast_msg_1("请求复制「{}」…", "Requesting copy of \"{}\"…", name)
                }
            } else if clip.cut {
                toast_msg_1("请求移动 {} 项…", "Requesting move of {} items…", n)
            } else {
                toast_msg_1("请求复制 {} 项…", "Requesting copy of {} items…", n)
            })
        }
        _ => None,
    }
}

/// 粘贴成一组 `(from, to)`。**被跳过的项直接不进清单**。
///
/// 两条规则，都是"不这么做用户会困惑"的类型：
/// - **剪切到原目录**：这一项什么都不做（同目录移动是空操作，发出去只会得到
///   一条看起来像出错的"目标已存在"）。一项都不剩时界面给一句提示。
/// - **复制到原目录**：自动改名成 `名字 (副本).ext`、`名字 (副本 2).ext`…
///   这是 macOS/Finder 的行为。若直接拒绝，用户想"留一份副本"就做不到。
///
/// 逐项判定而不是整批判定：多选里可能一半来自当前目录、一半来自别处，
/// 整批判定会把能做的也一起挡掉。
fn paste_plan(cwd: &str, items: &[draw::FileClipItem], cut: bool) -> Vec<(String, String)> {
    items
        .iter()
        .filter_map(|it| paste_target(cwd, &it.path, &it.name, cut).map(|to| (it.path.clone(), to)))
        .collect()
}

/// 把清单装成工具参数：1 组用 `from`/`to`，多组用 `pairs`。
///
/// 1 组也走 `pairs` 会让老调用路径与审计里的字段名漂移（`from`/`to` 是既有
/// 约定），所以这里按长度分支，而不是"一律 pairs"。
fn paste_args(plan: &[(String, String)]) -> serde_json::Value {
    if plan.len() == 1 {
        serde_json::json!({ "from": plan[0].0, "to": plan[0].1 })
    } else {
        let pairs: Vec<serde_json::Value> = plan
            .iter()
            .map(|(f, t)| serde_json::json!({ "from": f, "to": t }))
            .collect();
        serde_json::json!({ "pairs": pairs })
    }
}

/// 算出**一项**粘贴的完整目标路径。
fn paste_target(cwd: &str, path: &str, name: &str, cut: bool) -> Option<String> {
    let plain = draw::join_path(cwd, name);
    // 源所在目录：`path` 去掉末尾文件名
    let src_dir = path
        .rsplit_once(['/', '\\'])
        .map(|(d, _)| d.to_string())
        .unwrap_or_default();
    if same_dir(&src_dir, cwd) {
        if cut {
            return None; // 移到原地 = 无操作
        }
        // 复制到原地：找第一个没被占用的「(副本 N)」名
        for n in 1..=999 {
            let cand = copy_name(name, n);
            let full = draw::join_path(cwd, &cand);
            if !std::path::Path::new(&full).exists() {
                return Some(full);
            }
        }
        return Some(draw::join_path(cwd, &copy_name(name, 1)));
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

    fn item(name: &str, dir: &str) -> draw::FileClipItem {
        draw::FileClipItem {
            path: format!("{dir}/{name}"),
            name: name.to_string(),
        }
    }

    #[test]
    fn copy_into_another_dir_keeps_the_name() {
        assert_eq!(
            paste_target("/home/u/b", "/home/u/a/a.txt", "a.txt", false).unwrap(),
            "/home/u/b/a.txt"
        );
    }

    #[test]
    fn cut_into_the_same_dir_is_a_no_op() {
        assert!(
            paste_target("/home/u/a", "/home/u/a/a.txt", "a.txt", true).is_none(),
            "移到原地应返回 None"
        );
        // 结尾斜杠不能让它误判成"不同目录"
        assert!(paste_target("/home/u/a/", "/home/u/a/a.txt", "a.txt", true).is_none());
    }

    #[test]
    fn copy_into_the_same_dir_gets_a_copy_suffix() {
        let out = paste_target("/home/u/a", "/home/u/a/report.pdf", "report.pdf", false)
            .expect("同目录复制应给出新名");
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

    /// 多选里一半来自当前目录、一半来自别处：能做的照做，不能做的跳过 ——
    /// 整批一起挡掉会让"从别处搬两个、顺手把本地两个留一份副本"做不到。
    #[test]
    fn paste_plan_judges_each_item_separately() {
        let items = vec![item("a.txt", "/home/u/a"), item("b.txt", "/home/u/other")];
        // 剪切：来自当前目录的那项是空操作，只剩别处那项
        let cut = paste_plan("/home/u/a", &items, true);
        assert_eq!(cut.len(), 1, "只该剩下别处那一项：{cut:?}");
        assert_eq!(cut[0].1, "/home/u/a/b.txt");
        // 复制：两项都能做，本地那项拿到「副本」名
        let copy = paste_plan("/home/u/a", &items, false);
        assert_eq!(copy.len(), 2);
        assert!(copy[0].1.contains("副本") || copy[0].1.contains("copy"), "实得: {copy:?}");
    }

    /// 全部落在原地时清单为空 —— 界面据此说"已经在这个目录里了"，
    /// 而不是发一个注定失败请求。
    #[test]
    fn paste_plan_is_empty_when_everything_is_local() {
        let items = vec![item("a.txt", "/home/u/a"), item("b.txt", "/home/u/a")];
        assert!(paste_plan("/home/u/a", &items, true).is_empty());
    }

    /// 1 组走 `from`/`to`，多组走 `pairs` —— 一次确认 = 一次操作。
    #[test]
    fn paste_args_pick_the_batch_form_only_when_needed() {
        let one = paste_args(&[("/a/x".into(), "/b/x".into())]);
        assert_eq!(one["from"], "/a/x");
        assert!(one.get("pairs").is_none(), "单组不该带 pairs：{one}");

        let two = paste_args(&[
            ("/a/x".into(), "/b/x".into()),
            ("/a/y".into(), "/b/y".into()),
        ]);
        assert_eq!(two["pairs"].as_array().unwrap().len(), 2);
        assert!(two.get("from").is_none(), "多组不该带 from：{two}");
    }
}
