//! 浏览器通道的落地端：把 aetherd 抓回来的正文折成能显示的行，放进一个网页窗口，
//! 并维护这个窗口的地址栏、前进后退栈与加载态。
//!
//! **窗口仍然复用 `WinKind::Preview` 画正文**：那套行号栏/滚动/折行已经稳定，
//! 为浏览器单开一个 `WinKind` 会连带改几十处 `match`。靠
//! `app == Some(AppId::Builtin(BROWSER_ICON))` 认出"这是网页窗口"，
//! 地址栏与状态行在 `draw::content` 里按 `win.browser` 是否存在决定画不画。
//!
//! **历史栈只存地址，不存页面内容**：重放一页要重新过 aetherd 的三道闸
//! （地址校验 / 跳转校验 / 体积上限），缓存 HTML 等于给闸门留后门。
//!
//! **折行是必须的**：`fetch_url` 给模型的文本适合塞上下文，不适合直接画 ——
//! 网页正文里一段就是几百字，不折行的话每行只有最左边一截能看见。

// 生产消费者是 Linux 的 fbdev 事件循环（网页抓回来的事件）；折行与窗口构造本身
// 跨平台，且都有单测 —— 非 Linux 上"没被生产代码调用"是事实，不是缺陷。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use super::*;
use crate::input::{NavKey, UiEvent};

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

// ---------------------------------------------------------------------------
// 浏览器状态：地址栏 / 前进后退 / 加载
// ---------------------------------------------------------------------------

/// 网页窗口的浏览器状态。
///
/// **挂在窗口上而不是全局**：地址栏文字与历史栈本来就是"这个窗口走到哪了"，
/// 全局一份的话，以后允许并排两个网页窗口时得推倒重来。
#[derive(Debug, Clone, Default)]
pub struct BrowserState {
    /// 地址栏里的文字。**不是"当前页地址"** —— 用户可能正在改它。
    pub url: String,
    /// 当前页地址（回车提交或加载成功之后的值；空 = 还没打开过）
    pub current: String,
    /// 地址栏是否吃键盘（`Ctrl+L` 进入，`Esc` 退出）
    pub editing: bool,
    pub caret: crate::textview::TextCursor,
    pub loading: bool,
    /// 状态行："正在加载…" / 服务端原因 / 空
    pub status: String,
    /// 后退 / 前进栈。**存地址而不是页面内容**：重放一页要重新过三道闸，
    /// 缓存 HTML 等于给闸门留一个后门。
    pub back: Vec<String>,
    pub fwd: Vec<String>,
    /// 折行之后"哪一行有链接"：`(行号, 地址)`。行号是 `PreviewData::lines` 的**下标**
    /// （含正文前的提示行），所以聚焦滚动用的也是同一个下标，不用另算偏移。
    pub line_links: Vec<(usize, String)>,
    /// 当前聚焦的链接（`line_links` 的下标）；`None` = 没有聚焦
    pub focus: Option<usize>,
}

/// "正在加载…"这句文案只有一处来源：状态行与占位页都用它，
/// 失败时靠它认"正文里那行字是占位还是真内容"。
fn loading_text() -> String {
    crate::i18n::tr("正在加载…", "Loading…").to_string()
}

impl BrowserState {
    /// 聚焦地址栏（`Ctrl+L`）：光标放到末尾而不是全选 ——
    /// 全选要处理"第一个字符是否覆盖原文"，末尾则是"接着敲"，行为更好猜。
    pub fn focus(&mut self) {
        self.editing = true;
        self.caret.end(self.url.chars().count());
    }

    pub fn type_char(&mut self, c: char) {
        // 与服务端 URL 上限（2048）一致：再长下去抓取一定失败，不如先停住
        if self.url.chars().count() < 2048 {
            self.caret.insert(&mut self.url, c);
        }
    }

    pub fn backspace(&mut self) {
        self.caret.backspace(&mut self.url);
    }

    pub fn caret_left(&mut self) {
        self.caret.left();
    }

    pub fn caret_right(&mut self) {
        self.caret.right(self.url.chars().count());
    }

    pub fn caret_home(&mut self) {
        self.caret.home();
    }

    pub fn caret_end(&mut self) {
        self.caret.end(self.url.chars().count());
    }

    /// 去一个地址：记历史、清前进栈、进入加载态。返回要抓的地址（空输入返回 `None`）。
    pub fn goto(&mut self, url: String) -> Option<String> {
        let u = url.trim().to_string();
        if u.is_empty() {
            return None; // 空回车什么都不做：不是错误，用户只是还没打完
        }
        if !self.current.is_empty() && self.current != u {
            self.back.push(self.current.clone());
        }
        self.fwd.clear();
        self.current = u.clone();
        self.url = u.clone();
        self.editing = false;
        self.loading = true;
        self.status = loading_text();
        Some(u)
    }

