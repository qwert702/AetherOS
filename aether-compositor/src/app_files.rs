//! 文件导航、Dock 动作与已装应用（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
pub(crate) fn open_app(desktop: &mut Desktop, icon: usize) -> Option<ToastMsg> {
    if icon >= APP_TITLES.len() {
        return Some(toast_msg("未知应用", "Unknown app"));
    }
    // 浏览器（2026-12-06）：Dock 上这一格以前打开的是"标题写着浏览器"的文件管理器。
    // 现在网页窗口是真的（`app_browser`），所以这里只做两件事：已有的抬到最前，
    // 没有的**告诉用户怎么开**（Ctrl+K 里打网址）—— 不再造一个假窗口。
    if icon == crate::app_browser::BROWSER_ICON {
        if let Some(i) = desktop
            .wins
            .iter()
            .position(|w| w.app == Some(draw::AppId::Builtin(icon)))
        {
            restore_if_minimized(desktop, i);
            activate_window(desktop, i);
            return None;
        }
        return Some(toast_msg(
            "在命令面板（Ctrl+K）里输入网址即可打开网页",
            "Type a URL in the command palette (Ctrl+K) to open a page",
        ));
    }
    if desktop.wins.len() >= 8 {
        return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
    }
    let idx = desktop.wins.len();
    // 2026-09-29 P3：**设置有了专门内容**（设置中心），不再复用文件管理器的纸面。
    let kind = match icon {
        1 => draw::WinKind::Terminal,
        3 => draw::WinKind::Music,
        4 => draw::WinKind::Settings,
        _ => draw::WinKind::Files,
    };
    let (win_w, win_h) = if matches!(kind, draw::WinKind::Settings) {
        // 设置中心目标 720×620；但 620 会盖住居中的浮动 AI 指令条 ——
        // AI 条顶端在 `屏高 - BOTTOM_DOCK - AI_BAR_H - INSET_SM`，设置窗口必须
        // 停在它上方并留 8px。760 高屏下因此是 548，800 高屏下是 588。
        // 侧栏不再靠"压扁到 17px"去塞 17 页：分组从 9 段收敛到 5 段，
        // 同样高度下每页反而拿到 24px 左右的行高，最后一页也不会贴底。
        let want_w = draw::theme::size::px(720);
        let want_h = draw::theme::size::px(620);
        let avail_w = (desktop.screen.0 - 80).max(draw::theme::size::px(480));
        let bottom_ui = draw::theme::metric::BOTTOM_DOCK
            + draw::theme::size::px(draw::theme::size::AI_BAR_H)
            + draw::theme::size::px(draw::theme::size::INSET_SM);
        let avail_h = (desktop.screen.1 - 32 - bottom_ui - 8)
            .max(draw::theme::size::px(360));
        (want_w.min(avail_w), want_h.min(avail_h))
    } else {
        (draw::theme::size::px(500), draw::theme::size::px(380))
    };
    let win = Win {
        id: new_win_id(),
        // 设置窗口往上放：720×548/588 若沿用 90px 起点会压到底部 AI 指令条，
        // Apple 的 Spotlight 也是浮在窗口之上，但不该挡住正文第一屏。
        rect: Rect {
            // 设置窗口横向居中：旧版固定 x=200（再按窗口序号叠 40px），1280 屏上
            // 左留 200、右留 360，视觉重心明显偏左；macOS 的系统设置是居中的。
            // 大缩放档下窗口变宽后仍夹在屏内，左右至少留 8px。
            x: if matches!(kind, draw::WinKind::Settings) {
                ((desktop.screen.0 - win_w) / 2).max(8)
            } else {
                (200 + (idx % 4) as i32 * 40)
                    .min((desktop.screen.0 - win_w - 20).max(8))
            },
            y: if matches!(kind, draw::WinKind::Settings) { 32 } else { 90 + (idx % 3) as i32 * 30 },
            w: win_w,
            h: win_h,
        },
        target: None,
        // 标题走 i18n（英文实拍：设置窗口标题栏仍是「设置」，附录 DN）。
        // 注意：APP_TITLES **列表本身不能翻译** —— 3311 行用它反查图标索引（`*t == app`）。
        // 翻译只发生在显示这一步。
        title: text::strings::win_label(APP_TITLES[icon]).to_string(),
        kind,
        app: Some(draw::AppId::Builtin(icon)),
        floating: true,
        restore: None,
        restore_floating: false,
        minimized_rect: None,
        preview: None,
        browser: None,
        // 终端窗口在建立时就开会话（尺寸稍后由每帧维护同步给 PTY）
        term: if kind == draw::WinKind::Terminal {
            Some(term::Terminal::spawn(80, 24, Some(&desktop.cwd)))
        } else {
            None
        },
        wayland: None,
    };
    desktop.wins.push(win);
    desktop.active = desktop.wins.len() - 1;
    None
}

