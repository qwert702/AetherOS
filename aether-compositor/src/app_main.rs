//! 桌面主循环与事件分发（从 main.rs 拆出，2026-10-24；行为不变）。

use super::*;

pub(crate) fn main() -> anyhow::Result<()> {
    // 主题：**明亮（纯白）为产品默认**，用户可在设置中心「外观」或控制中心切换。
    // 必须在任何绘制之前定好——色板在绘制期只读。
    // 优先级：显式 `--theme`（走查/调试用）> 用户设置 > 默认明亮。
    let argv: Vec<String> = std::env::args().collect();
    let theme = argv.iter().position(|a| a == "--theme").and_then(|i| argv.get(i + 1));
    let mode = match theme.map(|s| s.as_str()) {
        Some("dark") => draw::theme::color::Mode::Dark,
        Some("light") => draw::theme::color::Mode::Light,
        _ => {
            // 读用户设置（读不到就是默认值 = 明亮）
            let saved = settings::Settings::load(settings::SETTINGS_PATH, text::tz_offset_min());
            // 语言也要在**第一帧之前**生效，否则开机会先闪一屏中文（§3.5）。
            crate::i18n::set_lang(crate::i18n::Lang::from_locale(saved.locale));
            // 无障碍设置与主题一起应用（§3.4）：高对比度也要在**第一帧之前**生效，
            // 否则开机瞬间会闪一下低对比界面。
            draw::theme::color::set_high_contrast(saved.high_contrast);
            // §3.4 字号也要在**第一帧之前**生效（否则开机会先闪一屏 100%，再跳成 125%）
            draw::theme::ui::set_scale_pct(saved.ui_scale_pct);
            if saved.dark_mode {
                draw::theme::color::Mode::Dark
            } else {
                draw::theme::color::Mode::Light
            }
        }
    };
    draw::theme::color::set_mode(mode);

    // §4.1 自动 e2e：`--e2e` 从 stdin 读动作脚本，无界面执行后输出 JSONL 并退出。
    // **必须排在 fbdev 分派之前**：这条路径不该需要显示设备（否则 CI 里跑不了）。
    if argv.iter().any(|a| a == "--e2e") {
        use std::io::Read;
        let mut script = String::new();
        std::io::stdin().read_to_string(&mut script)?;
        let mut desktop = demo_desktop();
        let mut undo = UndoStack::new();
        let mut spaces: spaces::Spaces<draw::Win> = spaces::Spaces::new();
        for line in run_e2e_script(&script, &mut desktop, &mut undo, &mut spaces) {
            println!("{line}");
        }
        return Ok(());
    }

    // AetherOS 系统内：直接绘制到 Linux framebuffer（无输入，演示桌面）
    #[cfg(target_os = "linux")]
    if std::path::Path::new("/dev/fb0").exists() && !std::env::args().any(|a| a == "--preview") {
        return fbdev_app::run_fbdev();
    }

    // 截图自检模式：`--shot [1-4]` 渲染指定布局单帧后退出
    //
    // 这个模式不依赖 minifb：它只画一帧并写 BMP。允许 Linux 构建使用，
    // 是为了能在无显示设备/CI 里做设置页与缩放档的视觉走查；不能因为
    // Linux 的系统内路径走 fbdev，就把唯一的无头审图入口也关掉。
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--shot") {
        // `--scale 100|125|150`（§2.4）：走查直接渲染指定缩放档。
        // **不写设置文件** —— 走查不该改用户配置；合法档位由 `ui::set_scale_pct` 吸附。
        // `--report-overflow`：渲染完打印"超过内容区宽度的文字"（只读走查，见附录 DP）。
        let report_overflow = args.iter().any(|a| a == "--report-overflow");
        let report_cjk = args.iter().any(|a| a == "--report-cjk");
        if let Some(pct) = args
            .iter()
            .position(|a| a == "--scale")
            .and_then(|i| args.get(i + 1))
            .and_then(|s| s.parse::<u16>().ok())
        {
            draw::theme::ui::set_scale_pct(pct);
        }
            // `--lang en|zh`：走查直接渲染指定语言。**不写设置文件**（与 --scale 同一约定）。
            // 为什么需要它：界面支持中英双语，而**英文文案宽度不同** —— 布局问题可能是英文专属的，
            // 而几何/空白/像素这些判据全是中文跑出来的（审计附录 DL）。
            if let Some(pos) = args.iter().position(|a| a == "--lang") {
                if let Some(v) = args.get(pos + 1) {
                    let en = v.eq_ignore_ascii_case("en");
                    crate::i18n::set_lang(if en { crate::i18n::Lang::En } else { crate::i18n::Lang::Zh });
                }
            }
        let lay = args
            .get(pos + 1)
            .and_then(|s| s.parse::<usize>().ok())
            .map(layout::for_key)
            .unwrap_or(Layout::TwoCol);
        let mut buf = vec![0u32; WIDTH * HEIGHT];
        let mut desktop = demo_desktop();
        desktop.layout = lay;
        // `--settings`：打开设置中心再截图（设置窗口不在默认演示桌面上）。
        // 走查图用 `AETHER_FAKE_UTC` 固定时钟，否则顶栏与设置页预览每分钟都会变。
// 注意（2026-10-04 实测，见审计附录 CD.3）：**固定时钟不等于输出可复现** ——
// 这些界面还会去探真实运行时状态（音频探测、AI 状态等），所以同一构建连跑两遍，
// 仍有若干档的 BMP 不同。**要拿 `--shot` 当自动化的像素回归判据，得先给它一个
// "确定模式"**（把所有运行时探针换成夹具值）；在那之前它只适合人眼看走查图。
        if args.iter().any(|a| a == "--settings") {
            let _ = open_app(&mut desktop, 4);
        }
        // `--desktop-only`：清空演示窗口，走查**默认桌面**（无窗口 + 桌面图标）
        if args.iter().any(|a| a == "--desktop-only") {
            desktop.wins.clear();
            desktop.active = 0;
        }
        // `--control-center`：展开控制中心再截图（状态簇面板的视觉走查）
        snap_now(&mut desktop, lay);
        let tr = text::TextRenderer::load();
        let mut renderer = draw::Renderer::new(WIDTH, HEIGHT);
        // 截图走查必须把**全局主题模式**与 Renderer 自己的设置对齐。
        // 真实启动路径在 main() 开头按同一份 settings 设过；`--shot` 直接造了
        // Renderer::new（Settings::default 是浅色），而进程启动时可能已被本机
        // settings.json 设成深色——不对齐就会出现"浅色壁纸 + 深色窗口"的假截图。
        // 应用商店的目录在启动时扫一次：这样 `--settings-page 8` 的走查图
        // 和真机第一次进页面看到的是同一份状态，而不是永远停在“正在扫描…”。
        renderer.store.refresh(&crate::store::catalog_dir(), &apps_root());
        let shot_dark = args.iter().any(|a| a == "--dark") || renderer.settings.dark_mode;
        draw::theme::color::set_mode(if shot_dark {
            draw::theme::color::Mode::Dark
        } else {
            draw::theme::color::Mode::Light
        });
        renderer.settings.dark_mode = shot_dark;
        // `--control-center`：展开控制中心再截图（状态簇面板的视觉走查）。
        // **必须在 renderer 建好之后**设置（它在 Renderer 上，不在 Desktop 上）。
        if args.iter().any(|a| a == "--control-center") {
            renderer.control_open = true;
        }
        // `--settings-page N`：设置窗口打开后切到第 N 页（走查各页的视觉基线）。
        // 索引与 `settings::PAGES` 一致；夹一次上限，越界会静默拍成别的页。
        // `--control-scroll N`：走查控制中心**滚到底**的样子 —— 滚轮事件在 --shot 里
        // 发不出来，没有它就没法把滚动后的状态渲出来看。只为可观测，不写设置。
        if let Some(pos) = args.iter().position(|a| a == "--control-scroll") {
            if let Some(n) = args.get(pos + 1).and_then(|s| s.parse::<i32>().ok()) {
                renderer.control_scroll = n.max(0);
            }
        }
        if let Some(pos) = args.iter().position(|a| a == "--settings-page") {
            if let Some(n) = args.get(pos + 1).and_then(|s| s.parse::<usize>().ok()) {
                let n_pages = settings::PAGES.len();
                renderer.settings_page = if n_pages == 0 { 0 } else { n.min(n_pages - 1) };
            }
        }
        // `--settings-page-name <中文页名>`：**按名字**选页。
        //
        // 走了查的门禁脚本原来用 `--settings-page 5` 这种下标 —— 下标不是身份：
        // 2026-12-11 发现 `host-ui-light-settings-net.png` 拍的是「关于」页
        // （中间插过页，5 早就不是「网络」了），而门禁一直在比它、一直在过。
        // 名字对不上就**大声失败**并列出可用页名：默不作声地拍错页，正是这个 bug 的成因。
        if let Some(pos) = args.iter().position(|a| a == "--settings-page-name") {
            let want = args.get(pos + 1).map(|s| s.as_str()).unwrap_or("");
            match settings::PAGES.iter().position(|p| p.title == want) {
                Some(i) => renderer.settings_page = i,
                None => {
                    let names: Vec<&str> = settings::PAGES.iter().map(|p| p.title).collect();
                    eprintln!(
                        "--settings-page-name 「{want}」不是一页；可用：{}",
                        names.join(" / ")
                    );
                    std::process::exit(2);
                }
            }
        }
        // §3.9 存储页的走查数据：**固定夹具**。
        //
        // 这一页的数字来自真实的主目录（各机器都不同），直接截就是一张
        // "只在这台机器上成立"的基线。走查要的是布局与配色，所以给一份
        // 固定数据；真机上的路径（后台扫描）一字不改。
        if settings::PAGES
            .get(renderer.settings_page)
            .map(|p| p.title == "存储")
            .unwrap_or(false)
        {
            renderer.storage_root = "/home/aether".to_string();
            renderer.storage_items = vec![
                (".cache".to_string(), 6_442_450_944),
                ("Projects".to_string(), 3_221_225_472),
                ("Downloads".to_string(), 1_073_741_824),
                ("Pictures".to_string(), 536_870_912),
                ("Documents".to_string(), 268_435_456),
                (".local".to_string(), 134_217_728),
            ];
            renderer.storage_loaded = true;
            renderer.storage_scanning = false;
        }
        // `--settings-scroll N`：把设置正文滚到 N 像素再截图（走查可滚动页面用）。
        if let Some(pos) = args.iter().position(|a| a == "--settings-scroll") {
            if let Some(n) = args.get(pos + 1).and_then(|s| s.parse::<i32>().ok()) {
                renderer.settings_scroll = n.max(0);
                renderer.settings_scroll_page = renderer.settings_page;
            }
        }
        let sample_input = "把窗口排成两列";
        // `--ime`：走查输入法候选框（预置 "nihao" → 候选「你好」）
        let shot_ime = if args.iter().any(|a| a == "--ime") {
            let mut i = ime::Ime::default();
            i.toggle();
            for c in "nihao".chars() {
                i.push(c);
            }
            i
        } else {
            ime::Ime::default()
        };
        let sample_reply = "好的，已把窗口排成两列。";
        // `--mouse X Y`：把指针放到指定位置，便于截图覆盖悬停态（红绿灯符号、Dock hover…）
        let mouse = args
            .iter()
            .position(|a| a == "--mouse")
            .and_then(|i| {
                let x = args.get(i + 1)?.parse::<f32>().ok()?;
                let y = args.get(i + 2)?.parse::<f32>().ok()?;
                Some((x, y))
            })
            .unwrap_or(if args.contains(&"--menu".to_string()) { (700.0, 120.0) } else { (0.0, 0.0) });
        // `--installer`：渲染安装向导单帧（视觉走查用，非真实会话）
        let demo_disks = vec![("/dev/vda".to_string(), 20_480u64), ("/dev/vdb".to_string(), 8_192)];
        let installer = args.iter().any(|a| a == "--installer").then(|| draw::InstallerUi {
            disks: &demo_disks,
            selected: 0,
            phase: draw::InstallerPhase::Idle,
            message: None,
        });
        // `--confirm [2|3]`：渲染 L2+ 权限确认弹窗；加 `--echo` 预填回显（走查匹配态）
        let confirm_level = args
            .iter()
            .position(|a| a == "--confirm")
            .map(|i| args.get(i + 1).and_then(|s| s.parse::<u8>().ok()).unwrap_or(3));
        let demo_args: Vec<(String, String)> = vec![("disk".to_string(), "/dev/vda".to_string())];
        let echo_seed: &str = if args.iter().any(|a| a == "--echo") { "/dev/vda" } else { "" };
        let confirm = confirm_level.map(|level| draw::ConfirmUi {
            tool: "install_disk",
            level,
            arguments: &demo_args,
            consequence: "整盘覆盖写入：目标磁盘上的分区表与所有数据将被永久删除，不可恢复。",
            echo_required: if level >= 3 { Some("/dev/vda") } else { None },
            echo_input: echo_seed,
        });
        // `--ai-status local|cloud|offline`：顶栏 AI 三态走查（4.1 验收依据）
        let ai_status = match args.iter().position(|a| a == "--ai-status").and_then(|i| args.get(i + 1)) {
            Some(s) if s == "cloud" => draw::AiStatus::Cloud,
            Some(s) if s == "offline" => draw::AiStatus::Offline,
            _ => draw::AiStatus::Local,
        };
        // `--bubble user|ai|tool`：三类回复气泡走查（4.2 验收依据）
        let sample_bubble = match args.iter().position(|a| a == "--bubble").and_then(|i| args.get(i + 1)) {
            Some(s) if s == "user" => draw::BubbleKind::User,
            Some(s) if s == "tool" => draw::BubbleKind::Tool,
            _ => draw::BubbleKind::Ai,
        };
        let ui = draw::UiState {
            snap: None,
            toast: None,
            ai_input: sample_input,
            ime: &shot_ime,
            ai_cursor: sample_input.chars().count(),
            ai_focused: true,
            ai_thinking: args.iter().any(|a| a == "--thinking"),
            ai_status,
            ai_reply: Some((sample_reply, sample_bubble, 0.5)),
            mouse,
            mouse_down: false,
            // 截图/预览模式没有真实音频栈：如实标"未检测"并禁用控件（不画假滑块）
            audio_label: "未检测到音频（预览模式）",
            audio_volume: 0,
            audio_enabled: false,
            open_menu: if args.contains(&"--menu".to_string()) { Some(2) } else { None },
            show_installer: args.iter().any(|a| a == "--installer"),
            installer,
            confirm,
        };
        // 单帧输出必须先把壁纸补全（交互路径是分帧生成的）
        renderer.prepare_background(WIDTH, HEIGHT, 1.2);
        if report_cjk { if let Some(t) = tr.as_ref() { t.set_cjk_report(true); } }
        // 判据 ⑧ 的精确版：让渲染器登记文字带区（附录 GE）
        if args.iter().any(|a| a == "--dump-layout") {
            if let Some(t) = tr.as_ref() {
                t.set_band_report(true);
            }
        }
        renderer.render_frame(&mut buf, WIDTH, HEIGHT, 1.2, &desktop, &ui, tr.as_ref());
        // 只读走查报表：哪些文字超过内容区宽度（不改变绘制结果，见附录 DP）
        if report_overflow {
            if let Some(t) = tr.as_ref() {
                for (s, over) in t.take_over_hits() {
                    println!("OVERFLOW {over:.1}px {s}");
                }
            }
        }
                if report_cjk {
                    if let Some(t) = tr.as_ref() {
                        for s in t.take_cjk_hits() {
                            println!("CJK {s}");
                        }
                    }
                }
        draw::write_bmp("preview.bmp", &buf, WIDTH, HEIGHT)?;
        // `--dump-layout`（§2.4 的几何判据）：把这一帧登记过的矩形打成 JSON。
        //
        // 为什么需要它：像素比对能证明"没变"，但证明不了"内容在框里"。
        // 缩放最容易出的问题是**溢出**，而那是纯几何问题 —— 用断言查比用人眼看可靠。
        if args.iter().any(|a| a == "--dump-layout") {
            let work = layout::work_area(WIDTH, HEIGHT);
            let texts: Vec<serde_json::Value> = tr
                .as_ref()
                .map(|t| t.take_bands())
                .unwrap_or_default()
                .into_iter()
                .map(|(x0, y0, x1, y1, s, win, clip)| {
                    let c = clip.map(|(cx0, cy0, _, _)| (cx0, cy0));
                    serde_json::json!({"x": x0, "y": y0, "w": x1 - x0, "h": y1 - y0, "text": s, "win": win, "clip": c})
                })
                .collect();
            let hits: Vec<serde_json::Value> = renderer
                .settings_hits
                .iter()
                .map(|(r, h)| {
                    serde_json::json!({"x": r.x, "y": r.y, "w": r.w, "h": r.h, "kind": format!("{h:?}")})
                })
                .collect();
            let wins: Vec<serde_json::Value> = desktop
                .wins
                .iter()
                .map(|w| {
                    serde_json::json!({
                        "title": w.title, "x": w.rect.x, "y": w.rect.y, "w": w.rect.w, "h": w.rect.h
                    })
                })
                .collect();
            // 窗口类界面的命中区也一起吐出来 —— 它们同样是"可点的东西"，
            // 同样不该越界或互相压住。
            let mut widgets: Vec<serde_json::Value> = Vec::new();
            let mut push = |group: &str, kind: String, r: &Rect| {
                widgets.push(serde_json::json!({
                    "group": group, "kind": kind, "x": r.x, "y": r.y, "w": r.w, "h": r.h
                }));
            };
            for r in &renderer.dock_icons {
                push("dock", "icon".to_string(), r);
            }
            for (r, h) in &renderer.control_hits {
                push("control", format!("{h:?}"), r);
            }
            for (r, i) in &renderer.sidebar_hits {
                push("files-sidebar", format!("item-{i}"), r);
            }
            for (r, s) in &renderer.crumb_hits {
                push("files-crumb", s.clone(), r);
            }
            for (r, i) in &renderer.music_hits {
                push("music-rows", format!("row-{i}"), r);
            }
            for (id, min, zoom, close) in &renderer.window_lights {
                // 走查输出仍用**下标**做可读标签：id 是进程内单调计数，写进
                // 快照会让每次运行的 LAYOUT 都不可比。
                let wi = desktop
                    .wins
                    .iter()
                    .position(|w| w.id == *id)
                    .unwrap_or(0);
                push("window-lights", format!("win{wi}-close"), close);
                push("window-lights", format!("win{wi}-min"), min);
                push("window-lights", format!("win{wi}-max"), zoom);
            }
            let snap = serde_json::json!({
                "w": WIDTH,
                "h": HEIGHT,
                "work": {"x": work.x, "y": work.y, "w": work.w, "h": work.h},
                "wins": wins,
                "hits": hits,
                "texts": texts,
                "widgets": widgets,
            });
            // 加个前缀，方便脚本从"preview.bmp written"之类输出里认出来
            println!("LAYOUT {snap}");
        }
        println!("preview.bmp written (layout: {})", lay.label());
        return Ok(());
    }

    // 帧耗时基准：`--bench [N]` 连续渲染 N 帧，输出**平均/最差/P99**，并按阈值给退出码。
    //
    // 只测 **CPU 侧绘制成本**（不上屏）—— 这是门禁能稳定的前提：
    // 上屏路径依赖真实显示设备，那种数字在 CI 里没有可比性。
    //
    // 它**刻意放在 fbdev 分支之前**（§4.2）：早先它排在后面且只编非 Linux，
    // 于是 Linux CI 永远跑不到它 —— 一个"只在开发机上存在"的门禁等于没有门禁。
    // 注意用 `argv` 而不是 `args`：后者只在非 Linux 分支里存在，而这批把本块挪到了
    // 平台无关的位置 —— **musl 检查当场抓出来**（Windows 构建看不到这个作用域差异）。
    if let Some(pos) = argv.iter().position(|a| a == "--bench") {
        let n: u32 = argv.get(pos + 1).and_then(|s| s.parse().ok()).unwrap_or(120);
        let shot_ime = ime::Ime::default();
        let mut buf = vec![0u32; WIDTH * HEIGHT];
        let mut desktop = demo_desktop();
        desktop.layout = Layout::TwoCol;
        snap_now(&mut desktop, Layout::TwoCol);
        let tr = text::TextRenderer::load();
        let ui = draw::UiState {
            snap: None,
            toast: None,
            ai_input: "把窗口排成两列",
            ime: &shot_ime,
            ai_cursor: "把窗口排成两列".chars().count(),
            ai_focused: true,
            ai_thinking: false,
            ai_status: draw::AiStatus::Local,
            ai_reply: Some(("好的，已把窗口排成两列。", draw::BubbleKind::Ai, 0.5)),
            mouse: (640.0, 400.0),
            mouse_down: false,
            // 截图/预览模式没有真实音频栈：如实标"未检测"并禁用控件（不画假滑块）
            audio_label: "未检测到音频（预览模式）",
            audio_volume: 0,
            audio_enabled: false,
            open_menu: None,
            show_installer: false,
            installer: None,
            confirm: None,
        };

        // 壁纸整屏生成单独计时：交互路径已改为分帧摊开（每帧 64 行），
        // 这里量的是"整屏一次算完"的原始成本，用于判断还要不要继续优化。
        let mut fresh = draw::Renderer::new(WIDTH, HEIGHT);
        let t_bg = std::time::Instant::now();
        fresh.prepare_background(WIDTH, HEIGHT, 1.2);
        let bg_ms = t_bg.elapsed().as_secs_f64() * 1000.0;
        let t_frame = std::time::Instant::now();
        fresh.render_frame(&mut buf, WIDTH, HEIGHT, 1.2, &desktop, &ui, tr.as_ref());
        let first_ms = t_frame.elapsed().as_secs_f64() * 1000.0;

        // 交互路径的真实首帧：不分帧前这里要 0.4–0.6 秒（开机第一眼就是卡死），
        // 现在只生成 64 行壁纸。这一行就是"分帧"改动的验收数字。
        let mut inc = draw::Renderer::new(WIDTH, HEIGHT);
        let t_inc = std::time::Instant::now();
        inc.render_frame(&mut buf, WIDTH, HEIGHT, 1.2, &desktop, &ui, tr.as_ref());
        let inc_first = t_inc.elapsed().as_secs_f64() * 1000.0;

        let mut renderer = draw::Renderer::new(WIDTH, HEIGHT);
        renderer.prepare_background(WIDTH, HEIGHT, 1.2);
        for _ in 0..3 {
            renderer.render_frame(&mut buf, WIDTH, HEIGHT, 1.2, &desktop, &ui, tr.as_ref());
        }
        // **逐帧计时**（不是"总时间 ÷ 帧数"）：门禁要的是"最差那一帧"，
        // 而平均值会把偶发的长帧摊平 —— 用户感觉到的卡顿恰恰是长帧。
        let mut per_frame: Vec<f64> = Vec::with_capacity(n as usize);
        for i in 0..n {
            let t1 = std::time::Instant::now();
            renderer.render_frame(
                &mut buf, WIDTH, HEIGHT, 1.2 + i as f32 * 0.016, &desktop, &ui, tr.as_ref(),
            );
            draw::draw_cursor(&mut buf, WIDTH, HEIGHT, 640.0, 400.0);
            per_frame.push(t1.elapsed().as_secs_f64() * 1000.0);
        }
        // 平均值直接用逐帧计时求和（与分位数同一份数据，避免两套数字打架）
        let per = if per_frame.is_empty() {
            0.0
        } else {
            per_frame.iter().sum::<f64>() / per_frame.len() as f64
        };
        // 分位数：先排序再取（n 只有几百，不值得上选择算法）
        let mut sorted = per_frame.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let worst = sorted.last().copied().unwrap_or(0.0);
        let pick = |q: f64| -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let idx = ((sorted.len() as f64 - 1.0) * q).round() as usize;
            sorted[idx.min(sorted.len() - 1)]
        };
        let p50 = pick(0.50);
        let p99 = pick(0.99);
        // 分帧生成：整屏行数 ÷ 每帧行数
        let bg_frames = (HEIGHT as f64 / draw::BG_ROWS_PER_FRAME as f64).ceil();
        println!("bench @ {WIDTH}x{HEIGHT}（两列 + 鼠标）");
        println!("  壁纸整屏生成（一次性）: {bg_ms:.2} ms");
        println!("  分帧后单帧增量: ≈{:.2} ms（{bg_frames:.0} 帧铺完，不再阻塞首帧）", bg_ms / bg_frames);
        println!("  **交互路径首帧**: {inc_first:.2} ms（分帧生效；改动前 = 首帧 + 整屏生成）");
        println!("  首帧（壁纸已就绪）: {first_ms:.2} ms");
        println!("  稳态 {n} 帧: 平均 {per:.2} ms/帧 → 上限 {:.0} fps", 1000.0 / per);
        println!("  理论 30fps 预算 33.3ms/帧，当前占用 {:.0}%", per / 33.3 * 100.0);
        // §4.2 门禁看这三行：平均值会骗人，**P99 才是"会不会卡一下"**
        println!("  逐帧分位: P50 {p50:.2} ms · **P99 {p99:.2} ms** · 最差 {worst:.2} ms");
        // 阈值可由环境变量覆盖：CI 机器比开发机慢/吵，硬编码一个数会把门禁变成噪声源
        let limit: f64 = std::env::var("AETHER_BENCH_MAX_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(16.0);
        if p99 > limit {
            println!("  [FAIL] P99 {p99:.2} ms 超过阈值 {limit:.2} ms（AETHER_BENCH_MAX_MS 可调）");
            std::process::exit(1);
        }
        println!("  [OK] P99 在阈值 {limit:.2} ms 之内");
        return Ok(());
    }

    // G3 脏区上屏基准：全量 vs 局部脏区拷贝，多分辨率/多字号缩放。
    // 只测软件缓冲拷贝成本（不上真实 fbdev）——真机帧缓冲的写入带宽另算，见报告标注。
    if let Some(pos) = argv.iter().position(|a| a == "--damage-bench") {
        let n: u32 = argv.get(pos + 1).and_then(|s| s.parse().ok()).unwrap_or(200);
        let resolutions: [(usize, usize); 2] = [(1920, 1080), (3840, 2160)];
        let scales: [u32; 2] = [100, 150];
        println!("damage-bench（软件缓冲拷贝基准；非真机 fbdev 数据），每格 {n} 次");
        for &(w, h) in &resolutions {
            for &scale in &scales {
                let k = scale as f32 / 100.0;
                let src = vec![0x2a6fb0_u32; w * h];
                let mut dst = vec![0u32; w * h];
                let screen = draw::Rect { x: 0, y: 0, w: w as i32, h: h as i32 };
                // 代表性脏区：顶部菜单栏条带 + 一个窗口 + 软件光标
                let menu = draw::Rect { x: 0, y: 0, w: w as i32, h: 28 };
                let win = draw::Rect {
                    x: (w as f32 * 0.10) as i32,
                    y: (h as f32 * 0.15) as i32,
                    w: (620.0 * k) as i32,
                    h: (500.0 * k) as i32,
                };
                let cursor = draw::Rect { x: (w / 2) as i32, y: (h / 2) as i32, w: 24, h: 24 };
                let mut damage = draw::Damage::empty();
                damage.mark(menu, screen);
                damage.mark(win, screen);
                damage.mark(cursor, screen);
                let dirty = damage.dirty_pixels();

                let t0 = std::time::Instant::now();
                for _ in 0..n {
                    draw::present_full(&mut dst, &src, w, h);
                }
                let full_ms = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;

                let t1 = std::time::Instant::now();
                for _ in 0..n {
                    draw::present_rects(&mut dst, &src, w, h, damage.rects());
                }
                let part_ms = t1.elapsed().as_secs_f64() * 1000.0 / n as f64;
                let ratio = dirty as f64 / (w * h) as f64 * 100.0;
                println!(
                    "  {w}x{h} @ {scale}%: 全量 {full_ms:.3} ms/帧 · 局部 {part_ms:.3} ms/帧 · 脏区 {dirty} px ({ratio:.1}%) · 局部/全量 {:.2}x",
                    part_ms / full_ms.max(1e-9)
                );
            }
        }
        return Ok(());
    }

    // 字体标本模式：`--fonttest` 渲染 11–15px 中英文/粗细同屏单帧（文字渲染质量调参用）
    #[cfg(not(target_os = "linux"))]
    if args.iter().any(|a| a == "--fonttest") {
        let tr = text::TextRenderer::load().expect("字体标本模式需要可用字体");
        // 打印真实 metrics：垂直居中的换算依赖它，靠猜会在换字体后错位
        tr.dump_metrics(&[11.0, 12.0, 13.0, 14.0, 20.0]);
        let (fw, fh) = (920usize, 560usize);
        let mut buf = vec![0u32; fw * fh];
        for p in buf.iter_mut() {
            *p = (38 << 16) | (40 << 8) | 50;
        }
        let sentence = "中文清晰度：把窗口排成两列，打开终端与文件管理器。";
        let latin = "Aether 0.1.0 — install_disk /dev/vda [OK]";
        let mut y = 20.0f32;
        for px in [11.0f32, 12.0, 13.0, 14.0, 15.0] {
            for (bold, label) in [(false, "常规"), (true, "粗体")] {
                let tag = format!("{px:.0}px {label}");
                tr.draw(&mut buf, fw, fh, 16.0, y, &tag, 11.0, draw::theme::color::text_dim(), 0.9);
                let x = 96.0;
                let x = tr.draw(&mut buf, fw, fh, x, y, sentence, px, draw::theme::color::text(), 0.98);
                if bold {
                    tr.draw_bold(&mut buf, fw, fh, x + 12.0, y, latin, px, draw::theme::color::text(), 0.98);
                } else {
                    tr.draw(&mut buf, fw, fh, x + 12.0, y, latin, px, draw::theme::color::text_dim(), 0.9);
                }
                y += px * 1.9 + 6.0;
            }
        }
        draw::write_bmp("fonttest.bmp", &buf, fw, fh)?;
        println!("fonttest.bmp written");
        return Ok(());
    }

    // 桌面预览模式（minifb，仅非 Linux 主机开发迭代用；musl/系统内走 fbdev）
    #[cfg(not(target_os = "linux"))]
    {
        preview_main()?;
    }
    #[cfg(target_os = "linux")]
    {
        // Linux 有 X11/Wayland 桌面时可走 --preview，否则 fbdev 已在上面接管
        eprintln!("aether-compositor: 无 /dev/fb0，且系统内尚无 Wayland 后端（M1 后期接入 smithay）");
        std::process::exit(1);
    }
    #[allow(unreachable_code)] // Linux 分支已在上面 exit
    Ok(())
}