    /// 提交地址栏（回车）。
    pub fn commit(&mut self) -> Option<String> {
        let u = self.url.clone();
        self.goto(u)
    }

    pub fn back_nav(&mut self) -> Option<String> {
        self.shift_hist(true)
    }

    pub fn fwd_nav(&mut self) -> Option<String> {
        self.shift_hist(false)
    }

    /// 刷新：重新抓**当前页**（不是地址栏里可能改了一半的文字）。
    pub fn reload_nav(&mut self) -> Option<String> {
        if self.current.is_empty() {
            return None;
        }
        self.loading = true;
        self.status = loading_text();
        Some(self.current.clone())
    }

    fn shift_hist(&mut self, back: bool) -> Option<String> {
        let (from, to) = if back {
            (&mut self.back, &mut self.fwd)
        } else {
            (&mut self.fwd, &mut self.back)
        };
        let target = from.pop()?;
        if !self.current.is_empty() {
            to.push(self.current.clone());
        }
        self.current = target.clone();
        self.url = target.clone();
        self.editing = false;
        self.loading = true;
        self.status = loading_text();
        Some(target)
    }

    /// 抓取回来了：结束加载态，成功则把地址校正成**最终地址**（跳转后的那个）。    ///
    /// 失败时 `current` **保留**：地址栏继续显示"想去的那个地址"，
    /// 用户改一个字符就能重试，而不是被清空成一片空白。
    pub fn on_page(&mut self, ok: bool, final_url: &str, message: &str) {
        self.loading = false;
        if ok && !final_url.is_empty() {
            self.current = final_url.to_string();
            self.url = final_url.to_string();
        }
        self.status = message.to_string();
    }

    /// 换页之后重置链接表（聚焦位置一并清掉：旧页面的第 12 行和新页面没关系）。
    pub fn set_links(&mut self, links: Vec<(usize, String)>) {
        self.line_links = links;
        self.focus = None;
    }

    /// `Tab`：聚焦下一个链接（循环）。返回聚焦的**行号**。
    ///
    /// 循环而不是"到头停"：一页上百个链接，停在最后一个再按没反应
    /// 会让人以为键盘坏了；循环至少还能回到第一个。
    pub fn next_link(&mut self) -> Option<usize> {
        if self.line_links.is_empty() {
            return None;
        }
        let n = self.line_links.len();
        let k = match self.focus {
            Some(i) => (i + 1) % n,
            None => 0,
        };
        self.focus = Some(k);
        Some(self.line_links[k].0)
    }

    /// 当前聚焦的行号（画高亮与滚动都认它）。
    pub fn focus_line(&self) -> Option<usize> {
        self.focus.and_then(|i| self.line_links.get(i)).map(|(l, _)| *l)
    }

    /// 这一行是不是链接行（是就给地址）。
    pub fn line_url(&self, line: usize) -> Option<&str> {
        self.line_links
            .iter()
            .find(|(l, _)| *l == line)
            .map(|(_, u)| u.as_str())
    }

    /// 聚焦链接的地址（`Enter` 打开它）。
    pub fn focused_url(&self) -> Option<String> {
        self.focus
            .and_then(|i| self.line_links.get(i))
            .map(|(_, u)| u.clone())
    }
}

/// "正在加载"占位页：点开之后马上有反应，而不是一个白窗口（白窗口看起来像卡死）。
fn loading_page(url: &str) -> draw::PreviewData {
    draw::PreviewData {
        path: url.to_string(),
        lines: vec![
            loading_text(),
            String::new(),
            url.to_string(),
        ],
        error: None,
        truncated: false,
        scroll: Default::default(),
    }
}

/// 网页窗口在 `wins` 里的下标（`AppId::Builtin(BROWSER_ICON)`）。
fn page_index(desktop: &Desktop) -> Option<usize> {
    desktop
        .wins
        .iter()
        .position(|w| w.app == Some(draw::AppId::Builtin(BROWSER_ICON)))
}

/// 找到网页窗口（顺带还原 + 抬到最前），没有就建一个空壳。窗口满了给 `None`。
fn ensure_window(desktop: &mut Desktop) -> Option<usize> {
    if let Some(i) = page_index(desktop) {
        restore_if_minimized(desktop, i);
        activate_window(desktop, i);
        return Some(i);
    }
    if desktop.wins.len() >= 8 {
        return None;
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
        title: crate::i18n::tr("网页", "Web").to_string(),
        kind: draw::WinKind::Preview,
        // 标成"浏览器"这个内建应用：地址栏、复用窗口、Dock 抬窗都靠它认
        app: Some(draw::AppId::Builtin(BROWSER_ICON)),
        floating: true,
        restore: None,
        restore_floating: false,
        minimized_rect: None,
        preview: None,
        browser: Some(BrowserState::default()),
        term: None,
        wayland: None,
    });
    let i = desktop.wins.len() - 1;
    desktop.active = i;
    Some(i)
}