/// 已装应用的根目录。与 `aetherd/src/apps.rs` 同一约定（`AETHER_APPS_DIR` 可覆盖）。
pub(crate) fn apps_root() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("AETHER_APPS_DIR") {
        if !p.is_empty() {
            return std::path::PathBuf::from(p);
        }
    }
    #[cfg(target_os = "linux")]
    {
        std::path::PathBuf::from("/var/apps")
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::env::temp_dir().join("aether-apps")
    }
}

/// 扫描已装应用，供 Dock 显示。返回 `(id, 显示名)`，按 id 排序。
///
/// 为什么合成器自己读、而不问 aetherd：Dock 在**启动第一帧**就要画出来，
/// 不该依赖另一个服务在线（aetherd 挂了也该先看见桌面）。只读 `id`/`name`，
/// 与 `aetherd/src/apps.rs` 的清单是同一份约定，但这里**不做校验** ——
/// 装的时候已经校验过，这里只负责"显示得出来"，读不出的目录跳过就行。
pub(crate) fn load_installed_apps(root: &std::path::Path) -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let reserved = [
        text::strings::WIN_FILES,
        text::strings::WIN_TERM,
        text::strings::WIN_BROWSER,
        text::strings::WIN_MUSIC,
        text::strings::WIN_SETTINGS,
        text::strings::INSTALLER,
    ];
    let mut out = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(txt) = std::fs::read_to_string(dir.join("app.json")) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
            continue;
        };
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or_default();
        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or_default();
        // 这几个名字在 Dock 里有保留含义（内建图标 + 安装向导）：撞名会让图标被读成
        // 别的功能，所以不显示。应用本身照常能在终端里用。
        if id.is_empty() || name.is_empty() || reserved.contains(&name) {
            continue;
        }
        out.push((id.to_string(), name.to_string()));
    }
    out.sort();
    out
}