/// minifb 预览主循环（Windows 主机开发迭代形态，M1–M4 联调）。
#[cfg(not(target_os = "linux"))]
pub(crate) fn preview_main() -> anyhow::Result<()> {
    let tr = text::TextRenderer::load();
    let mut renderer = draw::Renderer::new(WIDTH, HEIGHT);
    // 开发机预览也显示已装应用（Windows 上是 `%TEMP%\aether-apps`）：
    // 这条路径是唯一能在不用起 QEMU 的情况下看到 Dock 长什么样的地方。
    renderer.installed_apps = load_installed_apps(&apps_root());
    let mut last_apps_scan = Instant::now();
    let mut desktop = demo_desktop();
    let mut buffer = vec![0u32; WIDTH * HEIGHT];
    let mut window = minifb::Window::new(
        "AetherOS — Compositor Preview（打字输入指令回车发送 · 1/2/3/4 布局 · Esc 退出）",
        WIDTH,
        HEIGHT,
        minifb::WindowOptions::default(),
    )?;
    // 限帧 60 FPS：`limit_update_rate` 自 minifb 0.26 起 deprecated，0.29 推荐
    // `set_target_fps`；60fps ≈ 16.67ms/帧，与原先 16_600µs 的限帧间隔等价。
    window.set_target_fps(60);

    let start = Instant::now();
    let mut drag: Option<(usize, f32, f32)> = None;
    // 拖拽起点与“确实移动过”标志：窗口标题若本来就落在吸附区（设置窗口的
    // 标题栏 y=32..70 正好在 `detect` 的 top 区），一次普通点击也会被当成
    // 拖到顶部而最大化。只有超过阈值的真实拖动才允许触发吸附。
    let mut drag_origin = (0.0f32, 0.0f32);
    let mut drag_moved = false;
    // 缩放中的窗口：(索引, 边, 按下时的原始矩形)
    let mut resize: Option<(usize, Edge, draw::Rect)> = None;
    // 按下点与是否已越过拖动阈值。没有这两个状态，按住边缘的每一帧都会被
    // 当成一次缩放 —— 单击边缘就会把窗口从平铺里摘出去。
    let mut resize_origin: Option<(f32, f32)> = None;
    let mut resize_moved = false;
    let mut snap_zone = layout::Snap::None;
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
    let (tx, rx) = mpsc::channel::<AiEvent>();
    let mut open_menu: Option<usize> = None;
    let mut confirm: Option<(ConfirmRequest, String)> = None;
    let mut ai_status = draw::AiStatus::Local;
    let mut thinking = false;
    // 鼠标按下的边沿信号：`down` 是电平（按住期间每帧为真），
    // 离散动作（选中/打开文件、点按钮）只能用 `clicked`，否则一次按住会重复触发。
    let mut prev_down = false;
    // 终端拖选是否已经真正开始：只在这一手势里持续，松手结束。
    // 不能只看“终端有焦点 + 鼠标按下”，否则终端窗口的标题栏/红灯会被拖选分支吃掉。
    let mut term_dragging = false;

    // §5.1 撤销栈：**预览循环也要有**（两个循环都会应用 AI 动作，
    // 只给其中一个接线正是会产生静默不一致的那类改动）
    let mut undo = UndoStack::new();
    while window.is_open() && !window.is_key_down(minifb::Key::Escape) {
        let t = start.elapsed().as_secs_f32();
        // 通知记录开关（§3.2）：**预览循环也必须同步** —— 自查时发现只有 fbdev 循环同步，
        // 于是主机预览里"关闭记录"会被忽略（两个循环各写一份状态，正是会产生
        // 静默不一致的那类改动；这里补上，并留注释免得下次又只改一边）。
        renderer.notifs.set_enabled(renderer.settings.record_notifications);
        let (mx, my) = window
            .get_mouse_pos(minifb::MouseMode::Discard)
            .unwrap_or((0.0, 0.0));
        let down = window.get_mouse_down(minifb::MouseButton::Left);
        // 按下边沿：只在"这一帧刚按下"时为真。`down` 留给拖拽/缩放，
        // 文件格等离散动作看 `clicked`，避免按住时每帧都打开一次。
        let clicked = down && !prev_down;
        prev_down = down;

        // 终端会话维护（读 PTY / 同步 winsize）—— 每帧一次
        maintain_terminals(&mut desktop, tr.as_ref());

        // ---- 键盘：AI 指令输入 + 布局切换 + 窗口/文件导航 ----
        // minifb 无字符级输入 API，预览期用按键映射（字母/数字/常用符号）。
        // 布局切换 = **Alt+1..4**：裸数字必须留给输入框（2026-09-29 修复，见 input.rs 同一处）。
        let ctrl = window.is_key_down(minifb::Key::LeftCtrl)
            || window.is_key_down(minifb::Key::RightCtrl);
        let alt = window.is_key_down(minifb::Key::LeftAlt)
            || window.is_key_down(minifb::Key::RightAlt);
        // 终端拿到焦点时按键归 shell（与真机路径同一条规则）
        let term_owns_keys = confirm.is_none() && focused_terminal(&desktop);
        if term_owns_keys {
            for k in window.get_keys_pressed(minifb::KeyRepeat::Yes) {
                let tk = if ctrl {
                    minifb_nav(&k)
                        .map(term::TermKey::Nav)
                        .or_else(|| key_to_char(&k).map(term::TermKey::Ctrl))
                } else if let Some(nav) = minifb_nav(&k) {
                    Some(term::TermKey::Nav(nav))
                } else {
                    match k {
                        minifb::Key::Enter => Some(term::TermKey::Enter),
                        minifb::Key::Backspace => Some(term::TermKey::Backspace),
                        _ => key_to_char(&k).map(term::TermKey::Char),
                    }
                };
                if let Some(tk) = tk {
                    feed_terminal(&mut desktop, tk, &mut ime);
                }
            }
            // 终端占据键盘时，下面的 AI 指令条输入/导航/布局键一律跳过
        } else {
        let held = window.get_keys_pressed(minifb::KeyRepeat::Yes);
        for k in &held {
            // 按住 Ctrl 时不产生字符 —— 否则 Ctrl+W 会先把 'w' 打进指令条再关窗
            if ctrl {
                continue;
            }
            if let Some(ch) = key_to_char(k) {
                // 与真机同款 IME 分流
                let mut committed: Option<String> = None;
                if ime.composing() {
                    if let Some(d) = ch.to_digit(10).filter(|d| *d >= 1) {
                        committed = ime.select_index(d as usize - 1);
                    } else if ch == ' ' {
                        committed = ime.commit();
                    }
                }
                match committed {
                    Some(text) => push_str(&mut ai_input, &mut ai_cursor, &text),
                    None => {
                        if let Some(text) = ime.push(ch) {
                            push_str(&mut ai_input, &mut ai_cursor, &text);
                        }
                    }
                }
            }
        }
        if !ctrl && held.contains(&minifb::Key::Backspace) {
            // IME 正在拼字时，退格删拼音串而不是正文
            if !ime.backspace() {
                ai_cursor.backspace(&mut ai_input);
            }
        }
        let keys = window.get_keys_pressed(minifb::KeyRepeat::No);
        for k in &keys {
            // Ctrl+Space 切中英输入（与真机路径的 NUL 特判对应）
            if ctrl && *k == minifb::Key::Space {
                ime.toggle();
                push_toast(&mut toast, &mut renderer.notifs, if ime.enabled() { toast_msg("中文输入：开", "Chinese IME: on") } else { toast_msg("中文输入：关", "Chinese IME: off") }, notifications::Kind::Err);
                continue;
            }
            // Ctrl 组合键：Ctrl+W 关窗、Ctrl+Shift+C/V 复制粘贴
            if ctrl {
                if let Some(ch) = key_to_char(k) {
                    let shift = window.is_key_down(minifb::Key::LeftShift)
                        || window.is_key_down(minifb::Key::RightShift);
                    match apply_ctrl(&mut desktop, ch.to_ascii_lowercase(), shift) {
                        CtrlOutcome::Closed { at, message, win } => {
                            // 与 fbdev 循环**同一套**处理：预览路径也不能例外，
                            // 否则"红灯能撤销、Ctrl+W 不能"这种漂移迟早出现。
                            drag = None;
                            resize = None;
                            drag_moved = false;
                            snap_zone = layout::Snap::None;
                            let title = win.title.clone();
                            let id = win.id;
                            let _ = undo.keep_closed(*win);
                            undo.push(UndoStep::ClosedWindow { at, id, title });
                            push_toast(
                                &mut toast,
                                &mut renderer.notifs,
                                message,
                                notifications::Kind::Ok,
                            );
                            continue;
                        }
                        CtrlOutcome::Message(msg) => {
                            drag = None;
                            resize = None;
                            drag_moved = false;
                            snap_zone = layout::Snap::None;
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Ok);
                            continue;
                        }
                        CtrlOutcome::Nothing => {}
                    }
                }
            }
            // 导航键：三级分流（指令条编辑 → 预览滚动 → 文件列表），与真机同一条实现
            if let Some(nav) = minifb_nav(k) {
                if let Some(msg) =
                    dispatch_nav(&mut desktop, nav, &mut ai_input, &mut ai_cursor, &mut ime, &tx)
                {
                    push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                }
                continue;
            }
            match k {
                minifb::Key::Enter => {
                    if !ai_input.trim().is_empty() {
                        let text = ai_input.trim().to_string();
                        ai_input.clear();
                        ai_cursor.home(); // 发送后光标回到开头
                        // 先把自己的话显示成"用户"气泡，再进入思考态
                        ai_reply = Some((text.clone(), draw::BubbleKind::User, Instant::now()));
                        thinking = true;
                        let tx = tx.clone();
                        // 「AI 可见屏幕」：按设置把**当前帧拷贝**带进请求。
                        // 拷贝在这里做（3 MB memcpy，亚毫秒），PNG 编码放到后台线程 ——
                        // zlib + CRC 要几十毫秒，压在主循环里就是两帧卡顿。
                        let shot = if renderer.settings.ai_sees_screen {
                            Some((buffer.clone(), WIDTH, HEIGHT))
                        } else {
                            None
                        };
                        std::thread::spawn(move || query_aether(text, 130, tx, shot));
                    }
                }
                minifb::Key::Key1 if alt => {
                    if record_layout_change(&mut undo, &desktop, Layout::Float) {
                        if let Some(msg) = set_layout(&mut desktop, Layout::Float) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                }
                minifb::Key::Key2 if alt => {
                    if record_layout_change(&mut undo, &desktop, Layout::TwoCol) {
                        if let Some(msg) = set_layout(&mut desktop, Layout::TwoCol) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                }
                minifb::Key::Key3 if alt => {
                    if record_layout_change(&mut undo, &desktop, Layout::ThreeCol) {
                        if let Some(msg) = set_layout(&mut desktop, Layout::ThreeCol) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                }
                minifb::Key::Key4 if alt
                    && record_layout_change(&mut undo, &desktop, Layout::Monocle) => {
                        if let Some(msg) = set_layout(&mut desktop, Layout::Monocle) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    }
                _ => {}
            }
        }
        }

        // ---- AI 事件轮询（非阻塞）----
        while let Ok(ev) = rx.try_recv() {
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
            // §3.9 存储页：两个平台都会构造（只读元数据，不走 IPC）
            AiEvent::StorageScanned { root, items, truncated, error } => {
                renderer.storage_root = root;
                renderer.storage_items = items;
                renderer.storage_truncated = truncated;
                renderer.storage_error = error;
                renderer.storage_loaded = true;
                renderer.storage_scanning = false;
            }
            // 网页通道只在 Linux 的 fbdev 循环里被生产代码构造（`app_service::fetch_page`
            // 依赖 `admin_request`）；这个预览后端不为它开窗口，收到就忽略 —— 但**必须**
            // 显式列出：漏一个变体会让 match 不穷尽，而这类"新事件没人处理"正是
            // 上一轮 Linux clippy 抓出来的那类问题。
            AiEvent::PageFetched { .. } => {}
                AiEvent::RemovableAck { ok, message } => {
                    renderer.removable_pending = None;
                    renderer.removable_message = Some(message.clone());
                    let kind = if ok {
                        notifications::Kind::Ok
                    } else {
                        notifications::Kind::Err
                    };
                    push_toast(&mut toast, &mut renderer.notifs, ToastMsg::from_external(message), kind);
                    // 这一处（另一个循环）没有 IPC 发送端：只落地状态，不触发重新扫描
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
                        // 预览循环（--preview）没有 IPC 发送端：这里只落地状态，不做「再取一次」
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
                AiEvent::TimezoneSet { ok, message } => {
                    if ok {
                        push_toast(
                        &mut toast,
                        &mut renderer.notifs,
                        ToastMsg::from_external(message),
                        notifications::Kind::Ok,
                    );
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
                        _ => draw::AiStatus::Local,
                    };
                    thinking = false;
                    ai_reply = Some((text, draw::BubbleKind::Ai, Instant::now()));
                }
                AiEvent::Error(text) => {
                    ai_status = draw::AiStatus::Offline;
                    thinking = false;
                    ai_reply = Some((format!("⚠ {text}"), draw::BubbleKind::Ai, Instant::now()));
                }
                AiEvent::Action(name, args) => {
                    // 增删/重排窗口的动作会让拖拽/缩放里记录的下标失效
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
                    // 确认弹窗是模态：出现时结束正在进行的拖拽/缩放
                    drag = None;
                    resize = None;
                    drag_moved = false;
                    term_dragging = false;
                    snap_zone = layout::Snap::None;
                    thinking = false;
                    confirm = Some((*req, String::new()));
                }
                AiEvent::ToolDone { ok, output, .. } => {
                    thinking = false;
                    let last = output.lines().last().unwrap_or("").to_string();
                    let mark = if ok { "✓" } else { "✗" };
                    ai_reply = Some((format!("{mark} {last}"), draw::BubbleKind::Tool, Instant::now()));
                }
            }
        }

        // ---- 鼠标：确认弹窗模态优先，其次拖拽优先，再次 UI 命中测试 ----
        if confirm.is_some() {
            // 权限确认弹窗是**完整模态**：打开期间鼠标只允许点弹窗里的按钮，
            // 不能落到底下的标题栏/文件格/Dock。旧写法只在 `clicked` 那一帧
            // 判模态，按住鼠标的后续帧 `clicked=false` 会直接穿透去操作背板。
            if clicked {
                let hit = renderer
                    .confirm_buttons
                    .iter()
                    .find(|(r, _)| r.contains(mx, my))
                    .map(|(_, b)| *b);
                let echo_ok = confirm.as_ref().map(|(r, e)| r.echo_ok_input(e)).unwrap_or(false);
                match hit {
                    Some(draw::ConfirmButton::Allow) if echo_ok => {
                        if let Some((req, _)) = confirm.take() {
                            dispatch_approved(req, &tx);
                        }
                    }
                    Some(draw::ConfirmButton::Allow) => {
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg("回显不匹配：请原样输入目标名", "Echo mismatch: type the target name exactly"), notifications::Kind::Info);
                    }
                    Some(draw::ConfirmButton::Deny) => {
                        if let Some((req, _)) = confirm.take() {
                            // 拒绝要回传服务端（撤销令牌 + 留痕），不能只关本地弹窗
                            cancel_confirm(&req.token);
                            push_toast(&mut toast, &mut renderer.notifs, toast_msg_1("已拒绝「{}」", "Denied 「{}」", req.tool), notifications::Kind::Info);
                        }
                    }
                    None => {}
                }
            }
        } else if down {
            // 侧栏/面包屑只在按下边沿触发。按住时 `down` 每帧为真，
            // 直接查命中会让一次长按反复导航。
            let sidebar_click = if clicked {
                renderer
                    .sidebar_hits
                    .iter()
                    .find(|(r, _)| r.contains(mx, my))
                    .copied()
            } else {
                None
            };
            let crumb_click = if clicked {
                renderer
                    .crumb_hits
                    .iter()
                    .find(|(r, _)| r.contains(mx, my))
                    .cloned()
            } else {
                None
            };
            let dock_click = if clicked {
                renderer
                    .dock_icons
                    .iter()
                    .position(|r| r.contains(mx, my))
            } else {
                None
            };
            // Dock 与菜单栏是覆盖层：落在它们上面的点不能被窗口边缘抢走，
            // 否则点 Dock 图标会缩放它底下那扇窗。
            let over_dock = renderer.dock_icons.iter().any(|r| r.contains(mx, my));
            let over_dropdown = renderer
                .dropdown
                .as_ref()
                .map(|(items, _)| items.iter().any(|r| r.contains(mx, my)))
                .unwrap_or(false);
            let over_terminal = focused_terminal(&desktop)
                && active_term_contains(&desktop, tr.as_ref(), mx, my);
            let edge_hit = if my < layout::TOP_BAR as f32
                || over_dock
                || over_dropdown
                || over_terminal
            {
                None
            } else {
                topmost_edge(&desktop, mx, my)
            };
            if let Some((idx, edge, orig)) = resize {
                if down {
                    let started = resize_origin.unwrap_or((mx, my));
                    if resize_moved || resize_should_apply(started, (mx, my)) {
                        resize_moved = true;
                        if let Some(w) = desktop.wins.get_mut(idx) {
                            apply_resize(w, edge, orig, mx, my);
                        } else {
                            resize = None;
                            resize_origin = None;
                            resize_moved = false;
                        }
                    }
                } else {
                    resize = None;
                    resize_origin = None;
                    resize_moved = false;
                }
            } else if term_dragging && down {
                terminal_drag_select(&mut desktop, tr.as_ref(), mx, my, false);
            } else if let Some((i, lx, ly)) = drag {
                // 拖拽进行中：移动窗口 + 更新吸附区
                //
                // **先校验索引**：窗口可能已被**其它路径**关掉（AI 的 close_active、
                // 菜单「关闭窗口」），而它们只 `wins.pop()` 不清 `drag`。若拖的正好是
                // 最后一个窗口，pop 后 `wins[drag.0]` 就出界 —— 而 compositor 是
                // essential + restart:false，**一次 panic 等于桌面永久死掉**（0.8 审计）。
                if i >= desktop.wins.len() {
                    drag = None;
                    drag_moved = false;
                    snap_zone = layout::Snap::None;
                } else {
                    let w = &mut desktop.wins[i].rect;
                    // 至少留 96px 在屏内，且标题栏不能拖到屏幕底部以下 ——
                    // 否则窗口会彻底消失（x <= MINIMIZED_X 还会被误判成“已最小化”）。
                    w.x = (w.x + (mx - lx) as i32).clamp(96 - w.w, WIDTH as i32 - 96);
                    w.y = (w.y + (my - ly) as i32)
                        .clamp(layout::TOP_BAR, HEIGHT as i32 - metric::TITLE_HIT_H);
                    drag = Some((i, mx, my));
                    // 只有真正移动过，才允许吸附。阈值取 4px：手抖/单击不触发，
                    // 正常拖动又能立即进入边缘吸附。
                    if (mx - drag_origin.0).abs() + (my - drag_origin.1).abs() > 4.0 {
                        drag_moved = true;
                    }
                    // 真的拖动起来才把窗口从平铺布局里摘出来。只是点一下标题栏
                    // 不应该让它永久变成浮动窗口。
                    if drag_moved {
                        // 真的拖动起来才把窗口从平铺布局里摘出来。只是点一下标题栏
                        // 不应该让它永久变成浮动窗口。
                        if !desktop.wins[i].floating {
                            desktop.wins[i].floating = true;
                            desktop.wins[i].target = None;
                        }
                        // 最大化窗口被拖走/改尺寸后就不再是“最大化”了：不清 restore 的话，
                        // 绿灯下一次会把用户刚摆好的窗口“恢复”到最大化之前的旧矩形。
                        desktop.wins[i].restore = None;
                        desktop.wins[i].restore_floating = false;
                        desktop.wins[i].minimized_rect = None;
                    }
                    snap_zone = if drag_moved && desktop.wins[i].floating {
                        layout::detect(mx, my, WIDTH, HEIGHT)
                    } else {
                        layout::Snap::None
                    };
                }
            } else if clicked {
                // 离散动作只在按下的那一帧执行一次（按住时 down 每帧为真）。
                if let Some((idx, min, zoom, close)) = renderer
                    .window_lights
                    .iter()
                    .rev() // 后画的窗口在上层，命中优先
                    .find(|(_, mn, z, c)| mn.contains(mx, my) || z.contains(mx, my) || c.contains(mx, my))
                    .copied()
                    // 命中区登记的是**稳定窗口 id**，不是下标：AI 在帧间关窗/抬前
                    // 会让下标漂移，按旧下标动作会点到/关掉另一扇窗口。
                    .and_then(|(id, mn, z, c)| {
                        desktop
                            .wins
                            .iter()
                            .position(|w| w.id == id)
                            .map(|idx| (idx, mn, z, c))
                    })
                    .filter(|(idx, _, _, _)| topmost_window_at(&desktop, mx, my) == Some(*idx))
                {
                // Windows 三键（预览路径与 fbdev 路径同一套语义）
                // 最小化/最大化前先激活被点的窗口；关窗不激活，
                // 这样撤销关闭时还能插回原来的层序位置。
                let msg = match window_light_action(&min, &zoom, &close, mx, my) {
                    Some(WindowLightAction::Minimize) => {
                        activate_window(&mut desktop, idx);
                        minimize_window(&mut desktop, idx)
                    }
                    Some(WindowLightAction::Close) => {
                        // §5.1：红灯关窗也要**可撤销** —— 与 Ctrl+W 走同一条记录方式，
                        // 否则「用哪个方式关的」会决定能不能撤销。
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
                        toggle_zoom(&mut desktop, idx, layout::work_area(WIDTH, HEIGHT))
                    }
                    None => None,
                };
                drag = None;
                snap_zone = layout::Snap::None;
                if let Some(m) = msg {
                    push_toast(&mut toast, &mut renderer.notifs, m, notifications::Kind::Info);
                }
            } else if focused_terminal(&desktop)
                && active_term_contains(&desktop, tr.as_ref(), mx, my)
            {
                open_menu = None;
                drag = None;
                if terminal_drag_select(&mut desktop, tr.as_ref(), mx, my, true) {
                    term_dragging = true;
                }
            } else if let Some((idx, edge)) = edge_hit {
                open_menu = None;
                resize = begin_resize(&mut desktop, idx, edge);
                resize_origin = Some((mx, my));
                resize_moved = false;
                drag = None;
                snap_zone = layout::Snap::None;
            } else if my < layout::TOP_BAR as f32 {
                // 1. 菜单栏区域。只在按下边沿切换：按住时每帧取反会让菜单闪个不停。
                if clicked {
                    let hit_menu = renderer
                        .menubar_menus
                        .iter()
                        .position(|r| r.contains(mx, my));
                    if let Some(mi) = hit_menu {
                        open_menu = if open_menu == Some(mi) { None } else { Some(mi) };
                    } else if open_menu.is_some() {
                        open_menu = None;
                    }
                }
            }
            // 2. 展开中的下拉菜单
            else if let Some((items, _labels)) = renderer.dropdown.clone() {
                let hit = items.iter().position(|r| r.contains(mx, my));
                if let Some(i) = hit {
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
            // 3. Dock 图标 → 启动应用窗口
            else if let Some(icon) = dock_click {
                // 这条路径是开发机预览（minifb），不是 Live ISO，所以没有安装向导
                match dock_action(icon, &renderer.installed_apps, false) {
                    DockAction::Builtin(i) => {
                        // 已有同类窗口就抬到前面（最小化的先恢复），别再叠一个。
                        // 按稳定应用身份查找：文件标题会随目录变，英文标题也不是中文常量。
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
                    DockAction::Installer | DockAction::Nothing => {}
                }
            }
            // 3.4 侧栏"上级目录"
            else if let Some((_, i)) = sidebar_click
            {
                // 侧栏"位置"：接真实目录
                if let Some((label, path)) = desktop.sidebar.get(i).cloned() {
                    if let Some(msg) = navigate_to(&mut desktop, &path, &label, &label) {
                        push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                    }
                }
            }
            else if let Some((_, path)) = crumb_click
            {
                // 面包屑：点哪一段就跳到哪一级
                let label = draw::path_leaf(&path);
                if let Some(msg) = navigate_to(&mut desktop, &path, &label, &label) {
                    push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                }
            }
            else if clicked && renderer.file_up.contains(mx, my) {
                open_menu = None;
                if let Some(msg) = go_up(&mut desktop) {
                    push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                }
            }
            // 3.5 文件管理器图标 → 点一次选中，再点一次打开
            else if let Some((_, idx)) = renderer.file_cells.iter().find(|(r, _)| r.contains(mx, my)).copied() {
                open_menu = None;
                // 只在按下边沿触发；按住期间 `down` 持续为真，不能拿它当点击。
                if clicked {
                    // 与 fbdev 同一条语义（修饰键在点击那一刻读）
                    let m = input::mods();
                    if m.shift {
                        desktop.sel.shift_click(idx);
                    } else if m.ctrl {
                        desktop.sel.ctrl_click(idx);
                    } else if desktop.sel.count() == 1 && desktop.sel.cursor() == Some(idx) {
                        if let Some(msg) = open_entry(&mut desktop, idx) {
                            push_toast(&mut toast, &mut renderer.notifs, msg, notifications::Kind::Info);
                        }
                    } else {
                        desktop.sel.click(idx);
                    }
                }
            }
            // 4. 窗口标题栏 → 置顶 + 开始拖拽
            else {
                open_menu = None;
                for i in (0..desktop.wins.len()).rev() {
                    let r = desktop.wins[i].rect;
                    let title_hit = Rect { x: r.x, y: r.y, w: r.w, h: metric::TITLE_HIT_H };
                    let body_hit = r.contains(mx, my);
                    if title_hit.contains(mx, my) || body_hit {
                        let clicked = desktop.wins.remove(i);
                        desktop.wins.push(clicked);
                        desktop.active = desktop.wins.len() - 1;
                        let wi = desktop.wins.len() - 1;
                        // 只有标题栏能起拖；点正文只负责把窗口抬到最前。
                        // 以前正文也会起拖，点预览正文再轻微移动就把窗口拖走了。
                        // 也**不在按下时**把窗口改成浮动：普通点标题栏不该把平铺窗口
                        // 永久踢出布局。只有指针真的移动超过阈值才脱离平铺。
                        if title_hit.contains(mx, my) {
                            drag = Some((wi, mx, my));
                            drag_origin = (mx, my);
                            drag_moved = false;
                        }
                        break;
                    }
                }
            }
            }
        } else {
            term_dragging = false;
            // 缩放/拖拽状态必须在松手时清掉。以前 `resize` 只在 `if down`
            // 分支里清，松手分支没清 —— 下一次在任何地方按下都会拿旧窗口继续缩放。
            resize = None;
            if let Some((i, _, _)) = drag.take() {
                if drag_moved && snap_zone != layout::Snap::None {
                    if let Some(win) = desktop.wins.get_mut(i) {
                        win.target = Some(layout::rect(snap_zone, layout::work_area(WIDTH, HEIGHT)));
                        push_toast(&mut toast, &mut renderer.notifs, toast_msg_lang(|l| snap_zone.label_in(l).to_string()), notifications::Kind::Info);
                    }
                }
                snap_zone = layout::Snap::None;
            }
            drag_moved = false;
        }

        // ---- 布局目标 → 缓动动画 ----
        let lay = desktop.layout;
        let work = layout::work_area(WIDTH, HEIGHT);
        let tiled = layout::tiled_targets(desktop.wins.len(), lay, work);
        for (i, win) in desktop.wins.iter_mut().enumerate() {
            if lay != Layout::Float && !win.floating && !is_minimized(win) {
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
        let ui = UiState {
            snap: snap_preview,
            toast: toast_now.as_ref().map(|(m, a)| (m.text(), *a)),
            ai_input: &ai_input,
            ai_cursor: ai_cursor.pos(),
            ime: &ime,
            ai_focused: confirm.is_none(),
            ai_thinking: thinking,
            ai_status,
            ai_reply: reply_now.as_ref().map(|(m, k, a)| (m.as_str(), *k, *a)),
            mouse: (mx, my),
            mouse_down: down,
            // 预览模式没有真实音频栈：如实标"未检测"并禁用控件（不画假滑块）
            audio_label: "未检测到音频（预览模式）",
            audio_volume: 0,
            audio_enabled: false,
            open_menu,
            show_installer: false,
            installer: None,
            confirm: confirm_ui,
        };

        // 空闲降帧：没有任何动画/交互时不必跑满 60fps
        let busy = drag.is_some()
            || desktop.wins.iter().any(|w| w.target.is_some())
            || toast_now.is_some()
            || reply_now.is_some()
            || ui.snap.is_some();
        if !busy {
            std::thread::sleep(Duration::from_millis(10));
        }

        refresh_apps_throttled(&mut renderer, &mut last_apps_scan);
        renderer.render_frame(&mut buffer, WIDTH, HEIGHT, t, &desktop, &ui, tr.as_ref());
        window.update_with_buffer(&buffer, WIDTH, HEIGHT)?;
    }
    Ok(())
}