/// 打开一个地址（命令面板回车 / 地址栏回车都走这里）：建/复用窗口 → 记历史 → 抓取。
pub(crate) fn open_url(
    desktop: &mut Desktop,
    tx: mpsc::Sender<AiEvent>,
    url: String,
) -> Option<ToastMsg> {
    let Some(i) = ensure_window(desktop) else {
        return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
    };
    let mut b = desktop
        .wins
        .get_mut(i)
        .and_then(|w| w.browser.take())
        .unwrap_or_default();
    let target = b.goto(url);
    if let Some(w) = desktop.wins.get_mut(i) {
        if let Some(u) = target.as_deref() {
            // 只有**还没有正文**（首次打开 / 上次停在错误页）时才铺占位页：
            // 从旧页面上导航时保留旧正文，否则"点一下后退"就把正在读的内容清空了
            if w.preview.as_ref().is_none_or(is_loading_placeholder) {
                w.preview = Some(loading_page(u));
            }
        }
        w.browser = Some(b);
    }
    if let Some(u) = target {
        start_fetch(tx, u);
    }
    None
}

/// 发起抓取。**Linux 上真的走 aetherd**；预览后端不联网，窗口会停在"正在加载"。
fn start_fetch(tx: mpsc::Sender<AiEvent>, url: String) {
    #[cfg(target_os = "linux")]
    {
        crate::app_service::fetch_page(tx, url);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (tx, url);
    }
}

/// 把"页面上的链接（文字 + 地址）"对到折行后的行号。
///
/// 一行里出现多个链接时只认**第一个**：一个链接占满一行是常态，而"一行里挑一个"
/// 需要像素级命中，这一版不做。**匹配不上的链接直接丢掉** —— 被折行切断的、
/// 纯图片的、文字在正文里被改写的都属于这类；宁可不给可点的假象。
pub(crate) fn map_links(lines: &[String], links: &[(String, String)]) -> Vec<(usize, String)> {
    let mut out: Vec<(usize, String)> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((_, url)) = links
            .iter()
            .find(|(t, _)| !t.is_empty() && line.contains(t.as_str()))
        {
            // 同一个链接占多行时每行都记：用户点到哪一行都想要那个目标
            out.push((i, url.clone()));
        }
    }
    out
}

/// 网页窗口的键盘处理（返回 `true` = 已消费，主循环应 `continue`）。
///
/// 只在这个窗口**是活动窗口**时吃键 —— 否则切到别的窗口后，方向键还会去翻网页。
///
/// 按键分工：`Ctrl+L` 聚焦地址栏；编辑态下字符/退格/方向键/Home/End 归输入框，
/// 回车提交、`Esc` 退出编辑；非编辑态 `←/→` 是后退/前进（网页窗口里左右方向键
/// 本来没有用处，滚动是上下），`F5` 刷新。滚动仍交给预览窗口的既有逻辑。
pub(crate) fn handle_key(desktop: &mut Desktop, ev: &UiEvent, tx: &mpsc::Sender<AiEvent>) -> bool {
    let Some(i) = page_index(desktop) else {
        return false;
    };
    if desktop.active != i {
        return false;
    }
    // 先把状态取出来改，再放回：直接 `&mut win.browser` 与 `&mut desktop.wins`
    // 会撞在一起，而拆开写又让每条分支都要重新借一次。
    let mut b = match desktop.wins.get_mut(i).and_then(|w| w.browser.take()) {
        Some(b) => b,
        None => return false,
    };
    let mut fetch: Option<String> = None;
    let mut reveal: Option<usize> = None;
    let has_status = !b.status.is_empty();
    let consumed = match *ev {
        UiEvent::Ctrl('l', false) => {
            b.focus();
            true
        }
        UiEvent::Escape if b.editing => {
            b.editing = false;
            true
        }
        UiEvent::Char(c) if b.editing => {
            b.type_char(c);
            true
        }
        UiEvent::Backspace if b.editing => {
            b.backspace();
            true
        }
        UiEvent::Nav(NavKey::Left) if b.editing => {
            b.caret_left();
            true
        }
        UiEvent::Nav(NavKey::Right) if b.editing => {
            b.caret_right();
            true
        }
        UiEvent::Nav(NavKey::Home) if b.editing => {
            b.caret_home();
            true
        }
        UiEvent::Nav(NavKey::End) if b.editing => {
            b.caret_end();
            true
        }
        UiEvent::Enter if b.editing => {
            fetch = b.commit();
            true
        }
        // 非编辑态的回车：打开聚焦的链接（没有聚焦就放行，别吞掉）
        UiEvent::Enter => match b.focused_url() {
            Some(u) => {
                fetch = b.goto(u);
                true
            }
            None => false,
        },
        // Tab：聚焦下一个链接。没有链接时放行（给全局的窗口切换用）
        UiEvent::Nav(NavKey::Tab) if !b.editing => match b.next_link() {
            Some(line) => {
                reveal = Some(line);
                true
            }
            None => false,
        },
        UiEvent::Func(5) => {
            fetch = b.reload_nav();
            true
        }
        UiEvent::Nav(NavKey::Left) => {
            fetch = b.back_nav();
            true
        }
        UiEvent::Nav(NavKey::Right) => {
            fetch = b.fwd_nav();
            true
        }
        _ => false,
    };
    if let Some(w) = desktop.wins.get_mut(i) {
        w.browser = Some(b);
    }
    // 聚焦的链接如果在屏幕外，用户按 Tab 会看不到任何变化 —— 先把它滚进视野
    if let Some(line) = reveal {
        if let Some(w) = desktop.wins.get_mut(i) {
            let bar = draw::theme::size::px(34)
                + if has_status { draw::theme::size::px(18) } else { 0 };
            let body_h =
                (w.rect.h - draw::theme::metric::TITLE_H - 2 - bar - 4).max(1);
            let visible = (((body_h - 8) / 18).max(1)) as usize;
            if let Some(p) = w.preview.as_mut() {
                let total = p.lines.len();
                let off = p.scroll.offset();
                let want = if line < off {
                    line
                } else if line >= off + visible {
                    line + 1 - visible
                } else {
                    off
                };
                p.scroll.line(want as isize - off as isize, total, visible);
            }
        }
    }
    if let Some(u) = fetch {
        if let Some(w) = desktop.wins.get_mut(i) {
            if w.preview.as_ref().is_none_or(is_loading_placeholder) {
                w.preview = Some(loading_page(&u));
            }
        }
        start_fetch(tx.clone(), u);
    }
    consumed
}