/// 从 Dock 启动一个已装应用：**开一个终端窗口，让它在里面跑**。
///
/// 为什么是终端窗口而不是独立窗口：这系统上的应用现在都是终端程序 ——
/// 没有 Wayland 客户端支持，别的程序也没法往这块 framebuffer 上画。
/// 所以"启动应用"＝"开个终端把它跑起来"，这也正好复用已经审过的 PTY 通路
/// （而不是新开一条"让合成器 fork 任意程序"的路径 —— 那会是个新的逃逸面）。
/// 读已装应用的 `entry`：直接执行包里的入口，而不是依赖 `/usr/local/bin/<id>`
/// 包装脚本。这样商店在运行时安装完，立刻就能从 Dock 打开，不用重启等 `aetherd link`。
pub(crate) fn installed_app_entry(id: &str) -> Option<String> {
    let root = apps_root();
    let txt = std::fs::read_to_string(root.join(id).join("app.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
    let entry = v.get("entry").and_then(|x| x.as_str())?;
    crate::store::safe_rel_path(entry).map(str::to_string)
}

pub(crate) fn open_installed_app(desktop: &mut Desktop, id: &str, name: &str) -> Option<ToastMsg> {
    if desktop.wins.len() >= 8 {
        return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
    }
    let idx = desktop.wins.len();
    let mut term = term::Terminal::spawn(80, 24, None);
    // 把 `exec <absolute entry>` 写进 PTY：shell 起来后立刻执行。
    // 早写不会丢 —— 行规程会缓冲，shell 读到就读（真实终端也是这个行为）。
    // 老应用仍用 `exec <id>` 走 /usr/local/bin 包装脚本；新商店安装的应用
    // 直接读 app.json 的 entry，避免"装完必须重启"。
    let cmd = if let Some(entry) = installed_app_entry(id) {
        let root = apps_root();
        let bin = root.join(id).join(entry);
        let lib = root.join(id).join("lib");
        // 路径由 valid_id + safe_rel_path 限定，不含引号/空白。
        if lib.is_dir() {
            format!("exec env LD_LIBRARY_PATH='{}' '{}'\r", lib.display(), bin.display())
        } else {
            format!("exec '{}'\r", bin.display())
        }
    } else {
        format!("exec {id}\r")
    };
    term.write(cmd.as_bytes());
    desktop.wins.push(Win {
        id: new_win_id(),
        rect: Rect { x: 200 + (idx % 4) as i32 * 40, y: 90 + (idx % 3) as i32 * 30, w: draw::theme::size::px(500), h: draw::theme::size::px(380) },
        target: None,
        title: name.to_string(),
        kind: draw::WinKind::Terminal,
        app: Some(draw::AppId::Installed(id.to_string())),
        floating: true,
        restore: None,
        restore_floating: false,
        minimized_rect: None,
        preview: None,
        browser: None,
        term: Some(term),
        wayland: None,
    });
    desktop.active = desktop.wins.len() - 1;
    Some(ToastMsg::new(format!("启动应用：{name}"), format!("Launching app: {name}")))
}

/// 每 ~3 秒重扫一次已装应用。
///
/// 为什么不每帧扫：`read_dir` + 几个小文件读，每帧做是浪费（60fps 下就是每秒 60 次）。
/// 为什么不只在启动时扫：装应用最常见的路径是"跟 AI 说一句"，那时合成器已经在跑了，
/// 不重扫就得重启才能看见 —— 那不像一个能用的系统。
pub(crate) fn refresh_apps_throttled(renderer: &mut draw::Renderer, last: &mut Instant) {
    if last.elapsed() < std::time::Duration::from_secs(3) {
        return;
    }
    *last = Instant::now();
    let found = load_installed_apps(&apps_root());
    if found != renderer.installed_apps {
        renderer.installed_apps = found;
    }
}

/// Dock 图标被点击后该做什么。
///
/// 抽成纯函数是为了**能测**：这里的区间算术（内建 5 个 → 已装应用 → 安装向导）
/// 一旦错位，症状是"点了 A 打开 B"或"点安装却启动了个应用"，而且只有真的点过才发现。
/// 单测能挡住它，也省得每次都靠 QEMU 里挪光标去撞。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DockAction<'a> {
    /// 内建应用（文件/终端/浏览器/音乐/设置），索引进 `APP_TITLES`
    Builtin(usize),
    /// 已装应用：`(id, 显示名)`
    Installed(&'a str, &'a str),
    /// 安装向导（仅 Live ISO 显示）
    Installer,
    /// 空处：安装向导没显示，或者越界
    Nothing,
}

pub(crate) fn dock_action<'a>(
    icon: usize,
    installed: &'a [(String, String)],
    live_installer: bool,
) -> DockAction<'a> {
    if icon < APP_TITLES.len() {
        return DockAction::Builtin(icon);
    }
    let i = icon - APP_TITLES.len();
    if i < installed.len() {
        return DockAction::Installed(&installed[i].0, &installed[i].1);
    }
    if live_installer && i == installed.len() {
        return DockAction::Installer;
    }
    DockAction::Nothing
}

/// 返回上级目录。已在根目录或读不到时返回提示。
pub(crate) fn go_up(desktop: &mut Desktop) -> Option<ToastMsg> {
    let up = draw::parent_of(&desktop.cwd);
    if up == desktop.cwd {
        return Some(toast_msg("已在最上层目录", "Already at the top level"));
    }
    navigate_to(desktop, &up, "上级目录", "Parent folder")
}

