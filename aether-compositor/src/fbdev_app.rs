//! framebuffer 主循环（从 main.rs 拆出，2026-10-24；行为不变）。

// 整个文件只有**一处** `blocks_in_conditions`：鼠标按下链路里控制中心的判定块
// （`} else if { let mut intent = ...; consumed }`）。它必须把"判定"和
// "执行副作用"放在同一处 —— 副作用要改 `spaces`/`drag`/`resize`/`snap_zone`
// 等 8 个循环局部，且增删桌面后同一条 if 链后面的分支不应再跑。
// 提取成函数要传 8 个 `&mut`（触发 too_many_arguments 之后还是得 allow），
// 把整条链塞进 `else {}` 会改动 300 多行缩进。权衡后只在这一处放行。
#![allow(clippy::blocks_in_conditions)]

use super::*;
use crate::app_service::*;

/// 系统内 framebuffer 模式：以屏幕真实分辨率渲染 Essence 桌面。
/// evdev 键盘/鼠标接入（M4）：AI 指令条可输入、Dock/菜单可点击、
/// 窗口可拖拽；Enter 发送指令到 aetherd（离线意图优先），Action 落地为桌面行为。
#[cfg(target_os = "linux")]
pub(crate) fn run_fbdev() -> anyhow::Result<()> {
    tty_log("启动，正在打开 /dev/fb0");
    let mut fb = match fbdev::Fbdev::open() {
        Ok(fb) => fb,
        Err(e) => {
            tty_log(&format!("打开 /dev/fb0 失败: {e}"));
            return Err(e);
        }
    };
    let info = format!("fbdev {}x{} @{}bpp", fb.width, fb.height, fb.bpp);
    println!("aether-compositor: {info}");
    tty_log(&format!("{info} 打开成功，开始渲染"));
    let (w, h) = (fb.width, fb.height);
    let mut buf = vec![0u32; w * h];
    let mut desktop = demo_desktop_sized(w, h);
    let tr = text::TextRenderer::load();
    let mut renderer = draw::Renderer::new(w, h);
    // 用户设置（P3）：从唯一持久分区读入；文件缺失/损坏会回落默认值（见 settings.rs）
    // 用户设置（P3）：从唯一持久分区读入；文件缺失/损坏会回落默认值（见 settings.rs）。
    // 没有设置文件时，默认时区取 `TZ`（镜像可按发行配置定），而不是写死 +8。
    renderer.settings = settings::Settings::load(settings::SETTINGS_PATH, text::tz_offset_min());
    // §5.8 首次启动向导：**只在全新安装时弹**（设置里没记过"已完成"）。
    // 判据与"旧文件缺键视为已完成"的兼容规则合起来，保证升级用户不会被弹窗骚扰。
    renderer.setup = setup::Setup::initial(renderer.settings.setup_done);
    if renderer.setup.open {
        tty_log("首次启动：显示设置向导");
    }
    // Dock 里要显示"已装应用"（见 load_installed_apps）。开机扫一次，
    // 之后由 refresh_apps_throttled 每 ~3 秒重扫 —— 这样"让 AI 装一个应用"之后，
    // Dock 上会自己冒出来，不必重启合成器。
    renderer.installed_apps = load_installed_apps(&apps_root());
    // 商店目录也只在启动时读一次；进页面/点“重新扫描”才会再读。
    // 这样应用商店不是空壳，第一次打开就有内容。
    renderer.store.refresh(&crate::store::catalog_dir(), &apps_root());
    let mut last_apps_scan = Instant::now();
    let (input_tx, input_rx) = mpsc::channel();
    input::spawn(input_tx);
    let (ai_tx, ai_rx) = mpsc::channel::<AiEvent>();
    // Live ISO（有光驱）才显示"安装"Dock 图标
    let live_installer = std::path::Path::new("/dev/sr0").exists();
    let mut installer = Installer::new();

    let start = Instant::now();
    let mut frames: u64 = 0;

    // ---- Wayland 服务端（A2 接线，2026-12-04）----
    //
    // 在这之前 `server::bind` 没有生产调用点，所以"实现了 Wayland"这句话
    // 只对协议层成立：没有任何客户端连得上（没有 socket、也没有指向它的环境变量）。
    //
    // 两件事必须一起做，缺一个都等于没接：
    // 1. 在 `$XDG_RUNTIME_DIR/wayland-0` 上监听（socket 名字是**约定**，不是自选）；
    // 2. 把 `XDG_RUNTIME_DIR` / `WAYLAND_DISPLAY` 放进**本进程环境** ——
    //    终端里启动的客户端继承的是合成器的环境，不是用户的 shell。
    //
    // 失败不阻断启动：桌面照常可用，只是 GUI 客户端连不上。日志要说清是哪一步
    // 失败（"客户端连不上"是最难排查的那种症状）。
    let wayland_srv: Option<crate::wayland::server::WaylandServer> = {
        let path = crate::wayland::server::socket_path();
        match crate::wayland::server::WaylandServer::bind(&path) {
            Ok(s) => {
                std::env::set_var("XDG_RUNTIME_DIR", crate::wayland::server::runtime_dir());
                std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
                tty_log(&format!("Wayland 服务端已监听：{}", path.display()));
                Some(s)
            }
            Err(e) => {
                tty_log(&format!(
                    "Wayland 服务端启动失败（{}）：{e} —— 桌面照常可用，但 GUI 客户端连不上",
                    path.display()
                ));
                None
            }
        }
    };
    // 上次同步到的状态版本号；没变就跳过（`sessions()` 会克隆像素，空闲时不该白拷）
    let mut wayland_rev: u64 = 0;
    // 指针当前落在哪个 Wayland 窗口（连接号, surface id）—— 每帧算一次，
    // 与上一次比较才知道该发 enter 还是 motion（见 `sync_wayland_pointer`）
    let mut wayland_ptr: Option<(u32, u32)> = None;
    // 上一帧的按键状态：用来把 `mouse_down` 这个电平变成按下/松开两个边沿
    let mut wayland_down_prev = false;
    // 键盘焦点在哪（连接号, surface id）。与指针焦点**分开**：鼠标移出窗口
    // 不清键盘焦点 —— 真桌面就是这样，移开鼠标还能继续打字。
    let mut wayland_kbd: Option<(u32, u32)> = None;

    // 输入/UI 状态
    let mut mouse = (w as f32 / 2.0, h as f32 / 2.0);
    let mut mouse_down = false;
    // 本帧待处理的点击（按下-抬起可能同帧到达）
    let mut click_pending = false;
    let mut press_at = (0.0f32, 0.0f32);
    let mut drag: Option<(usize, f32, f32)> = None;
    // 与预览路径同一条吸附门禁：标题栏可能一开始就落在吸附区
    //（设置窗口 y=32..70 正好在 top 区），普通点击不能被当成拖到顶部。
    let mut drag_origin = (0.0f32, 0.0f32);
    let mut drag_moved = false;
    // 标题栏/终端内容按下后原地松手（没有真正拖动）算一次点击，而不是一次拖拽。
    // 否则三键/标题栏上的点击会被 `was_drag` 吃掉 —— 真机上窗口按钮会完全失灵。
    // 这个标志还负责在松手时压掉窗口边缘的缩放判定。
    let mut suppress_edge_on_click_release = false;
    // 缩放中的窗口：(索引, 边, 按下时的原始矩形)
    let mut resize: Option<(usize, Edge, draw::Rect)> = None;
    // 与预览路径同一道门禁：只有在边缘真的移动超过阈值才进入缩放，
    // 否则“按下-原地松手”会让窗口脱离平铺并丢掉最大化恢复状态。
    let mut resize_origin: Option<(f32, f32)> = None;
    let mut resize_moved = false;
    // 终端拖选是否已经开始：和 `drag` 一样是**持续手势**，只在按下时启动，
    // 松手结束 —— 不能拿 `focused_terminal && mouse_down` 当状态，否则终端
    // 窗口的标题栏和关闭按钮会被拖选分支吃掉。
    let mut term_dragging = false;
    let mut snap_zone = layout::Snap::None;

    // §5.4 虚拟桌面。**被停放的窗口不在 `desktop.wins` 里** —— 这是本设计的要点：
    // 输入、绘制、命中测试都只遍历那个向量，所以别的空间的窗口既画不出来也点不到，
    // 不存在「忘了过滤」这种漏洞（详见 `spaces` 模块的注释）。
    let mut spaces: spaces::Spaces<draw::Win> = spaces::Spaces::new();
    let mut toast: Option<(ToastMsg, Instant)> = None;
    let mut ai_input = String::new();
    // 2.4：输入光标 —— 支持在中间插入/删除，不再只能追加（打错一个字要全删重来）
    let mut ai_cursor = textview::TextCursor::default();
    // 2.3：中文输入法（默认关，Ctrl+Space 切换 —— 见 ime 模块头注释）
    let mut ime = ime::Ime::default();
    // P3 设置项「默认启用中文输入法」：启动时按用户偏好打开（否则这个开关就是"点了没用"）
    if renderer.settings.ime_default && !ime.enabled() {
        ime.toggle();
    }
    let mut ai_reply: Option<(String, draw::BubbleKind, Instant)> = None;
    let mut open_menu: Option<usize> = None;
    // L2+ 权限确认：待确认请求 + 用户已输入的回显文本
    let mut confirm: Option<(ConfirmRequest, String)> = None;
    let mut ai_status = draw::AiStatus::Local;
    // 是否在等 AI 回复（指令条显示呼吸动效）
    let mut thinking = false;
    // 音频（提示音 + 音量，批次 K）：**探测一次**，不在循环里反复探测
    // （`refresh()` 会起子进程，每帧调用会把 CPU 吃光）
    let mut audio = audio::Audio::probe();
    // 空闲计时（§3.6）：任何输入都重置它。用 `Instant` 而不是累计秒数 ——
    // 累计秒数在丢帧/挂起后会漂，而"上一次输入是什么时候"永远准确。
    let mut last_input = Instant::now();
    // 当前是否已息屏（避免每帧重复写 sysfs）
    let mut idle_blanked = false;
    // 上一帧耗时（§5.10 HUD）：本帧开始时间减去它就是上一帧的真实耗时
    let mut last_frame_ms = 0.0f32;
    tty_log(&format!(
        "音频：{}（音量 {}%{}）",
        audio.state().label(crate::i18n::is_en()),
        audio.volume_pct(),
        if audio.muted() { "，已静音" } else { "" }
    ));

    // §5.1 撤销栈（栈在主循环里，不进 Desktop：Desktop 的构造点有多处，
    // 而撤销栈只被这一个循环使用）
    let mut undo = UndoStack::new();
    loop {
        let frame_start = Instant::now();
        let t = start.elapsed().as_secs_f32();

        // 终端会话维护（读 PTY / 同步 winsize）—— 每帧一次
        maintain_terminals(&mut desktop, tr.as_ref());

        // Wayland 客户端同步（A2）：状态变了才重取快照，然后把窗口画进桌面。
        // 放在输入之前：本帧到达的输入要能点到这一帧刚出现的窗口。
        if let Some(srv) = wayland_srv.as_ref() {
            if let Some(sessions) = srv.sessions_if_changed(&mut wayland_rev) {
                sync_wayland(&mut desktop, &sessions);
            }
            // 指针转发（A2 后续）：enter/leave/motion + 按键边沿。
            // 放在同步之后：这一帧刚出现的窗口也要能立刻被指到。
            sync_wayland_pointer(
                srv,
                &desktop,
                mouse,
                &mut wayland_ptr,
                mouse_down,
                &mut wayland_down_prev,
                &mut wayland_kbd,
            );
            // 焦点窗口关掉了就必须收回键盘焦点。**这条漏了是灾难**：
            // `wayland_kbd` 还指着一个已经不存在的连接，上面那段分流会把
            // 所有按键发给它 —— 表现为"客户端一关，整个系统打字全失效"，
            // 而且没有任何报错。
            if let Some((kc, ks)) = wayland_kbd {
                let alive = desktop.wins.iter().any(|w| {
                    matches!(w.kind, draw::WinKind::Wayland)
                        && w.wayland
                            .as_ref()
                            .is_some_and(|ws| ws.conn == kc && ws.surface_id == ks)
                });
                if !alive {
                    srv.keyboard_leave(kc);
                    wayland_kbd = None;
                }
            }
        }

        // ---- 1. evdev 输入（drain 本帧积累的全部事件）----
        while let Ok(ev) = input_rx.try_recv() {
            // 任何输入都算"用户还在"（§3.6 息屏）：**先重置计时再处理事件** ——
            // 放后面的话，`continue` 掉的分支（终端按键）就不会重置，
            // 于是"在终端里一直打字"反而会被息屏。
            last_input = Instant::now();
            if idle_blanked {
                // 有输入就立刻亮屏（不等这一帧画完），并**吞掉这一次输入**？
                // 不吞：息屏时用户按的第一个键就是他想按的那个键（吞掉会让人以为键盘失灵）。
                set_fb_blank(false, &mut idle_blanked);
            }
            // §4.1：**一个事件交给谁，只在这一处决定**（顺序即安全决策，见 `key_route`）。
            //
            // 这里曾经把"终端"守卫放在最上面，于是锁屏时按键先落进背后的 shell：
            // 既是锁屏旁路，也让用户按不出解锁密码（安全审计附录 K，高危）。
            let route = key_route(
                renderer.lock.is_locked(),
                renderer.setup.open,
                renderer.palette.open,
                renderer.dns.editing,
                confirm.is_some() || installer.open,
                focused_terminal(&desktop),
            );
            // §2.3：**锁屏时吞掉所有输入** —— 这是「锁屏」的定义。
            // 只处理解锁需要的键，其余（鼠标、快捷键、导航、设置页输入）一律丢弃：
            // 否则锁屏就只是「盖了一层图」，后面的窗口照样能被点到。
            // 放在 match 之前、且排在 DNS 守卫之前：锁着的时候一切输入都归锁屏。
            if matches!(route, KeyRoute::Lock) {
                apply_pointer(&ev, &mut mouse, renderer.settings.mouse_speed_pct as f32 / 100.0, w, h);
                handle_lock_key(&mut renderer.lock, &ev);
                continue;
            }
            // Wayland 键盘（A2 后续）：焦点在客户端窗口里时，按键交给客户端。
            //
            // 顺序必须在锁屏之后：锁着的时候 Wayland 窗口在锁屏"下面"，
            // 谁也不能从锁屏底下收到按键（那是锁屏旁路）。也在向导之前：
            // 向导一开着就该独占键盘。
            //
            // 为什么连语义事件一起吞：一次物理按键会产出 `[Key, Char]` 两条，
            // `Key` 已经转发给客户端了；若 `Char` 继续往下走，在客户端里打
            // "l" 会同时打到后面终端的输入行里 —— 用户看到的是"字打进了两个地方"。
            if let (Some(srv), Some((conn, _))) = (wayland_srv.as_ref(), wayland_kbd) {
                // 输入法接管（2026-12-12）：焦点在客户端窗口里、本机输入法开着、
                // 且**这个客户端确实 enable 了** `zwp_text_input_v3` —— 这时字母
                // 交给输入法，不再发给客户端。
                //
                // 为什么要先确认客户端开了：没有 text_input 对象时我们发出去的
                // 拼音与上屏文本会被静默丢进 `push` 的空槽，而字母又被吞掉了 ——
                // 用户看到的是"在客户端里打字，字全丢了"。宁可退回"字母直接给
                // 客户端"（英文字符照样打得出来，只是没有中文）。
                let ti = ime.enabled() && srv.text_input_enabled(conn);
                let m = input::mods();
                // 带 Ctrl/Alt/Super 的是快捷键，不能当字符收走（Ctrl+C 必须到客户端）
                let plain = !m.ctrl && !m.alt && !m.meta;
                match &ev {
                    input::UiEvent::Key { code, pressed } => {
                        let composing = ime.composing();
                        let take = ti
                            && plain
                            && (input::ime_typing_key(*code)
                                || (composing && input::IME_EDIT_KEYS.contains(code)));
                        // 吞就按下和抬起一起吞：只吞按下会让客户端收到一个
                        // 没有配对按下的 key-up（GTK 会把它当成丢键状态）
                        if !take {
                            srv.keyboard_key(conn, *code, *pressed);
                        }
                        continue;
                    }
                    // Ctrl+Space 在 evdev 侧落成 NUL —— 中英切换。焦点在客户端
                    // 窗口里**也必须能切**：否则想在客户端里打中文，得先把焦点
                    // 挪回桌面切一下再点回来（把客户端当只会打英文的窗口）。
                    input::UiEvent::Char('\0') => {
                        ime.toggle();
                        push_toast(&mut toast, &mut renderer.notifs, if ime.enabled() { toast_msg("中文输入：开", "Chinese IME: on") } else { toast_msg("中文输入：关", "Chinese IME: off") }, notifications::Kind::Info);
                        continue;
                    }
                    // 字符：唯一漏斗（`ime_char`）—— 拼字 → preedit，上屏 → commit
                    input::UiEvent::Char(c) if ti => {
                        if let Some(text) = ime_char(&mut ime, *c) {
                            srv.text_input_commit(conn, &text);
                        } else {
                            let buf = ime.buffer().to_string();
                            srv.text_input_preedit(conn, &buf, buf.len() as u32);
                        }
                        continue;
                    }
                    // 拼字中按回车 = 选当前候选上屏（与桌面输入框同语义）。
                    // 不拼字时回车**必须回到下面的正常流程**（客户端要回车键）。
                    input::UiEvent::Enter if ti && ime.composing() => {
                        if let Some(text) = ime.commit() {
                            srv.text_input_commit(conn, &text);
                        }
                        continue;
                    }
                    // 拼字中退格 = 删一个拼音字母（客户端不该看到删除）
                    input::UiEvent::Backspace if ti && ime.composing() => {
                        ime.backspace();
                        let buf = ime.buffer().to_string();
                        srv.text_input_preedit(conn, &buf, buf.len() as u32);
                        continue;
                    }
                    // 拼字中 Esc = 撤掉这半截拼音（**不上屏**，也不发 key）
                    input::UiEvent::Escape if ti && ime.composing() => {
                        ime.cancel();
                        srv.text_input_preedit(conn, "", 0);
                        continue;
                    }
                    // Super / 布局键是**合成器自己的全局快捷键**，不吞：虚拟桌面
                    // 切换、分屏在客户端窗口里也必须能用。（副作用：客户端也会
                    // 收到这一下 Super+数字，多为一套工具包不产生字符的修饰组合。）
                    input::UiEvent::Super(_, _) | input::UiEvent::LayoutKey(_) => {}
                    input::UiEvent::Char(_)
                    | input::UiEvent::Enter
                    | input::UiEvent::Backspace
                    | input::UiEvent::Escape
                    | input::UiEvent::Ctrl(_, _)
                    | input::UiEvent::Nav(_) => continue,
                    _ => {}
                }
            }
            // §5.8 首次启动向导：**优先级高于命令面板与 DNS 编辑** ——
            // 开机第一次进来时它是当前唯一该做的事，别的浮层不该抢键。
            if matches!(route, KeyRoute::Setup) {
                // 键盘与鼠标**共用同一个动作应用函数**（`apply_setup_action`）——
                // 否则"按 1 选语言"与"点语言按钮"会各写一份，两份迟早分叉。
                // 向导打开时也必须更新光标位置（否则只有一个鼠标的用户永远出不去：向导只吃 Char/Enter/Escape）
                apply_pointer(&ev, &mut mouse, renderer.settings.mouse_speed_pct as f32 / 100.0, w, h);
                let act = match &ev {
                    input::UiEvent::Char(c) => setup::handle_key(renderer.setup.step, *c),
                    input::UiEvent::Enter => setup::Action::Next,
                    input::UiEvent::Escape => setup::Action::SkipAll,
                    // §5.8：**向导的按钮也能点** —— 命中区由 draw_setup 登记进 setup_hits，
                    // 动作经 setup::action_at 从 options 那张表取出（与按键同源，不分叉）。
                    // 用 MouseUp 而不是 MouseDown：与下文"按下-抬起 = 一次点击"的约定一致（拖出去不算点击）。
// 缺了这条：光标能移动（apply_pointer 已修），但点"中文/English"没反应 ——
// 因为 KeyRoute::Setup 分支在下面那段点击处理**之前**就 continue 了。
                    input::UiEvent::MouseUp => renderer
                        .setup_hit(mouse.0, mouse.1)
                        .map_or(setup::Action::None, |idx| setup::action_at(renderer.setup.step, idx)),
                    _ => setup::Action::None,
                };
                let mark_done = apply_setup_action(act, &mut renderer, &ai_tx, &mut toast);
                if mark_done {
                    save_setup_done(&mut renderer, &mut toast);
                }
                continue;
            }
            // §5.5：命令面板是**模态**的 —— 打开期间所有按键都归它，
            // 未识别的键也**吞掉**（否则 Ctrl+K 打开面板后按 w 会把背后的窗口关掉）。
            //
            // 但**指针事件要放行**：`palette_hit` 与"点面板外关闭"都在 MouseUp
            // 分支里，若这里连 MouseUp 也 `continue`，面板就永远点不到也点不关。
            // MouseMove 也必须放行，否则面板一开鼠标就冻住。Wheel 仍归面板吞掉。
            if matches!(route, KeyRoute::Palette) && !palette_pointer_passthrough(&ev) {
                // 不归面板的事件必须**保持面板打开并吞掉**。以前 `palette_key_of`
                // 把未识别事件兜底成 Escape，于是鼠标移动/按下、Shift、F1 都会关面板。
                if let Some(key) = palette_key_of(&ev) {
                    match crate::palette::handle_key(&mut renderer.palette, &key) {
                        crate::palette::PaletteAction::Run(target) => {
                            // 先关面板再执行：执行可能开窗口/切页，留着面板会挡住结果
                            renderer.palette.close();
                            run_palette_target(&mut desktop, &mut renderer, target, &mut toast);
                        }
                        crate::palette::PaletteAction::Close => renderer.palette.close(),
                        crate::palette::PaletteAction::FetchUrl(url) => {
                            // 先关面板：抓取要等网络（最长 15 秒），面板留着会像个卡死的框
                            renderer.palette.close();
                            // 走 `app_browser::open_url`（而不是直接 fetch_page）：
                            // 它负责建窗口、初始化地址栏、把"想去的地址"立刻显示出来，
                            // 否则抓回来之前用户看到的是一片空白，还以为回车没生效。
                            if let Some(t) = crate::app_browser::open_url(&mut desktop, ai_tx.clone(), url) {
                                toast = Some((t, std::time::Instant::now()));
                            }
                        }
                        // Handled / Ignored 都是"吞掉"
                        _ => {}
                    }
                }
                continue;
            }
            // §2.4：设置页正在编辑 DNS 时，**键盘事件先给输入框**。
            // 放在 match 之前而不是改 4 个分支（Char/Backspace/Escape/Enter）：
            // 改 4 处就有 4 处出错机会，守卫只有一处。
            // **只拦键盘** —— 鼠标等事件继续走下面的匹配，否则编辑态下界面会僵住。
            if matches!(route, KeyRoute::Dns) && handle_dns_key(&mut renderer.dns, &ev, &ai_tx) {
                continue;
            }

            // 网页窗口是活动窗口时，`Ctrl+L` / 地址栏输入 / `←→` 后退前进 / `F5` 刷新
            // 归浏览器。放在终端之前：网页窗口里没有 shell，这些键不该漏给终端。
            if crate::app_browser::handle_key(&mut desktop, &ev, &ai_tx) {
                continue;
            }

            // 终端拿到焦点时按键归 shell（否则 Ctrl+C 会被当成关窗、方向键会去翻文件列表）。
            // 放在这里（而不是最前面）：模态浮层与编辑态都该优先于它 ——
            // 原来在最前面时，锁屏 / 向导 / 命令面板 / DNS 输入框都被终端抢了键。
            if matches!(route, KeyRoute::Terminal) {
                if let Some(k) = term_key_from_ui(&ev) {
                    if feed_terminal(&mut desktop, k, &mut ime) {
                        continue;
                    }
                }
            }

            match ev {
                input::UiEvent::MouseMove { dx, dy } => {
                    // 位移在事件流里累积，不受渲染帧率影响。
                    //
                    // 倍率原来是**硬编码 ×2**（早期在 QEMU 里嫌 PS/2 相对计数偏小加的），
                    // 结果在 VMware 与真机上灵敏度过高（用户实测反馈）。现改为 **1:1 默认**，
                    // 倍数交给用户设置（设置中心 → 输入 → 鼠标速度）。
                    let spd = renderer.settings.mouse_speed_pct as f32 / 100.0;
                    mouse.0 = (mouse.0 + dx as f32 * spd).clamp(0.0, (w - 1) as f32);
                    mouse.1 = (mouse.1 + dy as f32 * spd).clamp(0.0, (h - 1) as f32);
                }
                // 绝对指针（USB 手写板）：按设备量程线性映射到屏幕像素。
                // 量程退化（max<=min）直接忽略 —— 不做除零。
                input::UiEvent::MouseAbs { x, y, min_x, max_x, min_y, max_y } => {
                    let span_x = (max_x - min_x) as f32;
                    let span_y = (max_y - min_y) as f32;
                    if span_x > 0.0 && span_y > 0.0 {
                        mouse.0 = ((x - min_x) as f32 / span_x * (w - 1) as f32)
                            .clamp(0.0, (w - 1) as f32);
                        mouse.1 = ((y - min_y) as f32 / span_y * (h - 1) as f32)
                            .clamp(0.0, (h - 1) as f32);
                    }
                }
                input::UiEvent::MouseDown => {
                    mouse_down = true;
                    // 记录按下点：松手若已离开这个点太远，就不是一次点击，
                    // 不能拿松手坐标去命中 Dock/菜单/窗口三键（拖到别处会误触）。
                    press_at = (mouse.0, mouse.1);
                }
                input::UiEvent::Wheel { dy } => {
                    // Wayland 客户端滚动（A2 后续）：指针正停在某个客户端窗口上时，
                    // 滚轮归它 —— 一格 = 10（协议约定），正值向下。
                    if let (Some(srv), Some((conn, _))) = (wayland_srv.as_ref(), wayland_ptr) {
                        srv.pointer_axis(conn, 0, dy as f32 * 10.0);
                    }
                    // P1：滚轮此前**完全没有映射**（长列表只能一页页翻）。
                    // 归"当前活动窗口"的内容：文件网格滚动。
                    //
                    // `visible = 1`：滚轮可以一路滚到列表末尾，真实可见区间由状态条显示
                    // （"1–8 / 76"）。这里刻意**不复制一份网格页大小的算法**——那会与
                    // draw.rs 的布局常量各算一套、迟早漂移。
                    // 控制中心开着时**先滚它**（面板是覆盖层）；否则走原来的文件网格。
                    if renderer.control_open {
                        let max = (renderer.control_content_h - renderer.control_panel.h).max(0);
                        renderer.control_scroll = (renderer.control_scroll
                            - dy * widgets::WHEEL_LINES as i32 * draw::theme::size::px(20))
                            .clamp(0, max);
                    } else {
                        let active_win = desktop.wins.get(desktop.active);
                        let pointer_over_active = active_win
                            .map(|w| !is_minimized(w) && w.rect.contains(mouse.0, mouse.1))
                            .unwrap_or(false);
                        let active_is_settings = pointer_over_active
                            && active_win
                                .map(|x| matches!(&x.kind, crate::draw::WinKind::Settings))
                                .unwrap_or(false);
                        if active_is_settings {
                            let viewport_h = active_win
                                .map(|w| (w.rect.h - draw::theme::metric::TITLE_H - 2).max(0))
                                .unwrap_or(0);
                            let max_scroll = (renderer.settings_content_h - viewport_h).max(0);
                            renderer.settings_scroll = (renderer.settings_scroll
                                - dy * widgets::WHEEL_LINES as i32 * draw::theme::size::px(16))
                                .clamp(0, max_scroll);
                        } else if pointer_over_active
                            && active_win
                                .map(|x| matches!(&x.kind, crate::draw::WinKind::Preview))
                                .unwrap_or(false)
                        {
                            // 预览正文：滚轮按行滚动（PageUp/Down 之外的第二条路）
                            if let Some((scroll, total, visible)) = focused_preview(&mut desktop) {
                                scroll.clamp(total, visible);
                                scroll.line(
                                    -(dy as isize) * widgets::WHEEL_LINES as isize,
                                    total,
                                    visible,
                                );
                            }
                        } else {
                            let active_is_files = pointer_over_active
                                && active_win
                                    .map(|x| matches!(&x.kind, crate::draw::WinKind::Files))
                                    .unwrap_or(false);
                            if active_is_files {
                                desktop.scroll = widgets::scroll_apply(
                                    desktop.scroll,
                                    dy,
                                    desktop.entries.len(),
                                    1,
                                    widgets::WHEEL_LINES,
                                );
                            }
                        }
                    }
                }
                input::UiEvent::MouseUp => {
                    mouse_down = false;
                    // 终端拖选结束：如果指针已经移出终端正文，松手时不能再按边缘缩放。
                    // 这个标记必须在这里（按下时设置的标记活不到松手，见下面）。
                    if term_dragging {
                        suppress_edge_on_click_release = true;
                    }
                    term_dragging = false;
                let had_drag = drag.is_some();
                // 只有**真的移动过**才算拖拽；按下即松手要留给三键/标题栏点击。
                // 没有起拖的普通按压也要求松手点别离按下点太远：
                // 从桌面空白拖到 Dock 再松手不能当成点了 Dock。
                let press_moved =
                    (mouse.0 - press_at.0).abs() + (mouse.1 - press_at.1).abs() > 4.0;
                let was_drag =
                    drag_counts_as_gesture(had_drag, drag_moved) || press_moved;
                if had_drag && !drag_moved {
                    suppress_edge_on_click_release = true;
                }
                if let Some((i, _, _)) = drag.take() {
                    if drag_moved && snap_zone != layout::Snap::None {
                        if let Some(win) = desktop.wins.get_mut(i) {
                            win.target = Some(layout::rect(snap_zone, layout::work_area(w, h)));
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg_lang(|l| snap_zone.label_in(l).to_string()), notifications::Kind::Info);
                        }
                    }
                }
                    drag_moved = false;
                    snap_zone = layout::Snap::None;
                    // 非拖拽的按下-抬起 = 一次点击。QMP/真机都可能把 down+up
                    // 打进同一批事件，在帧间锁存，否则快速点击会被吞掉。
                    if !was_drag {
                        // §5.8 鼠标点选：向导（若开着）是模态的，点击先归它 ——
                        // 与键盘的 `KeyRoute::Setup` 同序。走的是与键盘**同一个**
                        // `apply_setup_action`，所以"按 1 选语言"与"点语言按钮"不会分叉。
                        let wizard_action = if renderer.setup.open {
                            renderer
                                .setup_hit(mouse.0, mouse.1)
                                .and_then(|i| crate::setup::options(renderer.setup.step).get(i).map(|o| o.2))
                        } else {
                            None
                        };
                        if let Some(act) = wizard_action {
                            let mark_done =
                                apply_setup_action(act, &mut renderer, &ai_tx, &mut toast);
                            if mark_done {
                                save_setup_done(&mut renderer, &mut toast);
                            }
                        } else if renderer.setup.open {
                            // 向导开着但点的是别处：**吞掉**这次点击（模态语义），
                            // 不让它穿透到背后的窗口
                        } else if let Some(item) = renderer.palette_hit(mouse.0, mouse.1) {
                            // 与键盘的守卫顺序同一道理（`KeyRoute::Palette`）：
                            // 面板吃到就不置 `click_pending`，否则点击会穿透到背后的窗口。
                            if let Some(target) = renderer.palette.activate_item(item) {
                                // 与键盘回车**完全同一条路**：先关面板再执行
                                renderer.palette.close();
                                run_palette_target(&mut desktop, &mut renderer, target, &mut toast);
                            }
                        } else if renderer.palette.open {
                            // 命令面板是模态覆盖层：点面板外只关闭它，不把点击漏给底层窗口。
                            // 否则点一下空白处会顺手抬升/拖动背后的窗口，面板却还开着。
                            renderer.palette.close();
                        } else {
                            click_pending = true;
                        }
                    }
                }
                input::UiEvent::Super(c, shift) => {
                    // §4.1：**判断交给纯函数**（`input::super_intent`），这里只执行结果。
                    //
                    // 为什么这样分：这个分支历史上出过三次问题（审计附录 K / O / P），
                    // 三次的共同点都是"判断写在执行里" —— 无条件调用、写死常量、顺序放错。
                    // 抽成纯函数之后：那些状态组合都被单元测试钉住；
                    // 执行侧也**不再有机会塞进一句无条件调用**（没有条件可塞了）。
                    match input::super_intent(c, shift, spaces.count()) {
                        // 锁屏：最高优先级（顺序由 `super_intent` 的测试守着）
                        input::SuperIntent::Lock => {
                            // 锁屏会吞掉后续鼠标事件；必须结束当前手势，
                            // 否则解锁后第一次按下会拿旧起点把窗口瞬移。
                            drag = None;
                            resize = None;
                            drag_moved = false;
                            term_dragging = false;
                            snap_zone = layout::Snap::None;
                            renderer.lock.lock();
                            tty_log("屏幕已锁定（Super+L）");
                        }
                        // 把当前窗口搬到第 N 个桌面
                        input::SuperIntent::MoveToSpace(i) => {
                            // 窗口数组变了：拖拽与吸附预览必须一起清掉
                            //（那些状态属于上一个空间的窗口 —— 与关窗同一类问题）
                            if spaces.move_active(i, &mut desktop.wins, &mut desktop.active) {
                                // 搬走窗口后 active 可能落到一个已最小化的窗口
                                focus_topmost_visible(&mut desktop);
                                let active = desktop.active;
                                activate_window(&mut desktop, active);
                                drag = None;
                                resize = None;
                                drag_moved = false;
                                term_dragging = false;
                                snap_zone = layout::Snap::None;
                                push_toast(
                                    &mut toast,
                                    &mut renderer.notifs,
                                        toast_msg_1("已移到桌面 {}", "Moved to desktop {}", i + 1),
                                    notifications::Kind::Info,
                                );
                            } else {
                                push_toast(
                                    &mut toast,
                                    &mut renderer.notifs,
                                        toast_msg("没有可移动的窗口", "No window to move"),
                                    notifications::Kind::Info,
                                );
                            }
                        }
                        // 切到第 N 个桌面
                        input::SuperIntent::SwitchSpace(i) => {
                            if spaces.switch(i, &mut desktop.wins, &mut desktop.active) {
                                // 撤销栈是全局的：先同步当前桌面号，之后压入的每一步
                                // 才会带上正确的归属章，Ctrl+Z 也不会跨桌面乱套。
                                undo.current_space = spaces.current();
                                // 切回来时若焦点窗口还最小化着，焦点交给可见窗口，
                                // 否则键盘会继续送进幕后（用户以为卡死）。
                                focus_topmost_visible(&mut desktop);
                                let active = desktop.active;
                                activate_window(&mut desktop, active);
                                drag = None;
                                resize = None;
                                drag_moved = false;
                                term_dragging = false;
                                snap_zone = layout::Snap::None;
                                // 自检：切完之后"当前空间那一格必须是空的"（不变量）。
                                // 只在调试构建里查，代价为零；真出问题时能立刻指出是哪一步破坏的。
                                debug_assert!(spaces.invariant_holds(), "虚拟桌面不变量被破坏");
                                // 提示带上"第几个/共几个 + 这个桌面上有几个窗口"——
                                // 只说"切过去了"信息太少，用户会想知道自己到了哪儿、那儿有什么
                                push_toast(
                                    &mut toast,
                                    &mut renderer.notifs,
                                    // 两种语言各写一次（`ToastMsg::new` 不做翻译，只把两份都留着）
                                    ToastMsg::new(
                                        format!(
                                            "桌面 {}/{} · {} 个窗口",
                                            spaces.current() + 1,
                                            spaces.count(),
                                            spaces.len_of(spaces.current(), desktop.wins.len()),
                                        ),
                                        format!(
                                            "Desktop {}/{} · {} windows",
                                            spaces.current() + 1,
                                            spaces.count(),
                                            spaces.len_of(spaces.current(), desktop.wins.len()),
                                        ),
                                    ),
                                    notifications::Kind::Info,
                                );
                            }
                        }
                        // 其余 Super 组合键：**明确忽略** —— 兜底的作用就在这里，
                        // 但输入层已保证它们不会漏成普通字符（不会退回成 `Char`）
                        input::SuperIntent::Ignore => {}
                    }
                }
                input::UiEvent::Func(n) => {
                    // 编辑态里功能键不做事：F2 再按一次会"把正在改的名字重置成原名"，
                    // 那是丢用户输入的行为。先让它无效。
                    if files_edit_active(&desktop) {
                        continue;
                    }
                    match n {
                        // F2：重命名选中项
                        2 => {
                            if files_active(&desktop) {
                                // 进编辑框前把指令条留下的半截拼音丢掉 ——
                                // 否则用户一按 F2 就看见标题后面挂着一串不是自己刚打的字母
                                ime.cancel();
                                if let Some(msg) = begin_rename(&mut desktop) {
                                    push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                                }
                            }
                        }
                        // F5：以磁盘为准重读当前目录（外部程序改过文件之后用得上）
                        //
                        // 守卫写在模式上而不是内层 `if`：非文件窗口的 F5 什么都不该做，
                        // 而"什么都不做"不该和"刷新成功"共用一个分支头。
                        5 if files_active(&desktop) => {
                            refresh_current_dir(&mut desktop);
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                toast_msg("已刷新", "Refreshed"),
                                notifications::Kind::Info,
                            );
                        }
                        _ => {}
                    }
                }
                input::UiEvent::Char(c) => {
                    // A5 收尾：文件窗口的编辑框**独占**字符。否则在这里打的字
                    // 会进入 AI 指令条，回车就把它发给模型了 —— 用户以为在改名。
                    tidy_file_edit(&mut desktop);
                    if files_edit_active(&desktop) {
                        if !c.is_control() {
                            // 中文文件名是常态：这一格必须走 IME（以前字母会原样
                            // 进名字框、候选框也不出现，等于中文名根本打不出来）。
                            if let Some(text) = ime_char(&mut ime, c) {
                                if let Some(edit) = desktop.files_edit.as_mut() {
                                    // 120 是屏幕上一行放得下的量级；一次上屏可能
                                    // 是整词，所以按剩余额度逐字截，不是"能塞就全塞"
                                    let mut room =
                                        NAME_MAX.saturating_sub(edit.text.chars().count());
                                    for ch in text.chars() {
                                        if room == 0 {
                                            break;
                                        }
                                        // 在**光标处**插入（不是追加）：F2 之后用户
                                        // 常要在原名的中间改一个错字
                                        edit.caret.insert(&mut edit.text, ch);
                                        room -= 1;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    // Ctrl+Space 在 evdev 侧通常落成 NUL —— 用它当中英切换键。
                    // 换成显式的 UiEvent 变体更好，但那要改 input.rs 的采集层；
                    // 这里特判的代价小得多，且行为可预期。
                    if c == '\0' {
                        ime.toggle();
                        push_toast(&mut toast, &mut renderer.notifs, if ime.enabled() { toast_msg("中文输入：开", "Chinese IME: on") } else { toast_msg("中文输入：关", "Chinese IME: off") }, notifications::Kind::Info);
                    } else if let Some((req, echo)) = confirm.as_mut() {
                        // 确认弹窗独占键盘：L3 的回显输入写进弹窗而不是指令条
                        if req.echo_required.is_some() {
                            echo.push(c);
                        }
                    } else if renderer.pass_form.editing() {
                        // §2.3：口令框正在编辑 —— 字符进**当前聚焦的框**，不进 AI 指令条。
                        // 吃不吃 IME 由 `TextField::Pass.takes_ime()` 一处决定（现在为假：
                        // 拼字会把口令变成屏幕上的拼音串与候选词）。写成判断而不是注释，
                        // 是为了让"改成吃 IME"只需要改那一个谓词，而不是满事件循环找分支。
                        if TextField::Pass.takes_ime() {
                            if let Some(text) = ime_char(&mut ime, c) {
                                for ch in text.chars() {
                                    renderer.pass_form.focused().insert(ch);
                                }
                                renderer.pass_form.feedback = None;
                            }
                        } else if renderer.pass_form.focused().insert(c) {
                            renderer.pass_form.feedback = None;
                        }
                    } else if renderer.audit_editing {
                        // §5.2：搜索框正在编辑 —— 字符进搜索词，**不进 AI 指令条**
                        //（以前的后果会是：想搜一条审计记录，结果把词发给了 AI）。
                        // 2026-12-11 接通 IME：工具名是 ASCII，但参数与结论里有中文，
                        // 想按中文搜就得能打出中文。
                        if let Some(text) = ime_char(&mut ime, c) {
                            let room = 200usize.saturating_sub(renderer.audit_query.chars().count());
                            renderer.audit_query.extend(text.chars().take(room));
                        }
                    } else if !installer.open {
                        // 向导打开时键盘让位给向导，字符不进指令条。
                        // IME 拼字中：数字 1-6 选候选、空格提交首个、标点先上屏拼音；
                        // 其余走正常流程。三处输入框共用同一个漏斗（`ime_char`）。
                        if let Some(text) = ime_char(&mut ime, c) {
                            push_str(&mut ai_input, &mut ai_cursor, &text);
                        }
                    }
                }
                input::UiEvent::Backspace => {
                    // A5 收尾：编辑框优先吃掉退格（与口令框同一条规矩）
                    tidy_file_edit(&mut desktop);
                    if files_edit_active(&desktop) {
                        // 拼字中先删拼音串（否则删的是名字里的字，拼音还在）
                        if ime.backspace() {
                            continue;
                        }
                        if let Some(edit) = desktop.files_edit.as_mut() {
                            edit.caret.backspace(&mut edit.text);
                        }
                        continue;
                    }
                    // §2.3：口令框优先吃掉退格（`continue` 回到事件循环，不再落到下面的分支）
                    if renderer.pass_form.editing() {
                        renderer.pass_form.focused().backspace();
                        renderer.pass_form.feedback = None;
                        continue;
                    }
                    match confirm.as_mut() {
                        Some((_, echo)) => {
                            echo.pop();
                        }
                        None => {
                            if renderer.audit_editing {
                                // §5.2：搜索框编辑时，退格删搜索词（不是 AI 指令条）
                                if !ime.backspace() {
                                    renderer.audit_query.pop();
                                }
                            } else if !ime.backspace() {
                                // IME 正在拼字时，退格删拼音串而不是正文
                                ai_cursor.backspace(&mut ai_input);
                            }
                        }
                    }
                }
                input::UiEvent::Escape => {
                    // A5 收尾：编辑框的 Esc = 取消。**先于**别的浮层处理 ——
                    // 正在改名时按 Esc，用户要取消的是改名，不是顺手把确认卡片拒了。
                    tidy_file_edit(&mut desktop);
                    if files_edit_active(&desktop) {
                        // 拼字中：Esc 先撤销这一串拼音（与主流输入法一致），
                        // 别顺手把整个改名框关掉、刚改的字一起丢
                        if ime.composing() {
                            ime.cancel();
                            continue;
                        }
                        cancel_file_edit(&mut desktop);
                        continue;
                    }
                    // §5.2：搜索框编辑时，Esc **先清搜索词**；已经是空的才退出编辑态
                    //（与主流搜索框一致：一次 Esc 清词、再一次退出）
                    if renderer.audit_editing {
                        if ime.composing() {
                            ime.cancel();
                        } else if renderer.audit_query.is_empty() {
                            renderer.audit_editing = false;
                        } else {
                            renderer.audit_query.clear();
                        }
                        continue;
                    }
                    // 控制中心（P4）：Esc 一律先关它（浮层的常规语义）
                    renderer.control_open = false;
                    // IME 拼字中：Esc 先取消拼字（与主流输入法一致），
                    // 而不是顺手把确认弹窗也拒了
                    if ime.composing() {
                        ime.cancel();
                    } else {
                    open_menu = None;
                    if let Some((req, _)) = confirm.take() {
                        // 拒绝路径：回传服务端撤销令牌并落审计（P1-9）。
                        // 只改本地状态是不够的——令牌会在服务端继续存活到过期，
                        // 且"用户拒绝过"不会留下任何痕迹。
                        tty_log(&format!("权限确认被拒绝: {}", req.tool));
                        cancel_confirm(&req.token);
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("已拒绝「{}」", "Denied 「{}」", req.tool), notifications::Kind::Err);
                    } else if installer.open && !installer.running {
                        installer.open = false;
                    } else if desktop.sel.count() > 1 {
                        // §5.12：多选时 Esc 取消选择。放在确认卡**之后** ——
                        // 卡片是模态的，Esc 在它上面必须先是"拒绝"。
                        desktop.sel.clear();
                    }
                    }
                }
                input::UiEvent::LayoutKey(n) => {
                    // `layout::for_key` 是**纯函数**（有单测）：越界/0 都不 panic，
                    // 且与 `Layout::ALL` 同源 —— 见它的注释（批次 AP-1）
                    let lay = layout::for_key(n);
                    // 键盘与菜单、AI 一样记撤销步：不能只有某个入口改布局可撤销。
                    if record_layout_change(&mut undo, &desktop, lay) {
                        if let Some(msg) = set_layout(&mut desktop, lay) {
                            // 切布局会重排窗口目标；正在拖拽/缩放的手势必须结束
                            drag = None;
                            resize = None;
                            drag_moved = false;
                            snap_zone = layout::Snap::None;
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                }
                input::UiEvent::Ctrl(c, shift) => {
                    // A5 收尾：`Ctrl+Shift+N` 新建文件夹。放在最前面，且只在
                    // 文件管理器的活动窗口上生效（终端里的 Ctrl+N 是"下一个历史"）。
                    if c == 'n' && shift && files_active(&desktop) {
                        // 与 F2 同理：别把指令条里没上屏的拼音带进新名字
                        ime.cancel();
                        begin_new_folder(&mut desktop);
                        continue;
                    }
                    // A5：文件管理器的复制/剪切/粘贴。**必须在其它 Ctrl 处理之前**，
                    // 且只在活动窗口是文件管理器时接管（`file_clip_key` 自己判断）——
                    // 否则终端里的 Ctrl+C（中断）会被抢走。
                    if let Some(msg) = crate::app_clip::file_clip_key(&mut desktop, c, shift, &ai_tx) {
                        push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        continue;
                    }
                    // §5.12 多选：`Ctrl+A` 全选当前目录。**只在文件管理器上生效** ——
                    // 在 AI 指令条或终端里按 Ctrl+A 不该悄悄选中一堆文件。
                    if matches!(ctrl_intent(c, shift), CtrlIntent::SelectAll) {
                        if files_active(&desktop) {
                            desktop.sel.select_all(desktop.entries.len());
                            let n = desktop.sel.count();
                            if n > 0 {
                                push_toast(
                                    &mut toast,
                                    &mut renderer.notifs,
                                    toast_msg_1("已选 {} 项", "Selected {} items", n),
                                    notifications::Kind::Info,
                                );
                            }
                        }
                        continue;
                    }
                    // §5.1 撤销：`Ctrl+Z` 在这里直接处理（不进 `apply_ctrl` ——
                    // 撤销要访问撤销栈，而 `apply_ctrl` 的签名里没有它）
                    if c == 'z' && !shift {
                        // 撤销可能增删/重排窗口：先放弃当前手势，避免失效下标
                        drag = None;
                        resize = None;
                        drag_moved = false;
                        term_dragging = false;
                        snap_zone = layout::Snap::None;
                        if let Some(msg) = undo_last(&mut desktop, &mut undo) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                        continue;
                    }
                    // §5.5 命令面板：`Ctrl+K`。
                    // 打开时**快照**三个来源（应用 / 设置页 / 当前目录条目）：
                    // 面板开着的时候文件列表变了，也不该让候选在脚下变动。
                    if c == 'k' && !shift {
                        // 面板是模态覆盖层：打开时结束当前手势，避免鼠标还在拖窗口
                        drag = None;
                        resize = None;
                        drag_moved = false;
                        term_dragging = false;
                        snap_zone = layout::Snap::None;
                        let items = palette_items(&desktop);
                        renderer.palette.open_with(items);
                        continue;
                    }
                    // 关窗会改动窗口数组：拖拽状态必须一起清掉（P2-3 同类越界）。
                    // **"哪个键会关窗"由 `ctrl_intent` 定义**（与 `apply_ctrl` 同源）——
                    // 原来是手抄的 `!shift && c == 'w'`，两处会各自漂移。
                    let intent = ctrl_intent(c, shift);
                    // 粘贴先给**正在编辑的那一格**：名字框 / 审计搜索框。
                    // 以前 Ctrl+Shift+V 只弹一句"已粘贴 N 个字符"，字其实没进任何输入框
                    // （`apply_ctrl` 拿不到这些字段，只能改一下剪贴板再报个数）。
                    if matches!(intent, CtrlIntent::Paste) {
                        tidy_file_edit(&mut desktop);
                        if files_edit_active(&desktop) {
                            if let Some(msg) = paste_into_file_edit(&mut desktop) {
                                push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                            }
                            continue;
                        }
                        if renderer.audit_editing {
                            // 审计搜索框：换行折成空格，卡在 200 字符（搜索词不是正文）
                            let text = desktop.clipboard.replace(['\r', '\n'], " ");
                            let text = text.trim();
                            if !text.is_empty() {
                                let room = 200usize.saturating_sub(renderer.audit_query.chars().count());
                                renderer.audit_query.extend(text.chars().take(room));
                            }
                            continue;
                        }
                    }
                    let closed = matches!(intent, CtrlIntent::CloseWindow);
                    match apply_ctrl(&mut desktop, c, shift) {
                        CtrlOutcome::Closed { at, message, win } => {
                            // 关窗改动了窗口数组：拖拽/缩放/吸附预览必须清掉
                            drag = None;
                            resize = None;
                            drag_moved = false;
                            snap_zone = layout::Snap::None;
                            // §5.1：窗口进"最近关闭"托盘（**不释放**），并记一步可撤销。
                            // 托盘满时最旧的那个被丢 —— 它那一步撤销会如实报"无法撤销"。
                            let title = win.title.clone();
                            let id = win.id;
                            let _ = undo.keep_closed(*win);
                            undo.push(UndoStep::ClosedWindow { at, id, title });
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                message,
                                notifications::Kind::Info,
                            );
                        }
                        CtrlOutcome::Message(msg) => {
                            if closed {
                                drag = None;
                                resize = None;
                                drag_moved = false;
                                snap_zone = layout::Snap::None;
                            }
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                        CtrlOutcome::Nothing => {}
                    }
                }
                input::UiEvent::Nav(n) => {
                    // A5：编辑框在编辑时**独占**方向键/Home/End/Delete。
                    // 不吞的话按 ← 会去翻文件列表，而光标/index 不来 —— 两件事同时动，
                    // 用户以为自己在移动光标。没列出来的 Nav（Tab/上下）一并吞掉。
                    tidy_file_edit(&mut desktop);
                    if files_edit_active(&desktop) {
                        // 拼字中：上下键选候选（与指令条同一条规矩），
                        // 不能拿去移动名字框里的光标 —— 那两件事同时动会很怪
                        if ime.composing() {
                            match n {
                                input::NavKey::Up => {
                                    ime.move_selection(-1);
                                    continue;
                                }
                                input::NavKey::Down => {
                                    ime.move_selection(1);
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        if let Some(edit) = desktop.files_edit.as_mut() {
                            let len = edit.text.chars().count();
                            match n {
                                input::NavKey::Left => edit.caret.left(),
                                input::NavKey::Right => edit.caret.right(len),
                                input::NavKey::Home => edit.caret.home(),
                                input::NavKey::End => edit.caret.end(len),
                                input::NavKey::Delete => {
                                    edit.caret.delete(&mut edit.text);
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    if let Some(msg) =
                        dispatch_nav(&mut desktop, n, &mut ai_input, &mut ai_cursor, &mut ime, &ai_tx)
                    {
                        push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                    }
                }
                input::UiEvent::Enter => {
                    // A5 收尾：文件编辑框的回车 = 提交。必须在指令条之前 ——
                    // 否则改名会变成"把新名字发给 AI"。
                    tidy_file_edit(&mut desktop);
                    if files_edit_active(&desktop) {
                        // 拼字中回车 = 把当前候选上屏，**不是**提交名字：
                        // 提交会把还没上屏的拼音整串丢掉（用户看到的是"名字少了几个字"）
                        if ime.composing() {
                            if let Some(text) = ime.commit() {
                                if let Some(edit) = desktop.files_edit.as_mut() {
                                    let mut room =
                                        NAME_MAX.saturating_sub(edit.text.chars().count());
                                    for ch in text.chars() {
                                        if room == 0 {
                                            break;
                                        }
                                        edit.caret.insert(&mut edit.text, ch);
                                        room -= 1;
                                    }
                                }
                            }
                            continue;
                        }
                        if let Some(msg) = commit_file_edit(&mut desktop, &ai_tx) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                        continue;
                    }
                    // §2.3：口令框编辑中 —— 回车是"下一个框"，到最后一个框才提交。
                    // （`UiEvent` 里本来没有 Tab 变体，用回车走完三个框最省事。）
                    if renderer.pass_form.editing() {
                        if renderer.pass_form.focus < 2 {
                            renderer.pass_form.focus_next();
                            renderer.pass_form.focused().begin();
                        } else {
                            submit_password(&mut renderer, &mut toast, ai_tx.clone());
                        }
                        continue;
                    }
                    // §5.2：搜索框里拼字中的回车 = 上屏候选。既不是"结束搜索"，
                    // 更不是"把拼音发给 AI" —— 后面那条路在搜索框编辑态下更荒唐。
                    if renderer.audit_editing && ime.composing() {
                        if let Some(text) = ime.commit() {
                            let room =
                                200usize.saturating_sub(renderer.audit_query.chars().count());
                            renderer.audit_query.extend(text.chars().take(room));
                        }
                        continue;
                    }
                    // §4.1：**优先级交给纯函数**（`input::enter_intent`），这里只执行结果。
                    // 卡片 > 向导 > 指令条 的顺序由它的单元测试守着 ——
                    // 这类"顺序"逻辑写错时界面完全看不出来（附录 K / O 的教训）。
                    let has_confirm = confirm.is_some();
                    let echo_ok = confirm
                        .as_ref()
                        .map(|(req, echo)| req.echo_ok_input(echo))
                        .unwrap_or(false);
                    let intent = input::enter_intent(
                        has_confirm,
                        echo_ok,
                        installer.open,
                        ai_input.trim().is_empty(),
                    );
                    match intent {
                        // 放行：走到这里说明 `echo_ok` 为真，卡片一定还在。
                        // 用 `if let` 而不是 `unwrap()` —— 事件循环里不留 panic 点。
                        input::EnterIntent::Approve => {
                            if let Some((req, _)) = confirm.take() {
                                tty_log(&format!("权限确认通过: {}", req.tool));
                                dispatch_approved(req, &ai_tx);
                            }
                        }
                        input::EnterIntent::EchoMismatch => {
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg("回显不匹配：请原样输入目标名", "Echo mismatch: type the target name exactly"),
                                notifications::Kind::Err,
                            );
                        }
                        input::EnterIntent::StartInstall => {
                            if begin_install(&mut installer, &ai_tx) {
                                tty_log("安装向导 → 开始安装（键盘确认）");
                            }
                        }
                        input::EnterIntent::SendAi => {
                            let text = ai_input.trim().to_string();
                            ai_input.clear();
                            ai_cursor.home(); // 发送后光标回到开头
                            // 先把自己的话显示成"用户"气泡，再进入思考态
                            ai_reply =
                                Some((text.clone(), draw::BubbleKind::User, Instant::now()));
                            thinking = true;
                            let tx = ai_tx.clone();
                            // 「AI 可见屏幕」：与预览路径同一条规则 —— 设置开着才带，
                            // 这次拷贝的是**本帧刚画完的**缓冲（Enter 在渲染之后处理）。
                            let shot = if renderer.settings.ai_sees_screen {
                                Some((buf.clone(), w, h))
                            } else {
                                None
                            };
                            std::thread::spawn(move || query_aether(text, 15, tx, shot));
                        }
                        // 空回车：什么都不做（**明确的兜底**，不是"忘了处理"）
                        input::EnterIntent::Nothing => {}
                    }
                }
                // 原始按键：只在 Wayland 有键盘焦点时被转发（那段分流在前面，
                // 已经 `continue`）。走到这里说明焦点在合成器这边 —— 这个键
                // 已经由它上面的语义事件（Char/Ctrl/Nav…）表达过了，不需要
                // 第二遍处理。**显式列出而不是 `_`**：将来加一个事件变体时，
                // 编译器会逼着人在这里想一次"它该归谁"。
                input::UiEvent::Key { .. } => {}
            }
        }

        // ---- 1.35 通知记录开关（§3.2）----
        // 每帧同步一次：设置页改了开关，下一次进 toast 就生效，不必重启。
        // 放在这里而不是 push_toast 内部：那需要给 47 个调用点都加一个参数。
        renderer.notifs.set_enabled(renderer.settings.record_notifications);

        // ---- 1.4 性能 HUD（§5.10）----
        // 每帧算一次：帧时间取**上一帧**的耗时（本帧还没画完，拿不到自己的耗时），
        // 内存读 /proc/self/statm（拿不到就如实写"不可用"，绝不编数字）。
        let frame_ms = last_frame_ms;
        last_frame_ms = frame_start.elapsed().as_secs_f32() * 1000.0;
        renderer.perf_text = if renderer.settings.perf_hud {
            Some(perf_hud_text(frame_ms, &rss_label()))
        } else {
            None
        };

        // ---- 1.5 空闲息屏（§3.6）----
        // 放在输入之后、渲染之前：这样"这一帧刚有输入"与"该不该息屏"
        // 用的是同一份计时，不会出现"刚动鼠标却又立刻息屏"。
        if renderer.settings.should_blank(last_input.elapsed()) {
            set_fb_blank(true, &mut idle_blanked);
        }

        // ---- 2. AI 事件轮询（非阻塞）----
        while let Ok(ev) = ai_rx.try_recv() {
            match ev {
                AiEvent::UsersLoaded { list } => {
                renderer.users = list;
                renderer.users_loaded = true;
            }
            AiEvent::PasswordAck { ok, message } => {
                renderer.pass_form.pending = false;
                renderer.pass_form.feedback = Some(message.clone());
                if ok {
                    // 成功才清空三个框：失败要留着让用户改
                    renderer.pass_form.clear();
                }
                push_toast(
                    &mut toast,
                    &mut renderer.notifs,
                    ToastMsg::from_external(message),
                    if ok { notifications::Kind::Ok } else { notifications::Kind::Err },
                );
            }
            AiEvent::PeripheralsLoaded { list } => {
                renderer.peripherals = list;
                renderer.peripherals_loaded = true;
            }
            AiEvent::RemovablesLoaded { devices } => {
                renderer.removables = devices;
                renderer.removables_loaded = true;
                renderer.removable_pending = None;
            }
            // §3.9 存储页：后台扫描回来了。失败时 `items` 一定为空，
            // 所以这里不需要"清空旧数据"的分支 —— 界面按 error 显示原因。
            AiEvent::StorageScanned { root, items, truncated, error } => {
                renderer.storage_root = root;
                renderer.storage_items = items;
                renderer.storage_truncated = truncated;
                renderer.storage_error = error;
                renderer.storage_loaded = true;
                renderer.storage_scanning = false;
            }
            // 浏览器通道：抓回来的一页交给 `app_browser`（折行 + 建/复用窗口）。
            // 失败不建空窗口 —— 只在通知里说原因，用户不必亲手关一个什么都没写的窗。
            AiEvent::PageFetched {
                ok,
                final_url,
                title,
                text,
                links,
                message,
            } => {
                if let Some(t) = crate::app_browser::show_page(
                    &mut desktop,
                    ok,
                    final_url,
                    title,
                    text,
                    links,
                    message,
                ) {
                    push_toast(&mut toast, &mut renderer.notifs, t, notifications::Kind::Err);
                }
            }
                AiEvent::RemovableAck { ok, message } => {
                    renderer.removable_pending = None;
                    renderer.removable_message = Some(message.clone());
                    let kind = if ok {
                        notifications::Kind::Ok
                    } else {
                        notifications::Kind::Err
                    };
                    push_toast(&mut toast, &mut renderer.notifs, ToastMsg::from_external(message), kind);
                    // 挂载状态变了 → **重新扫一次**（列表如实反映磁盘，而不是本地猜）
                    if ok {
                        fetch_removables(ai_tx.clone());
                    }
                }
                AiEvent::DisplaysLoaded { driven_index, outputs } => {
                    renderer.displays = outputs;
                    renderer.driven_index = driven_index;
                    renderer.displays_loaded = true;
                }
                AiEvent::UpdatesLoaded { packages, current, staged } => {
                    renderer.update.on_list(packages, current, staged);
                }
                AiEvent::UpdateResult { ok, message, version } => {
                    renderer.update.on_result(ok, message.clone(), version);
                    let kind = if ok {
                        notifications::Kind::Ok
                    } else {
                        notifications::Kind::Err
                    };
                    push_toast(&mut toast, &mut renderer.notifs, ToastMsg::from_external(message), kind);
                }
                AiEvent::SnapshotsLoaded(items) => {
                    renderer.snapshots.on_list(items);
                }
                AiEvent::SnapshotDone { ok, message, notes } => {
                    if ok {
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Ok,
                    );
                        // 回滚的逐文件说明：只说"已回滚"信息太少，用户想知道到底换了哪些文件
                        if !notes.is_empty() {
                            let brief: String = notes
                                .iter()
                                .take(2)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("；");
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                ToastMsg::new(
                                    format!("{brief}（共 {} 项）", notes.len()),
                                    format!("{brief} ({} items)", notes.len()),
                                ),
                                notifications::Kind::Info,
                            );
                        }
                        // 成功后**重新取一次清单**：本地不猜（列表要如实反映磁盘上的快照）
                        fetch_snapshots(ai_tx.clone());
                    } else {
                        renderer.snapshots.on_failure(message.clone());
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Err,
                    );
                    }
                }
                AiEvent::TimeStatus { timezone, last_offset_ms, last_sync_unix } => {
                    renderer.time.on_status(timezone, last_offset_ms, last_sync_unix);
                }
                AiEvent::TimeSynced { ok, message } => {
                    if ok {
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Ok,
                    );
                        // 对完时再取一次状态：「上次偏移」那一行才会显示刚刚这次的结果
                        fetch_time_status(ai_tx.clone());
                    } else {
                        renderer.time.on_failure(message.clone());
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Err,
                    );
                    }
                }
                AiEvent::TimezoneSet { ok, message } => {
                    if ok {
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Ok,
                    );
                        // 写成功后重取状态：界面上的「系统时区」要跟着变成新名字
                        fetch_time_status(ai_tx.clone());
                        // 写成功后重取状态：界面上的「系统时区」要跟着变成新名字
                        // 预览循环（--preview）没有 IPC 发送端：这里只落地状态，
                        // 不做「再取一次」（那要连 aetherd，而预览模式刻意不依赖 IPC/显示环境）
                    } else {
                        renderer.time.on_failure(message.clone());
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Err,
                    );
                    }
                }
                AiEvent::PolicyLoaded(entries) => {
                    renderer.policy.set_entries(entries);
                }
                AiEvent::PolicySaved { ok, message, tool, policy } => {
                    if ok {
                        // 服务端确认后才更新那一行 —— 本地先改就等于"假装已生效"
                        renderer.policy.apply_confirmed(&tool, policy);
                        push_toast(
                            &mut toast,
                            &mut renderer.notifs,
                            ToastMsg::from_external(message),
                            notifications::Kind::Ok,
                        );
                    } else {
                        renderer.policy.set_error(message.clone());
                        push_toast(
                            &mut toast,
                            &mut renderer.notifs,
                            ToastMsg::from_external(message),
                            notifications::Kind::Err,
                        );
                    }
                }
                AiEvent::PolicyFailed(why) => {
                    renderer.policy.set_error(why.clone());
                    push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        // 策略失败原因来自 aetherd（已按其连接语言渲染）
                        ToastMsg::from_external(why),
                        notifications::Kind::Err,
                    );
                }
                AiEvent::DnsSaved { ok, message } => {
                    // 回执落到输入框的反馈行：**成功才退出编辑态**，失败留在编辑态
                    // 让用户接着改（把他踢出去等于让他重来一遍）。
                    // `DnsField::finish` 封装了这条规则，两处调用点的行为因此一致。
                    let msg = message;
                    renderer.dns.finish(if ok { Ok(msg.clone()) } else { Err(msg.clone()) });
                    // 也弹一条提示：编辑框可能已滚出视野，而"改系统配置"的结果必须让人看到
                    push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        // DNS 回执来自 aetherd（已按其连接语言渲染）
                        ToastMsg::from_external(format!("DNS：{msg}")),
                        if ok { notifications::Kind::Ok } else { notifications::Kind::Err },
                    );
                }
                AiEvent::Reply(text, channel) => {
                    ai_status = match channel.as_deref() {
                        Some("cloud") => draw::AiStatus::Cloud,
                        // 本地通道、未知通道均按本地展示（离线由 Error 事件接管）
                        _ => draw::AiStatus::Local,
                    };
                    thinking = false;
                    ai_reply = Some((text, draw::BubbleKind::Ai, Instant::now()));
                    // 提示音（批次 K）：AI 回复完成 = 正反馈。可关（settings.notify_sound），
                    // 无音频设备时 play() 自己会静默返回（界面上已经如实显示过了）
                    if renderer.settings.notify_sound {
                        audio.play_with(audio::SoundTheme::of(renderer.settings.sound_theme), audio::Cue::Done);
                    }
                }
                AiEvent::Error(text) => {
                    // aetherd 不可达/通道故障 → 顶栏转"AI 离线"（灰）
                    ai_status = draw::AiStatus::Offline;
                    thinking = false;
                    ai_reply = Some((format!("⚠ {text}"), draw::BubbleKind::Ai, Instant::now()));
                }
                AiEvent::Action(name, args) => {
                    // 这些动作会增删/重排窗口：正在拖拽或缩放时的下标会失效，
                    // 必须在应用动作前放弃手势，避免下一次 MouseMove 作用到别的窗口。
                    if matches!(name.as_str(), "open_app" | "close_active" | "layout_set") {
                        drag = None;
                        resize = None;
                        drag_moved = false;
                        term_dragging = false;
                        snap_zone = layout::Snap::None;
                    }
                    if let Some(msg) = apply_action(&mut desktop, &name, &args, &mut undo) {
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("Aether 执行 · {}", "Aether ran · {}", msg.text()), notifications::Kind::Info);
                    }
                }
                AiEvent::Confirm(req) => {
                    // 确认弹窗是模态：出现时结束正在进行的拖拽/缩放，
                    // 否则松手会继续把窗口拖到弹窗底下。
                    drag = None;
                    resize = None;
                    drag_moved = false;
                    term_dragging = false;
                    snap_zone = layout::Snap::None;
                    tty_log(&format!("权限确认请求: {} L{}", req.tool, req.level));
                    thinking = false;
                    confirm = Some((*req, String::new()));
                    // 提示音（批次 K）：确认卡片需要用户注意 —— 这是三种提示音里
                    // 唯一"必须被听见"的一种（用户可能正在看别处）
                    if renderer.settings.notify_sound {
                        audio.play_with(audio::SoundTheme::of(renderer.settings.sound_theme), audio::Cue::Confirm);
                    }
                }
                AiEvent::ToolDone { ok, output, origin } => {
                    thinking = false;
                    let last = output.lines().last().unwrap_or("").to_string();
                    // 失败要**听得出来**（批次 K）：与成功音不同音高/时长，
                    // 这样用户不必盯着屏幕也知道"刚才那下没成"
                    if !ok && renderer.settings.notify_sound {
                        audio.play_with(audio::SoundTheme::of(renderer.settings.sound_theme), audio::Cue::Error);
                    }
                    match origin {
                        ConfirmOrigin::Installer => {
                            installer.running = false;
                            installer.message = Some((if last.is_empty() {
                                // 空结果 = 装完了；这句要跟着语言
                                crate::i18n::pick(crate::i18n::lang(), "安装完成", "Install finished")
                                    .to_string()
                            } else {
                                last.clone()
                            }, !ok));
                        }
                        ConfirmOrigin::Ai => {
                            // 工具调用结果单独一类气泡：让"AI 干了什么"可见
                            let mark = if ok { "✓" } else { "✗" };
                            ai_reply = Some((format!("{mark} {last}"), draw::BubbleKind::Tool, Instant::now()));
                        }
                        ConfirmOrigin::Power => {
                            // 电源没有对话气泡可挂：只进 toast。
                            // 文案要说清"受理 ≠ 已关机"——真正断电时进程已经没了。
                            let mark = if ok { "✓" } else { "✗" };
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                // 回执文本来自 aetherd（已按其连接语言渲染）
                                ToastMsg::from_external(format!("{mark} {last}")),
                                notifications::Kind::Info,
                            );
                        }
                        ConfirmOrigin::Files => {
                            let mark = if ok { "✓" } else { "✗" };
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                // 回执文本来自 aetherd（已按其连接语言渲染）
                                ToastMsg::from_external(format!("{mark} {last}")),
                                if ok { notifications::Kind::Ok } else { notifications::Kind::Err },
                            );
                            if ok {
                                // 剪切成功后源已经没了：登记必须清掉，否则再按
                                // 一次 Ctrl+V 会拿一个不存在的源去发请求
                                if let Some(c) = desktop.file_clip.as_ref() {
                                    if c.cut {
                                        desktop.file_clip = None;
                                    }
                                }
                                // **以磁盘为准重读**：不在本地"假装加了一行"
                                refresh_current_dir(&mut desktop);
                            }
                        }
                        ConfirmOrigin::Store => {
                            let mark = if ok { "✓" } else { "✗" };
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                // 回执文本来自 aetherd（已按其连接语言渲染）
                                ToastMsg::from_external(format!("{mark} {last}")),
                                if ok { notifications::Kind::Ok } else { notifications::Kind::Err },
                            );
                            if ok {
                                // 装成功了：**重新读一遍已安装列表**，那一行才会变成「已安装」；
                                // 同时刷新 Dock 的图标（新应用要出现在那里）。
                                // 不"本地假装已装"：万一实际没装成，界面会一直骗人。
                                // 商店那份（id, 版本）与 Dock 那份（id, 名字）**各读各的**：
                                // 它们的语义不同，混用正是 P-1 那个 bug 的成因。
                                renderer.store.refresh_installed(&apps_root());
                                renderer.installed_apps = load_installed_apps(&apps_root());
                            }
                        }
                    }
                    // 电源的结果已经在上面用 toast 说清楚了；再加一句"已执行 · …"
                    // 会让人误以为"已经关机完成"（而实际只是受理）
                    if ok && origin != ConfirmOrigin::Power {
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("已执行 · {}", "Executed · {}", last.chars().take(24).collect::<String>()), notifications::Kind::Info);
                    }
                }
            }
        }

        // ---- 3. 鼠标交互 ----
        // 模态弹窗/向导都只在按下边沿执行：`mouse_down` 是电平，按住会每帧
        // 重复检查（回显不匹配时曾连续弹 toast）。
        // 3.0 权限确认弹窗是模态，独占命中（允许一次 / 拒绝）
        if confirm.is_some() {
            if click_pending {
                let hit = renderer
                    .confirm_buttons
                    .iter()
                    .find(|(r, _)| r.contains(mouse.0, mouse.1))
                    .map(|(_, b)| *b);
                let echo_ok = confirm.as_ref().map(|(r, e)| r.echo_ok_input(e)).unwrap_or(false);
                match hit {
                    Some(draw::ConfirmButton::Allow) if echo_ok => {
                        if let Some((req, _)) = confirm.take() {
                            tty_log(&format!("权限确认通过: {}", req.tool));
                            dispatch_approved(req, &ai_tx);
                        }
                    }
                    Some(draw::ConfirmButton::Allow) => {
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg("回显不匹配：请原样输入目标名", "Echo mismatch: type the target name exactly"), notifications::Kind::Info);
                    }
                    Some(draw::ConfirmButton::Deny) => {
                        if let Some((req, _)) = confirm.take() {
                            tty_log(&format!("权限确认被拒绝: {}", req.tool));
                            cancel_confirm(&req.token);
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("已拒绝「{}」", "Denied 「{}」", req.tool), notifications::Kind::Info);
                        }
                    }
                    None => {}
                }
            }
        } else if installer.open {
            if click_pending && !installer.running {
                if renderer.installer_close.contains(mouse.0, mouse.1) {
                    // 关闭向导：Esc 之外的**可见**入口（用户反馈"点开就关不掉"）
                    installer.open = false;
                    tty_log("安装向导 → 关闭（右上角按钮）");
                } else if let Some(i) = renderer
                    .installer_rows
                    .iter()
                    .position(|(r, _, _)| r.contains(mouse.0, mouse.1))
                {
                    installer.selected = i;
                } else if renderer.installer_button.contains(mouse.0, mouse.1)
                    && begin_install(&mut installer, &ai_tx)
                {
                    tty_log("安装向导 → 开始安装（按钮确认）");
                }
            }
        } else if {
            // 控制中心是浮层：展开时它优先消费点击（含"点别处关闭"）。
            // 同样用一次性信号 —— 用电平信号会每帧翻转一次开关，面板疯狂闪。
            // 判定与执行分开：`control_center_click` 只判定（可单测），
            // 电源/注销这类"有副作用"的意图在这里执行。
            let mut intent = None;
            let consumed = control_center_click(
                &mut renderer,
                &mut desktop,
                &mut ime,
                mouse.0,
                mouse.1,
                click_pending,
                &mut intent,
            );
            if let Some(i) = intent {
                // §5.4 的增删桌面**在这里执行**（而不是塞进 `apply_ui_intent`）：
                // 它们要动的是循环里的 `desktop`/`spaces`/`drag`/`snap_zone`，
                // 而那个函数里一个都没有 —— 硬塞进去就得改它的签名、把这些
                // 循环局部一路传下去，得不偿失。
                match i {
                    UiIntent::AddSpace => match spaces.add_space() {
                        Some(idx) => {
                            renderer.space_count = spaces.count();
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                ToastMsg::new(
                                    format!(
                                        "已新增桌面（共 {} 个）· Super+{} 可切过去",
                                        spaces.count(),
                                        idx + 1
                                    ),
                                    format!(
                                        "Added a desktop ({} total) · Super+{} switches to it",
                                        spaces.count(),
                                        idx + 1
                                    ),
                                ),
                                notifications::Kind::Info,
                            );
                        }
                        None => push_toast(
                            &mut toast,
                            &mut renderer.notifs,
                                toast_msg_1("桌面数量已达上限（{}）", "Desktop limit reached ({})", spaces::Spaces::<draw::Win>::MAX),
                            notifications::Kind::Info,
                        ),
                    },
                    UiIntent::RemoveSpace => {
                        let cur = spaces.current();
                        if spaces.remove_space(cur, &mut desktop.wins, &mut desktop.active) {
                            renderer.space_count = spaces.count();
                            // 删除桌面可能让 current 前移（删的是当前桌面之前的空桌面），
                            // 撤销栈的归属章必须跟着更新。
                            undo.current_space = spaces.current();
                            // 删除当前空桌面会切到另一个空间：焦点仍需落在最上层可见窗口
                            focus_topmost_visible(&mut desktop);
                            let active = desktop.active;
                            activate_window(&mut desktop, active);
                            // 窗口数组与当前空间都变了：拖拽/缩放/吸附预览必须一起清掉
                            drag = None;
                            resize = None;
                            drag_moved = false;
                            term_dragging = false;
                            snap_zone = layout::Snap::None;
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg_1("已移除桌面（还剩 {} 个）", "Removed a desktop ({} left)", spaces.count()),
                                notifications::Kind::Info,
                            );
                        } else {
                            // **删不掉必须说明原因**（只说"失败"等于让用户猜）：
                            // 最常见的是"当前桌面里还有窗口"——那会连带丢掉终端会话
                            let why = if spaces.count() <= 1 {
                                toast_msg("至少要保留一个桌面", "At least one desktop must remain")
                            } else {
                                toast_msg(
                                    "当前桌面里还有窗口：先用 Super+Shift+数字 把它们移走，或关掉它们",
                                    "This desktop still has windows: move them with Super+Shift+number first, or close them",
                                )
                            };
                            push_toast(&mut toast, &mut renderer.notifs, why, notifications::Kind::Info);
                        }
                    }
                    other => apply_ui_intent(other, &ai_tx, &mut toast, &mut renderer, &mut audio),
                }
            }
            consumed
        } {
        } else if desktop_icon_click(&renderer, &mut desktop, mouse.0, mouse.1, click_pending) {
            // 桌面图标：打开对应应用。
            // **必须用一次性信号 `click_pending`，不能用 `press`（= mouse_down || click_pending）**：
            // `mouse_down` 是电平信号，按住期间每帧为真 —— 曾经导致"点一下文件图标弹出一大堆窗口"。
        } else if (mouse_down || click_pending)
            // 命令面板/安装向导是模态覆盖层：按下时不能把事件漏给底层窗口拖动/抬升。
            && !renderer.setup.open
            && !renderer.palette.open
        {
            // Dock 与菜单栏是覆盖层：焦点/边缘判定不能被底下窗口抢走
            let over_dock = renderer.dock_icons.iter().any(|r| r.contains(mouse.0, mouse.1));
            let over_dropdown = renderer
                .dropdown
                .as_ref()
                .map(|(items, _)| items.iter().any(|r| r.contains(mouse.0, mouse.1)))
                .unwrap_or(false);
            // 终端正文属于内容区，不是窗口边缘；即使按下-抬起同帧也不能在松手时起缩放
            let over_terminal = focused_terminal(&desktop)
                && active_term_contains(&desktop, tr.as_ref(), mouse.0, mouse.1);
            // 边缘缩放只在**按住**时起。`click_pending` 是松手信号：如果松手也走
            // 这里，`begin_resize` 会在 MouseUp 之后重新把 `resize` 装上，
            // 下一次在任意位置按下都会拿旧窗口/旧边继续缩放（点一下边缘就“粘住”）。
            let edge_hit = if !mouse_down
                || suppress_edge_on_click_release
                || over_terminal
                || mouse.1 < layout::TOP_BAR as f32
                || over_dock
                || over_dropdown
            {
                None
            } else {
                topmost_edge(&desktop, mouse.0, mouse.1)
            };
            if let Some((idx, edge, orig)) = resize {
                if mouse_down {
                    let started = resize_origin.unwrap_or((mouse.0, mouse.1));
                    if resize_moved || resize_should_apply(started, (mouse.0, mouse.1)) {
                        resize_moved = true;
                        if let Some(w) = desktop.wins.get_mut(idx) {
                            apply_resize(w, edge, orig, mouse.0, mouse.1);
                        } else {
                            resize = None; // 窗口被关掉了
                            resize_origin = None;
                            resize_moved = false;
                        }
                    }
                } else {
                    resize = None; // 松手结束
                    resize_origin = None;
                    resize_moved = false;
                }
            } else if term_dragging && mouse_down {
                // 按住并移动 = 继续拖选。`term_dragging` 只在终端内容区按下时置位，
                // 这样终端窗口的标题栏/关闭键仍能正常命中。
                terminal_drag_select(&mut desktop, tr.as_ref(), mouse.0, mouse.1, false);
            } else if let Some((i, lx, ly)) = drag {
                // 窗口数组可能在拖拽中被修改（如 AI 关窗），索引失效即取消拖拽
                match desktop.wins.get_mut(i) {
                    Some(win) => {
                        // 至少留 96px 在屏内，且标题栏不能拖到屏幕底部以下
                        win.rect.x = (win.rect.x + (mouse.0 - lx) as i32)
                            .clamp(96 - win.rect.w, w as i32 - 96);
                        win.rect.y = (win.rect.y + (mouse.1 - ly) as i32)
                            .clamp(layout::TOP_BAR, h as i32 - metric::TITLE_HIT_H);
                        if (mouse.0 - drag_origin.0).abs() + (mouse.1 - drag_origin.1).abs() > 4.0 {
                            drag_moved = true;
                        }
                        // 真拖起来才脱离平铺；单击标题栏保持原来的布局归属。
                        if drag_moved {
                            if !win.floating {
                                win.floating = true;
                                win.target = None;
                            }
                            // 最大化窗口被拖走就不再是最大化；否则绿灯会“恢复”到旧矩形。
                            win.restore = None;
                            win.restore_floating = false;
                            win.minimized_rect = None;
                        }
                        snap_zone = if drag_moved && win.floating {
                            layout::detect(mouse.0, mouse.1, w, h)
                        } else {
                            layout::Snap::None
                        };
                        drag = Some((i, mouse.0, mouse.1));
                    }
                    None => {
                        drag = None;
                        drag_moved = false;
                        snap_zone = layout::Snap::None;
                    }
                }
            } else if click_pending {
                // 下面全是**离散动作**：只在按下的那一帧执行一次。
                // `mouse_down` 是电平，按住期间每帧为真；拿它当点击会让设置开关、
                // 菜单项、Dock 图标、窗口三键在一次按压里重复触发。
                if let Some(hit) = renderer
                    .settings_hits
                    .iter()
                    .find(|(rr, _)| rr.contains(mouse.0, mouse.1))
                    .map(|(_, id)| *id)
                {
                // 设置中心（P3）：绘制期登记命中，这里改状态并**立即落盘**。
                // 只对"当前活动窗口是设置"生效 —— 否则背后那个设置窗口会被隔空点中。
                let is_settings = desktop
                    .wins
                    .get(desktop.active)
                    .map(|x| matches!(&x.kind, draw::WinKind::Settings))
                    .unwrap_or(false);
                if is_settings {
                    settings::apply_hit(&mut renderer.settings, &mut renderer.settings_page, hit);
                    // §5.2：搜索框的编辑态在 Renderer 上（`apply_hit` 拿不到它），
                    // 所以在调用点处理 —— 与下面「动作类命中」同一做法。
                    if let settings::SettingsHit::AuditQuery = hit {
                        // 换输入地之前先丢掉指令条留下的半截拼音（否则会跟着进搜索框）
                        ime.cancel();
                        renderer.audit_editing = true;
                    }
                    // 动作类命中：打开内建应用（「应用」页的行）
                    if let settings::SettingsHit::OpenApp(i) = hit {
                        if let Some(msg) = open_or_focus_builtin(&mut desktop, i) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                    // 「网络」页：重启网络服务 —— 唯一一个真正**改系统**的动作（P4.4）。
                    // 走 aetherd（ServiceControl）转 init，合成器不直接碰系统。
                    if let settings::SettingsHit::RestartService(unit) = hit {
                        control_service(ai_tx.clone(), unit, aether_ipc::ServiceAction::Restart);
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("正在重启服务 {}…", "Restarting service {}…", unit), notifications::Kind::Info);
                    }
                    // 电源入口（批次 J-2）：与 AI 触发的工具调用走**同一条**路径
                    // （system_power 工具 → 确认卡片 → aetherd → PID 1），不新造通道。
                    // 也不在这里直接调 reboot —— 合成器只画界面，永远不碰系统。
                    match hit {
                        settings::SettingsHit::Power(action) => {
                            let a = action.as_str();
                            spawn_power_tool(action, &ai_tx);
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("请在确认卡片里输入 {} 以确认", "Type {} in the confirmation card to confirm", a), notifications::Kind::Info);
                        }
                        settings::SettingsHit::Logout => {
                            apply_ui_intent(UiIntent::Logout, &ai_tx, &mut toast, &mut renderer, &mut audio);
                        }
                        _ => {}
                    }
                    // 导出审计日志（§5.2）：**动作类**，成功给出确切路径，
                    // 失败给出原因（不静默、不谎报"已导出"）
                    // §5.6「快照与回滚」页：进入时取一次清单
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_snap = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "快照与回滚")
                            .unwrap_or(false);
                        if is_snap && !renderer.snapshots.is_loaded() {
                            // 预览循环（--preview）没有 IPC 发送端：这里只落地状态，不做「再取一次」
                        }
                    }
                    // §5.6：创建快照
                    if let settings::SettingsHit::CreateSnapshot = hit {
                        if renderer.snapshots.is_pending() {
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg("上一步还没完成，请稍候", "The previous step is still running, please wait"), notifications::Kind::Info);
                        } else {
                            renderer.snapshots.mark_pending();
                            create_snapshot(ai_tx.clone());
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg("正在创建配置快照…", "Creating a config snapshot…"), notifications::Kind::Info);
                        }
                    }
                    // §3.7「可移动设备」页：进入时扫一次
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_rem = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "可移动设备")
                            .unwrap_or(false);
                        if is_rem && !renderer.removables_loaded {
                            // §3.7：外设与可移动设备在同一页，一起读
                            fetch_peripherals(ai_tx.clone());
                            fetch_removables(ai_tx.clone());
                        }
                    }
                    // §3.7：重新扫描
                    if let settings::SettingsHit::RefreshRemovables = hit {
                        fetch_peripherals(ai_tx.clone());
                        fetch_removables(ai_tx.clone());
                    }
                    // §3.9「存储」页：进入时统计一次（只在第一次，之后靠"重新统计"）
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_storage = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "存储")
                            .unwrap_or(false);
                        if is_storage && !renderer.storage_loaded && !renderer.storage_scanning {
                            renderer.storage_scanning = true;
                            fetch_storage(ai_tx.clone());
                        }
                    }
                    // §3.9：重新统计（扫描中再点会被绘制层挡住，这里再判一次
                    // —— 命中可能在派发队列里滞留一帧）
                    if let settings::SettingsHit::RescanStorage = hit {
                        if !renderer.storage_scanning {
                            renderer.storage_scanning = true;
                            fetch_storage(ai_tx.clone());
                        }
                    }
                    // §3.7：点一下设备 —— **挂载还是卸载由这一刻的真实状态决定**，
                    // 而不是由绘制那一帧的状态决定（否则中间状态一变就做错事）。
                    if let settings::SettingsHit::ToggleRemovable(i) = hit {
                        if renderer.removable_pending.is_some() {
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg("上一次操作还没结束，请稍候", "The previous action is still running, please wait"),
                                notifications::Kind::Info,
                            );
                        } else if let Some(d) = renderer.removables.get(i).cloned() {
                            let mount = d.mounted_at.is_none();
                            renderer.removable_pending = Some(d.dev.clone());
                            renderer.removable_message = None;
                            toggle_removable(ai_tx.clone(), d.dev.clone(), mount);
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                if mount {
                                    toast_msg_1("正在只读挂载 {}…", "Mounting read-only {}…", &d.dev)
                                } else {
                                    toast_msg_1("正在卸载 {}…", "Unmounting {}…", &d.dev)
                                },
                                notifications::Kind::Info,
                            );
                        }
                    }
                    // §3.8「显示输出」页：进入时读一次（只读报告）
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_disp = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "显示输出")
                            .unwrap_or(false);
                        if is_disp && !renderer.displays_loaded {
                            fetch_displays(ai_tx.clone());
                        }
                    }
                    // §3.8：重新读取显示输出
                    if let settings::SettingsHit::RefreshDisplays = hit {
                        fetch_displays(ai_tx.clone());
                    }
                    // §3.1「系统更新」页：进入时取一次列表
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_upd = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "系统更新")
                            .unwrap_or(false);
                        if is_upd && !renderer.update.is_loaded() {
                            fetch_updates(ai_tx.clone());
                        }
                    }
                    // §3.1：刷新更新列表（不需要先置 pending：清单回来时 on_list 会清掉临时错误）
                    if let settings::SettingsHit::RefreshUpdates = hit {
                        fetch_updates(ai_tx.clone());
                    }
                    // §3.1：暂存某个更新包。**界面不判断能不能装** ——
                    // 版本与哈希的结论由 aetherd 给，界面只负责把原因显示出来。
                    if let settings::SettingsHit::StageUpdate(i) = hit {
                        if !renderer.update.can_click() {
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg("上一次暂存还没结束，请稍候", "The previous staging is still running, please wait"),
                                notifications::Kind::Info,
                            );
                        } else if let Some(name) = renderer.update.packages().get(i).cloned() {
                            renderer.update.mark_pending(&name);
                            stage_update(ai_tx.clone(), name.clone());
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg_1("正在校验并暂存 {}…", "Verifying and staging {}…", name),
                                notifications::Kind::Info,
                            );
                        }
                    }
                    // §5.6：**两步确认的回滚**。
                    // 第一次点击只选中（提示"再点一次"），第二次才真发请求 ——
                    // 回滚改的是系统配置，误点一次就换掉了用户当前能用的设置。
                    if let settings::SettingsHit::RestoreSnapshot(i) = hit {
                        if let Some(id) = renderer.snapshots.items().get(i).map(|s| s.id.clone()) {
                            match renderer.snapshots.take_confirmed(&id) {
                                Some(confirmed) => {
                                    renderer.snapshots.mark_pending();
                                    restore_snapshot(ai_tx.clone(), confirmed.clone());
                                    push_toast(
                                        &mut toast,
                                        &mut renderer.notifs,
                                            toast_msg_1("正在回滚到 {}…", "Rolling back to {}…", confirmed),
                                        notifications::Kind::Info,
                                    );
                                }
                                None => {
                                    // 还没选中（或选的是别的）：这一步只改状态，不发请求
                                    let _ = renderer.snapshots.begin_confirm(&id);
                                }
                            }
                        }
                    }
                    // §5.6：取消待确认的回滚（两步确认必须能退出来）
                    if let settings::SettingsHit::CancelRestore = hit {
                        renderer.snapshots.cancel_confirm();
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg("已取消回滚", "Rollback cancelled"), notifications::Kind::Info);
                    }
                    // §3.3「时钟与时区」页：进入该页时取一次状态（否则显示不出系统时区与上次偏移）。
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_clock = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "时钟与时区")
                            .unwrap_or(false);
                        if is_clock && !renderer.time.loaded {
                            // 预览循环（--preview）没有 IPC 发送端：这里只落地状态，
                        // 不做「再取一次」（那要连 aetherd，而预览模式刻意不依赖 IPC/显示环境）
                        }
                    }
                    // §3.3：立即对时
                    if let settings::SettingsHit::SyncTimeNow = hit {
                        if renderer.time.pending {
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg("上一步还没完成，请稍候", "The previous step is still running, please wait"), notifications::Kind::Info);
                        } else {
                            renderer.time.mark_pending();
                            sync_time_now(ai_tx.clone());
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg("正在对时…", "Syncing time…"), notifications::Kind::Info);
                        }
                    }
                    // §3.3：切换待写入的时区名（纯本地状态，不发 IPC）
                    if let settings::SettingsHit::CycleTimezoneName = hit {
                        renderer.time.cycle();
                    }
                    // §3.3：把时区写进系统
                    if let settings::SettingsHit::SetTimezoneNow = hit {
                        if renderer.time.pending {
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg("上一步还没完成，请稍候", "The previous step is still running, please wait"), notifications::Kind::Info);
                        } else {
                            let name = renderer.time.picked_name().to_string();
                            renderer.time.mark_pending();
                            write_timezone(ai_tx.clone(), name.clone());
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("正在写入系统时区：{}", "Writing system time zone: {}", name), notifications::Kind::Info);
                        }
                    }
                    // §5.12：提示音主题切换 —— **切换即试听**（否则"可换"是看不见的：
                    // 用户点一下听不到差别，只会以为功能坏了）
                    if let settings::SettingsHit::CycleSoundTheme = hit {
                        settings::apply_hit(
                            &mut renderer.settings,
                            &mut renderer.settings_page,
                            settings::SettingsHit::CycleSoundTheme,
                        );
                        if renderer.settings.notify_sound {
                            audio.play_with(
                                audio::SoundTheme::of(renderer.settings.sound_theme),
                                audio::Cue::Done,
                            );
                        }
                        if let Err(e) = renderer.settings.save(settings::SETTINGS_PATH) {
                            eprintln!("[aether-compositor] 保存提示音主题失败：{e}");
                        }
                    }
                    // §5.3「工具权限」页：进入该页时**自动取一次**（否则会是空白，
                    // 用户不知道是没工具还是没加载）。
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_tools = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "工具权限")
                            .unwrap_or(false);
                        if is_tools && !renderer.policy.is_loaded() {
                            fetch_policy(ai_tx.clone());
                        }
                    }
                    // §5.11「应用商店」：进页面时扫一次目录（**不每帧扫**），
                    // 否则界面是空白，用户不知道是"没有应用"还是"还没扫"。
                    if let settings::SettingsHit::Page(i) = hit {
                        let is_store = settings::PAGES
                            .get(i)
                            .map(|p| p.title == "应用商店")
                            .unwrap_or(false);
                        if is_store && !renderer.store.is_scanned() {
                            // 两份都由商店自己读（版本语义只在一处确定 —— 见 P-1 那个 bug）
                            renderer.store.refresh(
                                crate::store::catalog_dir().as_path(),
                                &apps_root(),
                            );
                        }
                    }
                    // §5.11：重新扫描
                    if let settings::SettingsHit::RefreshStore = hit {
                        renderer.store.refresh(
                            crate::store::catalog_dir().as_path(),
                            &apps_root(),
                        );
                        push_toast(
                            &mut toast,
                            &mut renderer.notifs,
                                toast_msg("已重新扫描商店目录", "Rescanned the store folder"),
                            notifications::Kind::Info,
                        );
                    }
                    // §5.11：卸载。同样走 `send_tool_call`（L2 → 确认卡片）——
                    // 服务端是**移入回收站**而不是直接删，所以文案要如实这么说。
                    if let settings::SettingsHit::RemoveApp(i) = hit {
                        match renderer.store.installed_id(i) {
                            Some(id) => {
                                let tx = ai_tx.clone();
                                let arg = id.clone();
                                push_toast(
                                    &mut toast,
                                    &mut renderer.notifs,
                                        toast_msg_1("正在请求卸载：{}", "Requesting uninstall: {}", id),
                                    notifications::Kind::Info,
                                );
                                std::thread::spawn(move || {
                                    if let Err(e) = send_tool_call(
                                        "app_remove".to_string(),
                                        serde_json::json!({ "id": arg }),
                                        None,
                                        ConfirmOrigin::Store,
                                        &tx,
                                    ) {
                                        let _ = tx.send(AiEvent::ToolDone {
                                            ok: false,
                                            output: format!("请求卸载失败：{e}"),
                                            origin: ConfirmOrigin::Store,
                                        });
                                    }
                                });
                            }
                            None => push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg("这一项已经不在已装列表里（可能刚被卸载）", "This item is no longer installed (maybe just removed)"),
                                notifications::Kind::Info,
                            ),
                        }
                    }
                    // §5.11：安装镜像内置商店的应用。
                    //
                    // 这类包随 ISO 一起发行、放在只读的 `/var/lib/aether/store`，
                    // 由合成器按“目录第一层 + id 合法 + 无符号链接 + entry 相对路径”
                    // 校验后复制到 `/var/apps`；第三方下载包仍走 aetherd 的签名安装。
                    // 这里不弹“AI 工具确认”卡片：点击“安装”本身就是明确动作，
                    // 再让用户确认一次只会把商店做成两层对话框。
                    if let settings::SettingsHit::InstallApp(i) = hit {
                        let actionable = renderer
                            .store
                            .action_of(i)
                            .map(|a| a.actionable())
                            .unwrap_or(false);
                        if actionable {
                            let (id, name) = if let Some(it) = renderer.store.items().get(i) {
                                (it.id.clone(), it.name.clone())
                            } else {
                                (String::new(), String::new())
                            };
                            if !id.is_empty() {
                                match crate::store::install_builtin(
                                    crate::store::catalog_dir().as_path(),
                                    &apps_root(),
                                    &id,
                                ) {
                                    Ok(()) => {
                                        let root = apps_root();
                                        renderer.store.refresh_installed(&root);
                                        renderer.installed_apps = load_installed_apps(&root);
                                        push_toast(
                                            &mut toast,
                                            &mut renderer.notifs,
                                            toast_msg_1("已安装：{}", "Installed: {}", name),
                                            notifications::Kind::Ok,
                                        );
                                    }
                                    Err(e) => push_toast(
                                        &mut toast,
                                        &mut renderer.notifs,
                                        toast_msg_1("安装失败：{}", "Install failed: {}", e),
                                        notifications::Kind::Err,
                                    ),
                                }
                            }
                        } else {
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                toast_msg("这一项已经安装，或当前不可安装", "This item is already installed, or cannot be installed"),
                                notifications::Kind::Info,
                            );
                        }
                    }
                    // §5.3：点击一行 → 循环到下一个策略。**先标记 pending 再发请求**：
                    // 等回执期间不再接受点击（连点会发多个请求，回执顺序无法保证，
                    // 最后落盘的可能不是用户最后想要的那个）。
                    if let settings::SettingsHit::CycleToolPolicy(i) = hit {
                        match renderer.policy.cycle(i) {
                            Some((tool, next)) => {
                                renderer.policy.mark_pending(&tool);
                                save_tool_policy(ai_tx.clone(), tool.clone(), next);
                                push_toast(
                                    &mut toast,
                                    &mut renderer.notifs,
                                        toast_msg_1("正在保存 {}…", "Saving {}…", tool),
                                    notifications::Kind::Info,
                                );
                            }
                            None => push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg("正在保存上一项，请稍候", "Saving the previous item, please wait"),
                                notifications::Kind::Info,
                            ),
                        }
                    }
                    // §5.3：重新读取
                    if let settings::SettingsHit::RefreshPolicy = hit {
                        fetch_policy(ai_tx.clone());
                        push_toast(
                            &mut toast,
                            &mut renderer.notifs,
                                toast_msg("正在读取权限策略…", "Reading the permission policy…"),
                            notifications::Kind::Info,
                        );
                    }
                    // 「修改 DNS」（§2.4）：点击进入编辑态，输入框里带上**当前值**
                    // （用户从现状开始改，而不是从空白重打）。
                    if let settings::SettingsHit::EditDns = hit {
                        let current = crate::net::read().dns.join(", ");
                        renderer.dns.begin(&current);
                    }
                    // §2.3：点口令框 → 焦点移过去并进入编辑态。
                    // 口令框**从空白开始**（旧口令的"当前值"在 shadow 里是哈希，拿不到明文）。
                    if let settings::SettingsHit::FocusPassField(i) = hit {
                        // 口令框不吃 IME（见 `TextField::Pass`），先把拼音串丢掉，
                        // 免得它一直挂在屏幕上、看着像"打进去的字丢了"
                        ime.cancel();
                        renderer.pass_form.focus = i.min(2);
                        renderer.pass_form.focused().begin();
                        renderer.pass_form.feedback = None;
                    }
                    // §2.3：重新读取账户列表
                    if let settings::SettingsHit::RefreshUsers = hit {
                        renderer.users_loaded = false;
                        fetch_users(ai_tx.clone());
                    }
                    // §2.3：提交改口令（旧口令先在本机校验，见 submit_password）
                    if let settings::SettingsHit::SubmitPassword = hit {
                        submit_password(&mut renderer, &mut toast, ai_tx.clone());
                    }
                    if let settings::SettingsHit::ExportAudit = hit {
                        match export_audit() {
                            Ok(path) => push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg_1("审计日志已导出：{}", "Audit log exported: {}", path),
                                notifications::Kind::Ok,
                            ),
                            Err(e) => push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                    toast_msg_1("导出失败：{}", "Export failed: {}", e),
                                notifications::Kind::Err,
                            ),
                        }
                    }

                    // 清空通知历史（§3.2）：**动作类**，绘制期不改状态，这里执行。
                    // 顺手也把未读清零（历史的未读与"有没有内容"不该出现不一致）。
                    if let settings::SettingsHit::ClearNotifications = hit {
                        let had = renderer.notifs.len();
                        renderer.notifs.clear();
                        // **刻意不走 push_toast**：那条消息会被记回刚清空的历史，
                        // 于是用户点完"清空"看到的仍是 1 条 —— 看起来像没生效。
                        // 统一走 push_toast 是为了"不漏记"，而这里正是**唯一**一个
                        // 不该被记的动作；例外写在这里，并有测试钉住历史确实是空的。
                        toast = Some((toast_msg_1("已清空 {} 条通知", "Cleared {} notifications", had), Instant::now()));
                    }

                    // 主题类改动要立刻作用到全局 MODE（并重建背景缓存），不能等重启
                    // §3.5：语言切换同样**立即生效**（左栏与各项标题下一帧就变）。
                    // §3.4：字号切换同样立即生效（下一帧所有文字就变了）
                    if matches!(hit, settings::SettingsHit::CycleUiScale) {
                        draw::theme::ui::set_scale_pct(renderer.settings.ui_scale_pct);
                    }
                    if matches!(hit, settings::SettingsHit::Locale(_)) {
                        crate::i18n::set_lang(crate::i18n::Lang::from_locale(
                            renderer.settings.locale,
                        ));
                    }
                    if matches!(
                        hit,
                        settings::SettingsHit::ToggleDark | settings::SettingsHit::ToggleContrast
                    ) {
                        // 先取值，避免同时可变借用 renderer
                        let dark = renderer.settings.dark_mode;
                        let hc = renderer.settings.high_contrast;
                        apply_theme(&mut renderer, dark, hc);
                    }
                    // 壁纸（批次 L-1）：换壁纸要重建背景缓存 —— 与换主题同一条机制。
                    // 不重建的话画面会保持旧壁纸直到某次偶然的缓存失效，看起来像"没生效"。
                    if matches!(hit, settings::SettingsHit::Wallpaper(_)) {
                        renderer.bg_dirty = true;
                    }
                    // 恢复默认：可能同时改了主题与壁纸，两件事都要做
                    if matches!(hit, settings::SettingsHit::ResetDefaults) {
                        let dark = renderer.settings.dark_mode;
                        let hc = renderer.settings.high_contrast;
                        apply_theme(&mut renderer, dark, hc);
                        renderer.bg_dirty = true;
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg("外观已恢复默认", "Appearance restored to defaults"), notifications::Kind::Ok);
                    }
                    if let Err(e) = renderer.settings.save(settings::SETTINGS_PATH) {
                        // 写不进去要让用户知道（只读盘/没挂 /var），不能静默失败
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("设置未能写入磁盘：{}", "Settings could not be written to disk: {}", e), notifications::Kind::Err);
                    }
                }
            } else if let Some((idx, min, zoom, close)) = renderer
                .window_lights
                .iter()
                .rev() // 后画的窗口在上层，命中优先
                .find(|(_, mn, z, c)| {
                    mn.contains(mouse.0, mouse.1) || z.contains(mouse.0, mouse.1) || c.contains(mouse.0, mouse.1)
                })
                .copied()
                // 命中区带的是稳定 id：异步关窗/抬前会让下标漂移，不能再按旧下标操作
                .and_then(|(id, mn, z, c)| {
                    desktop
                        .wins
                        .iter()
                        .position(|w| w.id == id)
                        .map(|idx| (idx, mn, z, c))
                })
                .filter(|(idx, _, _, _)| topmost_window_at(&desktop, mouse.0, mouse.1) == Some(*idx))
            {
                // Windows 三键：最小化 / 最大化 / 关闭（**三键全部接线**）
                // 最小化/最大化前先激活被点的窗口；关窗不激活，
                // 这样撤销关闭时还能插回原来的层序位置。
                let msg = match window_light_action(&min, &zoom, &close, mouse.0, mouse.1) {
                    Some(WindowLightAction::Minimize) => {
                        activate_window(&mut desktop, idx);
                        minimize_window(&mut desktop, idx)
                    }
                    Some(WindowLightAction::Close) => {
                        // §5.1：红灯关窗也要**可撤销**（fbdev 路径与预览路径同一套）——
                        // 三条关窗路径若各写一份，就会出现「用哪种方式关的决定能不能撤销」。
                        match close_window(&mut desktop, idx) {
                            Some((at, message, win)) => {
                                let title = win.title.clone();
                                let id = win.id;
                                let _ = undo.keep_closed(win);
                                undo.push(UndoStep::ClosedWindow { at, id, title });
                                Some(message)
                            }
                            None => None,
                        }
                    }
                    Some(WindowLightAction::Zoom) => {
                        activate_window(&mut desktop, idx);
                        toggle_zoom(&mut desktop, idx, layout::work_area(w, h))
                    }
                    None => None,
                };
                drag = None;
                snap_zone = layout::Snap::None;
                if let Some(m) = msg {
                    push_toast(&mut toast, &mut renderer.notifs, m, notifications::Kind::Info);
                }
            } else if mouse_down
                && focused_terminal(&desktop)
                && active_term_contains(&desktop, tr.as_ref(), mouse.0, mouse.1)
            {
                // 终端内容区：按下 = 开始拖选（不再走"点标题拖窗口"的分支）
                open_menu = None;
                drag = None;
                // 松手时的边缘抑制在 MouseUp 里按 `term_dragging` 处理 ——
                // 在这里设标记活不到下一帧（帧末会清掉）。
                if terminal_drag_select(&mut desktop, tr.as_ref(), mouse.0, mouse.1, true) {
                    term_dragging = true;
                }
            } else if let Some((idx, edge)) = edge_hit {
                // 窗口边缘 → 缩放（标题栏仍归拖动，所以上边不参与）
                open_menu = None;
                resize = begin_resize(&mut desktop, idx, edge);
                resize_origin = Some((mouse.0, mouse.1));
                resize_moved = false;
                drag = None;
                snap_zone = layout::Snap::None;
            } else if mouse.1 < layout::TOP_BAR as f32 {
                // 菜单栏只在松手的一次性点击上开合；按住 mouse_down 会每帧翻转。
                if click_pending {
                    let hit_menu = renderer
                        .menubar_menus
                        .iter()
                        .position(|r| r.contains(mouse.0, mouse.1));
                    if let Some(mi) = hit_menu {
                        open_menu = if open_menu == Some(mi) { None } else { Some(mi) };
                    } else if open_menu.is_some() {
                        open_menu = None;
                    }
                }
            } else if let Some((items, _)) = renderer.dropdown.clone() {
                // 下拉菜单项的点击同样只认松手的一次性信号。
                if click_pending {
                    if let Some(i) = items.iter().position(|r| r.contains(mouse.0, mouse.1)) {
                        let (t, r) = run_menu_item(&mut desktop, &mut undo, open_menu.unwrap_or(0), i);
                        if let Some(m) = t {
                            push_toast(&mut toast, &mut renderer.notifs, m, notifications::Kind::Info);
                        }
                        if let Some(r) = r {
                            ai_reply = Some((r, draw::BubbleKind::Ai, Instant::now()));
                        }
                    }
                    open_menu = None;
                }
            } else if let Some(icon) = renderer.dock_icons.iter().position(|r| r.contains(mouse.0, mouse.1)) {
                // 图标区间：内建 0..DOCK_BUILTINS → 已装应用 → 最后是"安装"向导（仅 Live ISO）
                if click_pending {
                    match dock_action(icon, &renderer.installed_apps, live_installer) {
                    DockAction::Builtin(i) => {
                        // 已有同类窗口就抬到前面（最小化的先恢复），别再叠一个。
                        // **按稳定应用身份查找**，不能按标题：文件管理器进入目录后
                        // 标题会变成目录名，英文界面下标题也不是 APP_TITLES 里的中文。
                        if let Some(msg) = open_or_focus_builtin(&mut desktop, i) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                    DockAction::Installed(id, name) => {
                        let app = draw::AppId::Installed(id.to_string());
                        match find_app_window(&desktop, &app) {
                            Some(idx) => {
                                restore_if_minimized(&mut desktop, idx);
                                activate_window(&mut desktop, idx);
                            }
                            None => {
                                if let Some(msg) = open_installed_app(&mut desktop, id, name) {
                                    push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                                }
                            }
                        }
                    }
                    DockAction::Installer => installer.open(),
                    DockAction::Nothing => {}
                }
                }
            } else if let Some((_, i)) = renderer
                .sidebar_hits
                .iter()
                .find(|(r, _)| r.contains(mouse.0, mouse.1))
                .copied()
            {
                // 侧栏导航只在松手的一次性点击上执行；按住会连续切换目录。
                if click_pending {
                    if let Some((label, path)) = desktop.sidebar.get(i).cloned() {
                        if let Some(msg) = navigate_to(&mut desktop, &path, &label, &label) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                }
            } else if let Some((_, path)) = renderer
                .crumb_hits
                .iter()
                .find(|(r, _)| r.contains(mouse.0, mouse.1))
                .cloned()
            {
                if click_pending {
                    let label = draw::path_leaf(&path);
                    if let Some(msg) = navigate_to(&mut desktop, &path, &label, &label) {
                        push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                    }
                }
            } else if renderer.file_up.contains(mouse.0, mouse.1) {
                // 返回上级目录：同样只在松手点击时执行，按住会连跳多级
                if click_pending {
                    open_menu = None;
                    if let Some(msg) = go_up(&mut desktop) {
                        push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                    }
                }
            } else if let Some((_, idx)) = renderer.file_cells.iter().find(|(r, _)| r.contains(mouse.0, mouse.1)).copied() {
                // 文件管理器图标：点一次选中，再点一次打开。
                // 用"二次点击"而不是双击，是为了不引入双击计时器（那会让单击延迟生效）。
                //
                // **必须只看一次性 click_pending，不能把 mouse_down 当作点击**：
                // mouse_down 是电平信号，按住期间每帧为真。一次普通点击按住约 100ms，
                // 渲染循环会跑好几帧 —— 第 1 帧选中，之后每帧都 open_entry，
                // 一次点击就会叠出一串预览窗口（用户实测截图里的 arch 多窗）。
                // 这个分支同时负责"吃掉命中"，所以按住时仍进入，但不重复触发动作。
                open_menu = None;
                if click_pending {
                    // §5.12 多选：修饰键在**点击那一刻**读（键盘事件里没有鼠标的修饰键）。
                    // Shift 调区间、Ctrl 加减一项，两者都**不打开** —— 调整选择时顺手
                    // 开一堆窗口，是这个交互最容易被骂的地方。
                    let m = input::mods();
                    if m.shift {
                        desktop.sel.shift_click(idx);
                    } else if m.ctrl {
                        desktop.sel.ctrl_click(idx);
                    } else if desktop.sel.count() == 1 && desktop.sel.cursor() == Some(idx) {
                        // 单选状态下再点同一格 = 打开（既定的"点两次打开"）
                        if let Some(msg) = open_entry(&mut desktop, idx) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    } else {
                        // 多选时无修饰键点某一格：收回成单选（与主流一致，
                        // 也比"打开其中一个"安全 —— 用户此刻多半是想清掉选择）
                        desktop.sel.click(idx);
                    }
                }
            } else if click_pending && app_browser::click(&mut desktop, mouse.0, mouse.1, &ai_tx) {
                // 网页正文里的链接：点中就打开（与 Tab+Enter 同一条路径 ——
                // 一样记历史、一样重新过 aetherd 的三道闸）。
                // **只在松手那一下**：按住期间每帧都触发会连着开好几页。
                // 点在空白处时 `click` 返回 false，落到下面的"抬窗口"分支。
                open_menu = None;
            } else {
                open_menu = None;
                // 菜单/Dock 是覆盖层：按在它们上面时不要顺手抬起底下的窗口
                if !over_dropdown && !over_dock && !renderer.control_open {
                    for i in (0..desktop.wins.len()).rev() {
                        let r = desktop.wins[i].rect;
                        let title_hit = draw::Rect { x: r.x, y: r.y, w: r.w, h: metric::TITLE_HIT_H };
                        let body_hit = r.contains(mouse.0, mouse.1);
                        if title_hit.contains(mouse.0, mouse.1) || body_hit {
                            let clicked = desktop.wins.remove(i);
                            desktop.wins.push(clicked);
                            desktop.active = desktop.wins.len() - 1;
                            // 只有标题栏能起拖；正文点击只抬升。以前正文也会起拖，
                            // 点击预览正文后轻微移动就会把整个窗口拖走。
                            if mouse_down && title_hit.contains(mouse.0, mouse.1) {
                                // 按下只起拖；真移动超过阈值后才脱离平铺（见上面的
                                // MouseMove 分支），否则点一下标题栏就会把窗口踢出布局。
                                let wi = desktop.wins.len() - 1;
                                drag = Some((wi, mouse.0, mouse.1));
                                drag_origin = (mouse.0, mouse.1);
                                drag_moved = false;
                            }
                            break;
                        }
                    }
                }
            }
            }
        }

        // ---- 4. 布局目标 → 缓动动画 ----
        let lay = desktop.layout;
        let work = layout::work_area(w, h);
        let tiled = layout::tiled_targets(desktop.wins.len(), lay, work);
        for (i, win) in desktop.wins.iter_mut().enumerate() {
            if lay != layout::Layout::Float && !win.floating && !is_minimized(win) {
                win.target = tiled[i];
            }
            if let Some(tg) = win.target {
                const EASE: f32 = 0.22;
                win.rect.x = draw::lerp(win.rect.x as f32, tg.x as f32, EASE).round() as i32;
                win.rect.y = draw::lerp(win.rect.y as f32, tg.y as f32, EASE).round() as i32;
                win.rect.w = draw::lerp(win.rect.w as f32, tg.w as f32, EASE).round() as i32;
                win.rect.h = draw::lerp(win.rect.h as f32, tg.h as f32, EASE).round() as i32;
                let settled = (win.rect.x - tg.x).abs() < 2
                    && (win.rect.y - tg.y).abs() < 2
                    && (win.rect.w - tg.w).abs() < 2
                    && (win.rect.h - tg.h).abs() < 2;
                if settled {
                    win.rect = tg;
                    win.target = None;
                }
            }
        }

        let snap_preview = drag
            .filter(|_| snap_zone != layout::Snap::None)
            .map(|_| layout::rect(snap_zone, work));
        let toast_now = match toast.take() {
            Some((msg, t0)) if t0.elapsed().as_secs_f32() < 1.6 => {
                Some((msg, t0.elapsed().as_secs_f32()))
            }
            _ => None,
        };
        let reply_now = match ai_reply.take() {
            Some((msg, kind, t0)) if t0.elapsed().as_secs_f32() < 6.0 => {
                Some((msg, kind, t0.elapsed().as_secs_f32()))
            }
            _ => None,
        };
        let confirm_ui = confirm.as_ref().map(|(req, echo)| draw::ConfirmUi {
            tool: &req.tool,
            level: req.level,
            arguments: &req.arguments,
            consequence: &req.consequence,
            echo_required: req.echo_required.as_deref(),
            echo_input: echo,
        });
        // 拼音串归谁画：焦点在客户端窗口、且那边开了 `zwp_text_input_v3` 时，
        // 客户端自己画在它的光标处；合成器再画一条就是屏幕上两个拼音串。
        let ime_in_client = match (wayland_srv.as_ref(), wayland_kbd) {
            (Some(srv), Some((conn, _))) => ime.enabled() && srv.text_input_enabled(conn),
            _ => false,
        };
        let ui = draw::UiState {
            snap: snap_preview,
            toast: toast_now.as_ref().map(|(m, a)| (m.text(), *a)),
            ai_input: &ai_input,
            ai_cursor: ai_cursor.pos(),
            ime: &ime,
            // 谁在吃键盘：候选框只在该输入框那里画一次。顺序与 Char 事件的分流
            // **一致**（文件名框 → 口令框 → 审计搜索框 → 指令条），两处顺序不同
            // 就会出现"字进了搜索框、候选框画在指令条上方"这种错位。
            text_focus: text_focus(
                files_edit_active(&desktop),
                renderer.pass_form.editing(),
                renderer.audit_editing,
            ),
            ime_owned_by_client: ime_in_client,
            // 确认弹窗打开时指令条同时失焦：键盘已经归弹窗
            ai_focused: confirm.is_none(),
            ai_thinking: thinking,
            ai_status,
            ai_reply: reply_now.as_ref().map(|(m, k, a)| (m.as_str(), *k, *a)),
            // 真实音频状态（批次 K-2）：探测过一次，这里只读缓存，不在每帧起子进程
            audio_label: audio.state().label(crate::i18n::is_en()),
            audio_volume: audio.volume_pct(),
            audio_enabled: audio.state().controls_enabled(),
            mouse,
            mouse_down,
            open_menu,
            show_installer: live_installer,
            installer: installer.snapshot(),
            confirm: confirm_ui,
        };

        // ---- 5. 渲染 + 软件光标 + 上屏 ----
        refresh_apps_throttled(&mut renderer, &mut last_apps_scan);
        // 把真实的输入法状态同步给渲染器：控制中心的开关要显示它（真值在 `ime` 里）
        renderer.ime_on = ime.enabled();
        renderer.render_frame(&mut buf, w, h, t, &desktop, &ui, tr.as_ref());
        // 光标形态（P2 遗留补齐）：悬停在窗口边缘时给缩放双头箭头 —— 此前光标恒为箭头，
        // 用户不可能知道边缘能拖。判定复用与缩放**同一份** topmost_edge（6px 抓取带），
        // 提示与实际行为必须一致。菜单栏/Dock 覆盖层上不显示缩放光标。
        let edge_cursor = if mouse.1 < layout::TOP_BAR as f32
            || renderer.control_open
            || renderer.dock_icons.iter().any(|r| r.contains(mouse.0, mouse.1))
            || renderer
                .dropdown
                .as_ref()
                .map(|(items, _)| items.iter().any(|r| r.contains(mouse.0, mouse.1)))
                .unwrap_or(false)
            || (focused_terminal(&desktop)
                && active_term_contains(&desktop, tr.as_ref(), mouse.0, mouse.1))
        {
            None
        } else {
            topmost_edge(&desktop, mouse.0, mouse.1)
        };
        match edge_cursor {
            Some((_, Edge::Left | Edge::Right)) => {
                draw::draw_resize_cursor(&mut buf, w, h, mouse.0, mouse.1, true)
            }
            Some((_, _)) => draw::draw_resize_cursor(&mut buf, w, h, mouse.0, mouse.1, false),
            None => draw::draw_cursor(&mut buf, w, h, mouse.0, mouse.1),
        }
        fb.blit_dirty(&buf, w, h);
        // 点击锁存只对本帧有效
        click_pending = false;
        suppress_edge_on_click_release = false;

        frames += 1;
        // 心跳：确认渲染循环在持续推进（串口/文本控制台可见）
        if frames == 1 {
            println!("aether-compositor: 已渲染 1 帧");
            tty_log("首帧已写入 /dev/fb0");
        } else if frames.is_multiple_of(100) {
            println!("aether-compositor: 已渲染 {frames} 帧");
        }
        // 帧率：按目标周期**补足**剩余时间，而不是固定睡 100ms。
        // 固定 100ms 会把帧率压到 5-6fps（渲染本身还要几十 ms），而鼠标指针
        // 只在渲染帧里更新 —— 这正是"鼠标很卡"的直接原因。
        // 渲染超出预算时不睡：跑满 CPU，让交互尽快跟上。
        const TARGET_FRAME_MS: u128 = 33; // ≈30fps
        let spent = frame_start.elapsed().as_millis();
        if spent < TARGET_FRAME_MS {
            std::thread::sleep(Duration::from_millis((TARGET_FRAME_MS - spent) as u64));
        }
    }
}