/// 鼠标点链接（返回 `true` = 这次点击被网页窗口吃掉了）。
///
/// 三条规矩：
/// - **只认最上面那一层窗口**：点在有窗口盖住的位置不该穿透到下面那页的链接；
/// - **只认 `click_pending`（松手那一下）**，由调用方保证 —— 按住期间每帧都触发会连着开好几页；
/// - **点空白不算点击**：正文里没有链接的行、地址栏、状态行一律放行，
///   让调用方接着做它原来那件事（抬窗口）。
pub(crate) fn click(desktop: &mut Desktop, x: f32, y: f32, tx: &mpsc::Sender<AiEvent>) -> bool {
    let Some(i) = desktop
        .wins
        .iter()
        .enumerate()
        .rev()
        .find(|(_, w)| w.rect.contains(x, y))
        .map(|(i, _)| i)
    else {
        return false;
    };
    let Some(win) = desktop.wins.get(i) else {
        return false;
    };
    let (Some(b), Some(d)) = (win.browser.as_ref(), win.preview.as_ref()) else {
        return false;
    };
    // 几何与绘制同源：正文区扣掉标题栏/地址栏/状态行，行高 18、顶距 8
    let body = draw::browser_body_rect(win.rect, !b.status.is_empty());
    let visible = draw::preview_visible_lines(body);
    let start = d.scroll.offset().min(d.lines.len().saturating_sub(visible));
    let Some(line) = draw::preview_line_at(body, start, visible, (x, y)) else {
        return false;
    };
    let Some(url) = b.line_url(line).map(str::to_string) else {
        return false;
    };
    // 点到就抬窗（正文点击本来也会抬），再把这行设成聚焦：
    // 键盘 Tab 从这里继续往下走，用户"点一下、再按几下 Tab"不会跳回页首
    if i + 1 != desktop.wins.len() {
        let w = desktop.wins.remove(i);
        desktop.wins.push(w);
    }
    let top = desktop.wins.len() - 1;
    desktop.active = top;
    if let Some(win) = desktop.wins.get_mut(top) {
        if let Some(b) = win.browser.as_mut() {
            b.focus = b.line_links.iter().position(|(l, _)| *l == line);
        }
    }
    let mut fetched = None;
    if let Some(b) = desktop.wins.get_mut(top).and_then(|w| w.browser.as_mut()) {
        fetched = b.goto(url);
    }
    if let Some(u) = fetched {
        if let Some(w) = desktop.wins.get_mut(top) {
            if w.preview.as_ref().is_none_or(is_loading_placeholder) {
                w.preview = Some(loading_page(&u));
            }
        }
        start_fetch(tx.clone(), u);
    }
    true
}

/// 正文第一行是不是"正在加载…"占位页 —— 失败时靠它决定"换错误页"还是"留着旧正文"。
fn is_loading_placeholder(p: &draw::PreviewData) -> bool {
    p.lines.first().is_some_and(|l| *l == loading_text())
}