/// 导航到指定目录（侧栏、面包屑、上级都走这一条路径）。
///
/// 只有一处实现，才不会出现"从侧栏进去没重置选中项、从面包屑进去重置了"这类差异。
pub(crate) fn navigate_to(desktop: &mut Desktop, path: &str, label_zh: &str, label_en: &str) -> Option<ToastMsg> {
    let (entries, err) = draw::read_dir_entries(path);
    if let Some(e) = err {
        // 保留原目录与旧条目：导航失败不该把用户丢到一个读不了的目录里
        desktop.dir_error = Some(format!("无法打开「{label_zh}」：{e}"));
        return Some(ToastMsg::new(
            format!("无法打开「{label_zh}」"),
            format!("Cannot open \"{label_en}\""),
        ));
    }
    desktop.cwd = path.to_string();
    desktop.entries = entries;
    // 换目录必须重置选中与滚动，否则会指向上一个目录的第 N 项
    desktop.selected = None;
    desktop.scroll = 0;
    desktop.dir_error = None;
    sync_files_title(desktop);
    None
}

/// 重新读当前目录（粘贴/删除完成后用）。
///
/// 与 `navigate_to` 的区别：**不动选中与滚动**。用户是在这个目录里操作完了
/// 想继续，不是"刚进来"——把选中清掉会让人找不到刚才那一项。
// 调用点在 `fbdev_app` 的 `ToolDone`（仅 Linux）与 `run_fbdev` 里，见 app_clip.rs 顶部注释。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn refresh_current_dir(desktop: &mut Desktop) {
    let (entries, err) = draw::read_dir_entries(&desktop.cwd);
    if let Some(e) = err {
        desktop.dir_error = Some(format!("无法读取当前目录：{e}"));
        return;
    }
    desktop.entries = entries;
    desktop.dir_error = None;
    // 条目数可能变少（剪切走一项）：越界的选中必须清掉，否则下一次
    // Delete 会指向一个不存在的项 —— 而 `entries.get()` 返回 None 之后，
    // 用户看到的是"按了删除什么都没发生"
    if desktop.selected.is_some_and(|i| i >= desktop.entries.len()) {
        desktop.selected = None;
    }
    sync_files_title(desktop);
}

/// 活动窗口是不是"正在用的文件管理器"（编辑态与 F2/F5 的前提）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn files_active(desktop: &Desktop) -> bool {
    desktop
        .wins
        .get(desktop.active)
        .is_some_and(|w| w.kind == draw::WinKind::Files && !is_minimized(w))
}

/// 编辑态此刻是否真的该吃键盘。
///
/// 两个条件都要：有编辑态，且活动窗口仍是文件管理器。用户切到终端后
/// 编辑框还挂着，字符就会进一个看不见的框 —— 那条路必须在入口就掐掉。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn files_edit_active(desktop: &Desktop) -> bool {
    desktop.files_edit.is_some() && files_active(desktop)
}

/// 活动窗口已经换掉时把编辑态收走（每帧或每次按键调一次）。
///
/// 留着它的后果不是"看起来没清"，而是**下一次切回文件窗口时输入框里还有
/// 上一次的半个名字** —— 用户会以为那是自己刚打的。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn tidy_file_edit(desktop: &mut Desktop) {
    if desktop.files_edit.is_some() && !files_active(desktop) {
        desktop.files_edit = None;
    }
}

/// 名字输入框的字符上限。120 是屏幕上一行放得下的量级（标题栏宽度约 30 个汉字），
/// 再长也读不出来 —— 逐字输入与粘贴共用这一个数，不能再各写一份。
pub(crate) const NAME_MAX: usize = 120;

