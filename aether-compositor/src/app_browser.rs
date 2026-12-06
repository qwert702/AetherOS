//! 浏览器通道的落地端（第一版）：把 aetherd 抓回来的正文折成能显示的行，
//! 放进一个预览窗口里。
//!
//! **为什么第一版没有地址栏**：命令面板（`Ctrl+K`）里直接打网址就能开 page ——
//! 判定、回车行为、可见提示（`palette::as_url` / `Palette::url_hint`）是同一套，
//! 少一个输入框就少一处"输入法、光标、多窗口抢键盘"的问题。真正的浏览器窗口
//! （地址栏 + 前进后退 + 链接可点）是下一轮的事，这里不假装有。
//!
//! **折行是必须的**：`fetch_url` 给模型的文本适合塞上下文，不适合直接画 ——
//! 网页正文里一段就是几百字，不折行的话每行只有最左边一截能看见。

// 生产消费者是 Linux 的 fbdev 事件循环（网页抓回来的事件）；折行与窗口构造本身
// 跨平台，且都有单测 —— 非 Linux 上"没被生产代码调用"是事实，不是缺陷。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::*;

/// 阅读窗一行能放多少个**半角单位**。全角（中日文）算 2 —— 按字符数折行会让
/// 中文段落比英文短一半，一屏能看的字数差一倍。
pub(crate) const READER_COLS: usize = 46;

/// 最多显示多少行。4 万字正文折出来约 2000 行（46 半角单位 ≈ 23 汉字/行），
/// 给到 3000 行还超就说明是超长页 —— 截断并**明说**，而不是让滚动条长到没法用。
pub(crate) const MAX_LINES: usize = 3000;

/// 一个字符占几个半角单位（CJK / 假名 / 全角标点 / emoji 算 2）。
///
/// 用码点区间粗判而不是引入 Unicode 宽度表：判错的代价只是某行多出或少进一两个
/// 字符，而多一张 2000 行的表会把二进制撑大、还得跟着 Unicode 版本升级。
fn char_units(c: char) -> usize {
    let u = c as u32;
    let wide = (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE30..=0xFE6F).contains(&u)
        || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || (0x1F300..=0x1FAFF).contains(&u);
    if wide {
        2
    } else {
        1
    }
}

/// 按半角宽度折行。保留原文的段落分隔（`\n` 强制断行，空行保留 ——
/// 段落是网页正文唯一的层次，丢掉就读不出哪句和哪句是一伙的）。
///
/// 英文尽量不切断单词：超宽时回退到最近的空格；找不到空格（长 URL、长数字串）
/// 才硬切 —— 宁可断一个长串，也不要整行溢出到窗口外。
pub(crate) fn wrap_for_reader(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(8);
    let mut out: Vec<String> = Vec::new();
    for para in text.split('\n') {
        if para.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        let mut units = 0usize;
        // 当前行最后一个空格在该行里的字节位置（回退断词用）
        let mut last_space: Option<usize> = None;
        for c in para.chars() {
            let w = char_units(c);
            if units + w > cols && !line.is_empty() {
                // 回退到空格处断：把空格之后的部分挪到下一行
                if let Some(sp) = last_space {
                    let head = line[..sp].to_string();
                    let tail = line[sp + 1..].to_string();
                    if !head.trim().is_empty() {
                        out.push(head);
                    }
                    line = tail;
                    units = line.chars().map(char_units).sum();
                    last_space = None;
                } else {
                    out.push(std::mem::take(&mut line));
                    units = 0;
                }
                if out.len() >= MAX_LINES {
                    return out;
                }
            }
            if c == ' ' {
                last_space = Some(line.len());
            }
            line.push(c);
            units += w;
        }
        out.push(line);
        if out.len() >= MAX_LINES {
            return out;
        }
    }
    out
}