/// 失败页：占位页写着"正在加载…"，失败之后留着它等于自相矛盾 —— 换成说明。
///
/// 只在**这次是新开的地址**（加载占位页还在）时用；用户从旧页面上导航失败时
/// 保留旧页正文，只在状态行写原因，别把已经读到一半的内容清掉。
fn failed_page(url: &str, message: &str) -> draw::PreviewData {
    draw::PreviewData {
        path: url.to_string(),
        lines: vec![
            crate::i18n::tr("无法打开这个地址", "Cannot open this address").to_string(),
            String::new(),
            message.to_string(),
            String::new(),
            url.to_string(),
            String::new(),
            crate::i18n::tr("按 Ctrl+L 改地址后回车重试", "Press Ctrl+L to edit the URL and retry").to_string(),
        ],
        error: None,
        truncated: false,
        scroll: Default::default(),
    }
}

/// 把一页显示出来（成功），或在失败时告诉用户原因。
///
/// 失败时：**窗口已存在**（用户是在导航）就把原因写进状态行、保留旧页面 ——
/// 地址栏还在，改一个字符就能重试；**窗口不存在**（命令面板首次打开）只发通知，
/// 不建一个写着"加载失败"的空窗口。
pub(crate) fn show_page(
    desktop: &mut Desktop,
    ok: bool,
    final_url: String,
    title: String,
    text: String,
    links: Vec<(String, String)>,
    message: String,
) -> Option<ToastMsg> {
    if !ok {
        if let Some(i) = page_index(desktop) {
            if let Some(w) = desktop.wins.get_mut(i) {
                let mut b = w.browser.take().unwrap_or_default();
                // 占位页还在正文里 = 这次导航没有旧内容可留 → 换成错误页；
                // 否则旧正文留着，只在状态行写原因
                let was_loading = w.preview.as_ref().is_none_or(is_loading_placeholder);
                b.on_page(false, &final_url, &message);
                b.editing = false;
                if was_loading {
                    w.preview = Some(failed_page(&final_url, &message));
                }
                w.browser = Some(b);
            }
            return None;
        }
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
    let body_start = lines.len();
    lines.append(&mut body);
    if cut {
        lines.push(String::new());
        lines.push("（正文过长，已截断显示）".to_string());
    }
    // 链接对行：只在**正文区间**里找（`body_start..`），提示行与截断说明行
    // 里的字不该被当成可点目标
    let line_links = map_links(&lines[body_start..], &links)
        .into_iter()
        .map(|(i, u)| (i + body_start, u))
        .collect::<Vec<_>>();
    let win_title = if title.trim().is_empty() {
        // 没有 <title> 的页面（很多文档站就这样）：用主机名当标题，
        // 总比一排"网页"分不清哪个是哪个强
        host_of(&final_url)
    } else {
        title.trim().to_string()
    };
    let data = draw::PreviewData {
        // 地址栏是**另一处**显示（可编辑）；这里的 path 只用来给"无地址栏的
        // 预览窗口"兜底显示，网页窗口不读它
        path: final_url.clone(),
        lines,
        error: None,
        truncated: cut,
        scroll: Default::default(),
    };
    let Some(idx) = ensure_window(desktop) else {
        return Some(toast_msg("窗口数量已达上限（8）", "Window limit reached (8)"));
    };
    if let Some(w) = desktop.wins.get_mut(idx) {
        w.preview = Some(data);
        w.title = win_title;
        let mut b = w.browser.take().unwrap_or_default();
        b.on_page(true, &final_url, &message);
        b.set_links(line_links);
        w.browser = Some(b);
    }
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
    fn history_moves_back_and_forward() {
        let mut b = BrowserState::default();
        assert_eq!(b.goto("https://a.example/".into()), Some("https://a.example/".into()));
        assert!(b.loading, "提交地址后必须进入加载态");
        b.on_page(true, "https://a.example/", "");
        assert!(!b.loading);

        b.goto("https://b.example/".into());
        b.on_page(true, "https://b.example/", "");
        assert_eq!(b.back, vec!["https://a.example/".to_string()]);

        assert_eq!(b.back_nav().as_deref(), Some("https://a.example/"));
        assert!(b.loading);
        b.on_page(true, "https://a.example/", "");
        assert_eq!(b.fwd, vec!["https://b.example/".to_string()]);

        assert_eq!(b.fwd_nav().as_deref(), Some("https://b.example/"));
        assert_eq!(b.back, vec!["https://a.example/".to_string()]);
    }

    /// 新地址一旦提交，前进栈必须清空 —— 否则"后退 → 再开新页 → 前进"会跳回
    /// 一个已经不在这条时间线上的页面。
    #[test]
    fn goto_clears_the_forward_stack() {
        let mut b = BrowserState::default();
        b.goto("https://a.example/".into());
        b.on_page(true, "https://a.example/", "");
        b.goto("https://b.example/".into());
        b.on_page(true, "https://b.example/", "");
        b.back_nav();
        assert_eq!(b.fwd.len(), 1);
        b.goto("https://c.example/".into());
        assert!(b.fwd.is_empty(), "提交新地址后前进栈应为空");
        assert_eq!(b.back.last().map(String::as_str), Some("https://a.example/"));
    }

    /// 失败时地址栏保留"想去的地址"，状态行写原因 —— 改一个字符就能重试。
    #[test]
    fn failed_load_keeps_the_wanted_address() {
        let mut b = BrowserState::default();
        b.goto("https://x.example/".into());
        b.on_page(false, "", "DNS 解析失败");
        assert_eq!(b.url, "https://x.example/");
        assert_eq!(b.current, "https://x.example/");
        assert_eq!(b.status, "DNS 解析失败");
        assert!(!b.loading);
        assert!(!b.editing);
    }

    /// 跳转成功后地址栏显示**最终**地址（`http → https`、`/x → /x/` 之类）。
    #[test]
    fn redirect_rewrites_the_address_bar() {
        let mut b = BrowserState::default();
        b.goto("http://a.example".into());
        b.on_page(true, "https://a.example/", "");
        assert_eq!(b.url, "https://a.example/");
        assert_eq!(b.current, "https://a.example/");
        assert!(b.status.is_empty());
    }

    #[test]
    fn caret_edits_the_address_bar() {
        let mut b = BrowserState {
            url: "abc".into(),
            ..Default::default()
        };
        b.focus();
        assert!(b.editing);
        b.caret_home();
        b.type_char('X');
        assert_eq!(b.url, "Xabc");
        b.caret_end();
        b.backspace();
        assert_eq!(b.url, "Xab");
        b.caret_left();
        b.type_char('Y');
        assert_eq!(b.url, "XaYb");
    }

    #[test]
    fn empty_enter_does_nothing() {
        let mut b = BrowserState::default();
        assert_eq!(b.commit(), None);
        assert!(!b.loading, "空回车不该进入加载态");
        assert!(!b.editing);
    }

    /// 刷新抓的是**当前页**，不是地址栏里改了一半的文字。
    #[test]
    fn reload_uses_the_current_page_not_half_typed_text() {
        let mut b = BrowserState::default();
        b.goto("https://a.example/".into());
        b.on_page(true, "https://a.example/", "");
        b.url = "https://half-typ".into();
        assert_eq!(b.reload_nav().as_deref(), Some("https://a.example/"));
        assert!(b.loading);
    }

    /// 打开地址：建窗口、把地址显示出来、立刻进入加载态（不要白窗口）。
    #[test]
    fn open_url_creates_a_window_in_loading_state() {
        let mut d = demo_desktop();
        let (tx, _rx) = mpsc::channel();
        assert!(open_url(&mut d, tx.clone(), "https://a.example/".into()).is_none());
        let i = page_index(&d).expect("应当建了网页窗口");
        assert_eq!(d.active, i);
        let w = &d.wins[i];
        assert_eq!(w.kind, draw::WinKind::Preview);
        let b = w.browser.as_ref().expect("网页窗口必须带浏览器状态");
        assert_eq!(b.url, "https://a.example/");
        assert!(b.loading);
        assert!(w.preview.is_some(), "加载中也要有占位页");

        // 再开一个地址：复用同一个窗口，不新建
        let before = d.wins.len();
        open_url(&mut d, tx, "https://b.example/".into());
        assert_eq!(d.wins.len(), before, "第二个地址必须复用网页窗口");
        assert_eq!(page_index(&d), Some(i));
    }

    /// 键盘只在网页窗口**是活动窗口**时吃键，否则切到文件窗口后 ← → 还会翻网页。
    #[test]
    fn keys_are_only_taken_when_the_browser_is_active() {
        let mut d = demo_desktop();
        let (tx, _rx) = mpsc::channel();
        assert!(!handle_key(&mut d, &UiEvent::Ctrl('l', false), &tx), "没有网页窗口时不该吃键");

        open_url(&mut d, tx.clone(), "https://a.example/".into());
        assert!(handle_key(&mut d, &UiEvent::Ctrl('l', false), &tx), "活动网页窗口应当吃 Ctrl+L");

        // 切到别的窗口后就不吃了
        d.active = (d.active + 1) % d.wins.len();
        assert!(!handle_key(&mut d, &UiEvent::Ctrl('l', false), &tx));
    }

    /// 失败：占位页要换成错误页，而不是永远停在"正在加载…"。
    #[test]
    fn failed_first_load_replaces_the_placeholder() {
        let mut d = demo_desktop();
        let (tx, _rx) = mpsc::channel();
        open_url(&mut d, tx, "https://x.example/".into());
        show_page(&mut d, false, String::new(), String::new(), String::new(), Vec::new(), "连接超时".into());
        let w = d.wins.last().unwrap();
        let b = w.browser.as_ref().unwrap();
        assert!(!b.loading);
        assert_eq!(b.status, "连接超时");
        let p = w.preview.as_ref().unwrap();
        assert!(p.lines.iter().any(|l| l.contains("连接超时")), "错误页要写出原因");
        assert!(!p.lines.iter().any(|l| l.contains("正在加载")), "不能再留着占位文案");
    }

    /// 失败：旧页面保留（用户在读的正文不该被清掉）。
    #[test]
    fn failed_navigation_keeps_the_old_page() {
        let mut d = demo_desktop();
        let (tx, _rx) = mpsc::channel();
        show_page(&mut d, true, "https://ok.example/".into(), "ok".into(), "正文正文".into(), Vec::new(), String::new());
        open_url(&mut d, tx, "https://bad.example/".into());
        show_page(&mut d, false, String::new(), String::new(), String::new(), Vec::new(), "404".into());
        let w = d.wins.last().unwrap();
        let p = w.preview.as_ref().unwrap();
        assert!(p.lines.iter().any(|l| l.contains("正文正文")), "旧正文必须留着");
        assert_eq!(w.browser.as_ref().unwrap().status, "404");
    }

    /// 链接对行：整行命中、被折行切断的不匹配、空文字忽略。
    #[test]
    fn links_are_mapped_to_wrapped_lines() {
        let lines: Vec<String> = vec![
            "标题".into(),
            "点这里 看文档".into(),
            "".into(),
            "首页".into(),
        ];
        let links = vec![
            ("看文档".to_string(), "https://a.example/d".to_string()),
            ("一整段很长的链接文字被折断了".to_string(), "https://a.example/long".to_string()),
            (String::new(), "https://a.example/empty".to_string()),
            ("首页".to_string(), "https://a.example/".to_string()),
        ];
        let got = map_links(&lines, &links);
        assert_eq!(
            got,
            vec![(1, "https://a.example/d".to_string()), (3, "https://a.example/".to_string())]
        );
    }

    /// Tab 在链接之间循环，聚焦位置给出地址；换页后旧行号必须失效。
    #[test]
    fn tab_cycles_links_and_resets_on_new_page() {
        let mut b = BrowserState::default();
        assert!(b.next_link().is_none(), "没有链接时按 Tab 不该聚焦任何东西");
        b.set_links(vec![(2, "https://a.example/1".into()), (5, "https://a.example/2".into())]);
        assert_eq!(b.next_link(), Some(2));
        assert_eq!(b.focused_url().as_deref(), Some("https://a.example/1"));
        assert_eq!(b.next_link(), Some(5));
        assert_eq!(b.next_link(), Some(2), "最后一个之后循环回第一个");
        assert_eq!(b.focus_line(), Some(2));
        assert_eq!(b.line_url(2), Some("https://a.example/1"));
        assert_eq!(b.line_url(3), None);

        b.set_links(Vec::new());
        assert!(b.next_link().is_none());
        assert!(b.focused_url().is_none(), "换页之后旧的聚焦必须清掉");
    }

    /// 抓回来的链接要在窗口里落到具体行上（含正文前的提示行偏移）。
    #[test]
    fn show_page_records_link_lines_with_the_body_offset() {
        let mut d = demo_desktop();
        let body = "欢迎来到本站，请点 关于 了解我们。".to_string();
        let links = vec![("关于".to_string(), "https://a.example/about".to_string())];
        show_page(
            &mut d,
            true,
            "https://a.example/".into(),
            "t".into(),
            body,
            links,
            "（正文超过 512 KiB，已截断）".into(),
        );
        let w = d.wins.last().unwrap();
        let b = w.browser.as_ref().unwrap();
        assert_eq!(b.line_links.len(), 1, "{:?}", b.line_links);
        // 提示行占 2 行（说明 + 空行），正文第一行是第 3 行（0 基 2）
        assert_eq!(b.line_links[0].0, 2);
        assert_eq!(b.line_links[0].1, "https://a.example/about");
    }

    /// 超长正文要截断并**明说**（不能悄悄只剩前 3000 行）。
    #[test]
    fn very_long_pages_are_cut_with_a_note() {
        let mut d = demo_desktop();
        let body = "字".repeat(READER_COLS / 2 * (MAX_LINES + 50));
        let _ = show_page(&mut d, true, "https://x.example/".into(), String::new(), body, Vec::new(), String::new());
        let w = d.wins.last().expect("应当建了一个窗口");
        let p = w.preview.as_ref().expect("窗口应当带内容");
        assert!(p.truncated, "超长页必须标出 truncated");
        assert!(p.lines.iter().any(|l| l.contains("截断")), "要有一行说明截断");
        // 没有 <title> 时用主机名当标题
        assert_eq!(w.title, "x.example");
    }

    /// 坐标 → 行号：顶边留白不算正文、行高 18、滚动起点要加上、超出可见行数返回 None。
    ///
    /// 这个映射一变，鼠标点到的就不是用户看到的那一行 —— 所以按像素卡死。
    #[test]
    fn preview_line_hit_maps_y_to_line_index() {
        let body = draw::Rect { x: 100, y: 200, w: 400, h: 200 };
        assert_eq!(draw::preview_line_at(body, 0, 10, (110.0, 199.0)), None, "正文区上面不是正文");
        assert_eq!(draw::preview_line_at(body, 0, 10, (110.0, 209.0)), Some(0));
        assert_eq!(draw::preview_line_at(body, 0, 10, (110.0, 226.0)), Some(1), "第 18 像素起是下一行");
        assert_eq!(draw::preview_line_at(body, 5, 10, (110.0, 209.0)), Some(5), "滚动起点要算进去");
        assert_eq!(draw::preview_line_at(body, 0, 3, (110.0, 262.0)), None, "超出可见行数");
        assert_eq!(draw::preview_line_at(body, 0, 10, (99.0, 209.0)), None, "行号栏/正文左外侧");
    }

    /// 鼠标点链接：落在链接行就打开（同一条 goto → 加载 → 抓取路径），
    /// 落在非链接行或地址栏则放行给上层（抬窗口）。
    #[test]
    fn clicking_a_link_line_opens_it() {
        let mut d = demo_desktop();
        let (tx, _rx) = mpsc::channel();
        let body_text = "第一行不是链接\n关于我们".to_string();
        show_page(
            &mut d,
            true,
            "https://a.example/".into(),
            "t".into(),
            body_text,
            vec![("关于我们".to_string(), "https://a.example/about".to_string())],
            String::new(),
        );
        let (rect, line, has_status) = d
            .wins
            .iter()
            .find_map(|w| {
                let b = w.browser.as_ref()?;
                let l = b.line_links.first()?.0;
                Some((w.rect, l, !b.status.is_empty()))
            })
            .expect("应有带链接的网页窗口");
        let body = draw::browser_body_rect(rect, has_status);
        assert!(body.h > 0, "正文区高度必须是正的：{body:?}");
        let start = 0usize; // 刚打开的页面滚动在顶部
        let y = (body.y + 8 + line as i32 * 18 + 4) as f32;
        let x = (body.x + 40) as f32;

        // 先确认这条坐标确实落在"有链接的那一行"上
        assert_eq!(draw::preview_line_at(body, start, draw::preview_visible_lines(body), (x, y)), Some(line));

        assert!(click(&mut d, x, y, &tx), "点在链接行上应当被网页窗口吃掉");
        let w = d
            .wins
            .iter()
            .find(|w| w.browser.as_ref().is_some_and(|b| b.current == "https://a.example/about"))
            .expect("点完之后当前地址应变成链接目标");
        assert!(w.browser.as_ref().unwrap().loading, "点链接要进入加载态");
        assert_eq!(w.browser.as_ref().unwrap().url, "https://a.example/about", "地址栏也要跟着变");
        assert!(w.browser.as_ref().unwrap().back.contains(&"https://a.example/".to_string()), "要知道怎么退回去");
    }

    /// 点在正文非链接行 / 地址栏上：不算点链接，交回上层（抬窗口、拖拽都不受影响）。
    #[test]
    fn clicking_plain_text_or_the_address_bar_is_not_a_link_click() {
        let mut d = demo_desktop();
        let (tx, _rx) = mpsc::channel();
        show_page(
            &mut d,
            true,
            "https://a.example/".into(),
            "t".into(),
            "第一行不是链接\n关于我们".to_string(),
            vec![("关于我们".to_string(), "https://a.example/about".to_string())],
            String::new(),
        );
        let (rect, link_line, has_status) = d
            .wins
            .iter()
            .find_map(|w| {
                let b = w.browser.as_ref()?;
                Some((w.rect, b.line_links.first()?.0, !b.status.is_empty()))
            })
            .expect("应有带链接的网页窗口");
        let body = draw::browser_body_rect(rect, has_status);
        let before = d.wins.iter().find_map(|w| w.browser.as_ref().map(|b| b.current.clone())).unwrap();

        // 地址栏（正文区上方）
        assert!(!click(&mut d, (body.x + 40) as f32, (rect.y + 20) as f32, &tx), "点地址栏不是点链接");
        // 非链接的那一行（链接行的前一行）
        if link_line > 0 {
            let y = (body.y + 8 + (link_line - 1) as i32 * 18 + 4) as f32;
            assert!(!click(&mut d, (body.x + 40) as f32, y, &tx), "点纯文字那一行不是点链接");
        }
        let after = d.wins.iter().find_map(|w| w.browser.as_ref().map(|b| b.current.clone())).unwrap();
        assert_eq!(before, after, "没有点中链接就不该换页");
    }
}