/// 文件名的合法性（纯函数，测试直接打它）。
///
/// 只挡**一定不对**的输入，不替用户做风格判断：
/// 空名、`.`/`..`（会把条目指到目录自己或上级）、含路径分隔符（= 试图写到别的目录，
/// 那条路必须走 `file_rename` 的 `to` 参数而不是"名字"）、含 NUL（无法进文件名）。
///
/// 长度上限 255 字节是 ext4/xfs 的通用限制；超了文件系统会报一个 errno，
/// 用户看到的是 "File name too long" —— 这里先说清楚。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn valid_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("名字不能为空");
    }
    if name == "." || name == ".." {
        return Err("不能叫 . 或 ..（那是指向目录自己/上级）");
    }
    if name.contains('/') || name.contains('\\') {
        return Err("名字里不能含路径分隔符");
    }
    if name.contains('\0') {
        return Err("名字里不能含 NUL 字符");
    }
    if name.len() > 255 {
        return Err("名字太长（上限 255 字节）");
    }
    Ok(())
}

/// F2：进入"重命名选中项"的编辑态。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn begin_rename(desktop: &mut Desktop) -> Option<ToastMsg> {
    let i = desktop.selected?;
    let e = desktop.entries.get(i)?.clone();
    // 光标放末尾：用户多半是在原名后面补一个字（`.txt` 之前），
    // 全选/置首都需要用户再按一次 End，而置尾少一次按键
    let mut caret = crate::textview::TextCursor::default();
    caret.end(e.name.chars().count());
    desktop.files_edit = Some(draw::FileEdit {
        mode: draw::FileEditMode::Rename,
        text: e.name.clone(),
        caret,
        original: e.name,
    });
    None
}

/// Ctrl+Shift+N：进入"新建文件夹"的编辑态（默认名与主流文件管理器一致）。
///
/// 与 `begin_rename` 不同，它没有前置条件（不需要选中项），所以不返回 `Option` ——
/// 一个"永远成功"的函数如果也返回 `Option`，调用方就得写一句永远走不到的 if。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn begin_new_folder(desktop: &mut Desktop) {
    let mut caret = crate::textview::TextCursor::default();
    caret.end("新建文件夹".chars().count());
    desktop.files_edit = Some(draw::FileEdit {
        mode: draw::FileEditMode::NewFolder,
        text: "新建文件夹".to_string(),
        caret,
        original: String::new(),
    });
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn cancel_file_edit(desktop: &mut Desktop) {
    desktop.files_edit = None;
}

/// 把任意剪贴板文字洗成"能放进文件名"的一行：去掉控制字符与路径分隔符，再剪掉首尾空白。
///
/// 为什么要洗而不是"先放进去、回车再报错"：Ctrl+Shift+C 在文件管理器里复制的就是
/// **完整路径**（`/home/cbn/x`），粘进名字框十有八九是想粘最后那一段；不洗的话
/// 回车会被 `valid_name` 打回，用户还得自己找出是哪几个字符不合法。
pub(crate) fn sanitize_name_paste(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
        .collect::<String>()
        .trim()
        .to_string()
}

/// Ctrl+Shift+V：把剪贴板粘进名字框（光标处插入，按字符数卡上限）。
///
/// 返回 `Some` = 已经给了用户一个说法；`None` = 没有剪贴板内容或不在编辑态，
/// 调用方按老路走。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn paste_into_file_edit(desktop: &mut Desktop) -> Option<ToastMsg> {
    if desktop.clipboard.is_empty() || desktop.files_edit.is_none() {
        return None;
    }
    let clean = sanitize_name_paste(&desktop.clipboard);
    let edit = desktop.files_edit.as_mut()?;
    if clean.is_empty() {
        return Some(toast_msg(
            "剪贴板里没有能用作文件名的字符",
            "The clipboard has no characters usable in a file name",
        ));
    }
    let room = NAME_MAX.saturating_sub(edit.text.chars().count());
    let total = clean.chars().count();
    let take: Vec<char> = clean.chars().take(room).collect();
    for c in &take {
        edit.caret.insert(&mut edit.text, *c);
    }
    if take.len() < total {
        return Some(toast_msg_1(
            "已粘贴 {} 个字符（名字上限 120，后面截断了）",
            "Pasted {} characters (name limit 120, the rest was cut)",
            take.len(),
        ));
    }
    Some(toast_msg_1("已粘贴 {} 个字符", "Pasted {} characters", take.len()))
}