/// 把一页显示出来（成功），或在失败时告诉用户原因（不开空窗口）。
///
/// 失败**不建窗口**：一个写着"加载失败"的空窗口既没有信息、又要用户亲手关掉。
///
/// 成功时复用已有的网页窗口（同一时刻只想看一页 —— 每点一次就多一个窗口，
/// 读三篇之后桌面就没法用了）：标题与内容就地替换。
pub(crate) fn show_page(
    desktop: &mut Desktop,
    ok: bool,
    final_url: String,
    title: String,
    text: String,
    message: String,
) -> Option<ToastMsg> {
    if !ok {
        // 原因来自 aetherd（DNS 失败 / 内网地址被拒 / HTTP 非 200 …），**原样带出来**：
        // 只说"打不开"的话，用户连该改地址还是该查网络都不知道。
        return Some(ToastMsg::new(
            format!("打开网页失败：{message}"),
            format!("Failed to open page: {message}"),
        ));
    }
    let mut lines: Vec<String> = Vec::new();
    if !message.is_empty() {
        // 截断说明放在正文**之前**：放在末尾的话，读到最后才知道"后面没有了"，
        // 而用户早就以为自己读完了。
        lines.push(format!("（{message}）"));
        lines.push(String::new());
    }
    let mut body = wrap_for_reader(&text, READER_COLS);
    let cut = body.len() >= MAX_LINES;
    lines.append(&mut body);
    if cut {
        lines.push(String::new());
        lines.push("（正文过长，已截断显示）".to_string());
    }
    let win_title = if title.trim().is_empty() {
        // 没有 <title> 的页面（很多文档站就这样）：用主机名当标题，
        // 总比一排"网页"分不清哪个是哪个强
        host_of(&final_url)
    } else {
        title.trim().to_string()
    };
    let data = draw::PreviewData {
        path: final_url,
        lines,
        error: None,
        truncated: cut,
        scroll: Default::default(),
    };
    if let Some(idx) = desktop
        .wins
        .iter()
        .position(|w| w.app == Some(draw::AppId::Builtin(BROWSER_ICON)))
    {
        if let Some(w) = desktop.wins.get_mut(idx) {
            w.preview = Some(data);
            w.title = win_title;
        }
        // 最小化的窗口要还原、在后面的要抬到最前：否则"点了网址看起来什么都没发生"
        restore_if_minimized(desktop, idx);
        activate_window(desktop, idx);
        return None;
    }
    if desktop.wins.len() >= 8 {
        return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
    }
    let (sw, sh) = desktop.screen;
    let w = draw::theme::size::px(660).min((sw - 40).max(draw::theme::size::px(320)));
    let h = draw::theme::size::px(540).min((sh - 120).max(draw::theme::size::px(240)));
    desktop.wins.push(draw::Win {
        id: new_win_id(),
        rect: Rect {
            x: ((sw - w) / 2).max(8),
            y: 60,
            w,
            h,
        },
        target: None,
        title: win_title,
        kind: draw::WinKind::Preview,
        // 标成"浏览器"这个内建应用：下次打开同一页要认出这个窗口
        app: Some(draw::AppId::Builtin(BROWSER_ICON)),
        floating: true,
        restore: None,
        restore_floating: false,
        minimized_rect: None,
        preview: Some(data),
        term: None,
        wayland: None,
    });
    desktop.active = desktop.wins.len() - 1;
    None
}

/// 浏览器在 Dock 里的下标（`APP_TITLES`：文件 0、终端 1、浏览器 2、音乐 3、设置 4）。
pub(crate) const BROWSER_ICON: usize = 2;

/// 从 URL 里取主机名（`https://a.example/x` → `a.example`）。取不到就返回原串。
fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    rest.split(['/', '?', '#'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(url)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 折行：中文按两格算、英文不切断单词、段落空行保留。
    #[test]
    fn wrap_respects_width_and_paragraphs() {
        // 10 个半角单位：5 个汉字正好一行
        let lines = wrap_for_reader("一二三四五六", 10);
        assert_eq!(lines, vec!["一二三四五".to_string(), "六".to_string()]);

        // 英文在空格处断，不把单词劈开
        let lines = wrap_for_reader("hello world again", 12);
        assert_eq!(lines, vec!["hello world".to_string(), "again".to_string()]);

        // 段落分隔保留（空行）
        let lines = wrap_for_reader("甲\n\n乙", 10);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], "");

        // 没有空格的长串：硬切，但绝不溢出
        for l in wrap_for_reader(&"x".repeat(50), 10) {
            assert!(l.chars().count() <= 10, "{l}");
        }
    }

    /// 折行不丢字：把所有行拼回去（去掉人工折行）应当等于原文的非空白骨架。
    #[test]
    fn wrap_does_not_lose_characters() {
        let src = "这是一段用来验证折行不丢字的中文，里面还有 English words 混排。";
        let joined: String = wrap_for_reader(src, 14).join("");
        let strip = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        assert_eq!(strip(&joined), strip(src));
    }

    #[test]
    fn host_is_extracted_for_titles() {
        assert_eq!(host_of("https://a.example/x?y=1"), "a.example");
        assert_eq!(host_of("example.com"), "example.com");
        assert_eq!(host_of(""), "");
    }

    /// 超长正文要截断并**明说**（不能悄悄只剩前 3000 行）。
    #[test]
    fn very_long_pages_are_cut_with_a_note() {
        let mut d = demo_desktop();
        let body = "字".repeat(READER_COLS / 2 * (MAX_LINES + 50));
        let _ = show_page(&mut d, true, "https://x.example/".into(), String::new(), body, String::new());
        let w = d.wins.last().expect("应当建了一个窗口");
        let p = w.preview.as_ref().expect("窗口应当带内容");
        assert!(p.truncated, "超长页必须标出 truncated");
        assert!(p.lines.iter().any(|l| l.contains("截断")), "要有一行说明截断");
        // 没有 <title> 时用主机名当标题
        assert_eq!(w.title, "x.example");
    }
}