/// 提交编辑态。
/// 返回 `Some` = 已经给了用户一个说法（拒绝原因或"请求已发出"）；
/// 名字不合法时**保留编辑态**，让用户改 —— 关掉输入框等于把刚打的字扔了。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn commit_file_edit(
    desktop: &mut Desktop,
    tx: &mpsc::Sender<AiEvent>,
) -> Option<ToastMsg> {
    let edit = desktop.files_edit.clone()?;
    let name = edit.text.trim().to_string();
    if let Err(why) = valid_name(&name) {
        return Some(ToastMsg::new(why.to_string(), "Invalid name"));
    }
    match edit.mode {
        draw::FileEditMode::Rename => {
            if name == edit.original {
                // 名字没改：不发请求（发出去只会得到"目标已存在"这种像出错的回执）
                desktop.files_edit = None;
                return Some(ToastMsg::new("名字没有变化", "Name unchanged"));
            }
            let from = draw::join_path(&desktop.cwd, &edit.original);
            let to = draw::join_path(&desktop.cwd, &name);
            let _ = send_tool_call(
                "file_rename".to_string(),
                serde_json::json!({ "from": from, "to": to }),
                None,
                ConfirmOrigin::Files,
                tx,
            );
            desktop.files_edit = None;
            Some(ToastMsg::new(
                format!("请求重命名为「{name}」…"),
                format!("Rename to \"{name}\"…"),
            ))
        }
        draw::FileEditMode::NewFolder => {
            let path = draw::join_path(&desktop.cwd, &name);
            let _ = send_tool_call(
                "dir_create".to_string(),
                serde_json::json!({ "path": path }),
                None,
                ConfirmOrigin::Files,
                tx,
            );
            desktop.files_edit = None;
            Some(ToastMsg::new(
                format!("请求新建文件夹「{name}」…"),
                format!("Create folder \"{name}\"…"),
            ))
        }
    }
}

/// 侧栏"位置"列表：只列**真实存在**的目录，不存在的不显示（而不是画一个点了没反应的项）。
pub(crate) fn sidebar_targets() -> Vec<(String, String)> {
    let home = draw::default_cwd();
    // 走 i18n（英文实拍发现同一栏里 "Parent folder" 是英文、「主目录」是中文，审计附录 DL/DM）。
    let mut out = vec![(
        crate::i18n::pick(crate::i18n::lang(), "主目录", "Home").to_string(),
        home.clone(),
    )];
    for (label, sub) in [
        ("文档", "Documents"),
        ("图片", "Pictures"),
        ("音乐", "Music"),
        ("下载", "Downloads"),
        ("桌面", "Desktop"),
    ] {
        let p = draw::join_path(&home, sub);
        if std::path::Path::new(&p).is_dir() {
            out.push((label.to_string(), p));
        }
    }
    out
}

/// 让文件窗口的标题跟随当前目录（只显示末段 —— 全路径会挤掉红绿灯）。
pub(crate) fn sync_files_title(desktop: &mut Desktop) {
    let leaf = draw::path_leaf(&desktop.cwd);
    for w in desktop.wins.iter_mut() {
        // 只改真正的文件管理器（Dock 0 号），靠 `AppId` 而不是 `kind` 认：
        // 2026-12-06 起浏览器是 `WinKind::Preview`（网页窗口），但凡是"用文件管理器
        // 纸面渲染"的旧路径（装应用时的目录窗等）仍然是 `WinKind::Files` ——
        // 按 kind 判断会把它们的标题一起改成当前目录名。
        if matches!(&w.app, Some(draw::AppId::Builtin(0))) {
            w.title = leaf.clone();
        }
    }
}

/// 打开文件管理器里选中的条目：目录则进入，文件则开预览窗口。
///
/// 返回 `Some(msg)` 表示需要提示用户（进不去 / 打不开），`None` 表示静默成功。
pub(crate) fn open_entry(desktop: &mut Desktop, idx: usize) -> Option<ToastMsg> {
    let ent = desktop.entries.get(idx).cloned()?;
    if ent.is_dir {
        let next = draw::join_path(&desktop.cwd, &ent.name);
        let (entries, err) = draw::read_dir_entries(&next);
        if let Some(e) = err {
            // 进不去就留在原地并说明原因，而不是进一个空目录让人猜
            desktop.dir_error = Some(format!("无法进入 {}：{e}", ent.name));
            return Some(ToastMsg::new(
                format!("无法进入「{}」", ent.name),
                format!("Cannot enter \"{}\"", ent.name),
            ));
        }
        desktop.cwd = next;
        desktop.entries = entries;
        desktop.selected = None;
        // 换目录必须把滚动位置归零：否则从滚动到第 10 项的目录点进一个只有
        // 两三个条目的子目录，会落在旧 scroll 的空白页，看起来像“目录是空的”。
        // `navigate_to` 已经做这件事；这条路径是文件格双击/回车专用，必须同步。
        desktop.scroll = 0;
        desktop.dir_error = None;
        sync_files_title(desktop);
        None
    } else {
        let path = draw::join_path(&desktop.cwd, &ent.name);
        // 同一路径已经开着预览 → 把它提到最前，而不是再开一个。
        // 这是第二道保险：文件格的 click_pending 已保证一次点击只触发一次，
        // 但键盘回车、命令面板等入口也可能重复请求同一文件。
        if let Some(pos) = desktop.wins.iter().position(|w| {
            w.kind == draw::WinKind::Preview
                && w.preview.as_ref().map(|p| p.path == path).unwrap_or(false)
        }) {
            let win = desktop.wins.remove(pos);
            desktop.wins.push(win);
            let idx = desktop.wins.len() - 1;
            // 已最小化时也要先恢复，否则“提到最前”只是把一扇屏外窗口设成活动窗。
            restore_if_minimized(desktop, idx);
            desktop.active = idx;
            return None;
        }
        if desktop.wins.len() >= 8 {
            return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
        }
        let data = draw::read_preview(&path);
        let failed = data.error.is_some();
        // 多个不同文件的预览不要精确叠在同一坐标：按已有预览数做 26px 级联。
        // 只影响新窗口落点，不改用户已经拖动过的旧窗口。
        let cascade = desktop
            .wins
            .iter()
            .filter(|w| w.kind == draw::WinKind::Preview)
            .count()
            .min(5) as i32
            * 26;
        let win = Win {
            id: new_win_id(),
            rect: Rect { x: 240 + cascade, y: 110 + cascade, w: 620, h: 420 },
            target: None,
            title: ent.name.clone(),
            kind: draw::WinKind::Preview,
            app: None,
            floating: true,
            restore: None,
            restore_floating: false,
            minimized_rect: None,
            preview: Some(data),
            browser: None,
            term: None,
            wayland: None,
        };
        desktop.wins.push(win);
        desktop.active = desktop.wins.len() - 1;
        if failed {
            Some(ToastMsg::new(format!("「{}」无法以文本预览", ent.name), format!("\"{}\" cannot be previewed as text", ent.name)))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::valid_name;

    #[test]
    fn valid_name_accepts_ordinary_names() {
        for ok in ["foo.txt", "新建文件夹", ".bashrc", "a b", "报告-2026.pdf"] {
            assert!(valid_name(ok).is_ok(), "{ok} 应被接受");
        }
    }

    /// 这四类都必须拒绝：它们不是"风格问题"，是**语义错**。
    ///
    /// - 空名：无法创建；
    /// - `.` / `..`：指向目录自己/上级 —— 拿它去 `join` 会得到意外的目标；
    /// - 含 `/` `\`：用户以为是"改名"，实际是在表达"移到别的目录"，
    ///   那条路必须走 `file_rename` 的 `to`，而不是一个假名字；
    /// - 含 NUL：进不了文件名。
    #[test]
    fn valid_name_rejects_semantically_wrong_names() {
        for bad in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
            assert!(valid_name(bad).is_err(), "{bad:?} 应被拒绝");
        }
    }

    #[test]
    fn valid_name_rejects_too_long() {
        let long = "a".repeat(256);
        assert!(valid_name(&long).is_err());
        let ok = "a".repeat(255);
        assert!(valid_name(&ok).is_ok(), "255 字节是上限内的合法值");
    }
}
