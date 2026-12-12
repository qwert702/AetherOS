//! aetherd 桥接：工具调用、E2E 脚本、AI 查询（从 `app_support.rs` 拆出，2026-12-02；行为不变）。
//!
//! 只做搬运，不改逻辑：函数体与拆分前逐字节一致。

use super::*;
/// 经 aetherd 执行一次工具调用。`approval` 为 None 时 L2+ 会被闸门拦下，
/// 此时服务端回 `NeedsConfirmation`——本函数把它转成 `AiEvent::Confirm`
/// 交给主循环弹窗；用户允许后带令牌重发即可真正执行。
pub(crate) fn send_tool_call(
    tool: String,
    arguments: serde_json::Value,
    approval: Option<String>,
    origin: ConfirmOrigin,
    tx: &mpsc::Sender<AiEvent>,
) -> anyhow::Result<()> {
    let mut stream = IpcStream::connect(Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(300))).ok();
    let mut reader = BufReader::new(stream.try_clone()?);
    // 先注册为 UI 通道：确认令牌只下发给已注册通道，也只被已注册通道兑现（P1-8）
    register_ui(&mut stream, &mut reader)?;
    let req = Request::ToolCall { session_id: "shell-preview".into(), tool, arguments, approval };
    stream.write_all(aether_ipc::encode(&req).as_bytes())?;
    let line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
    match aether_ipc::decode::<Response>(&line)? {
        Response::ToolResult { ok, output, .. } => {
            let _ = tx.send(AiEvent::ToolDone { ok, output, origin });
        }
        Response::NeedsConfirmation { tool, level, arguments, consequence, echo_required, token } => {
            println!("aether-compositor: 工具 {tool} 需 L{level} 确认，弹确认卡片");
            let _ = tx.send(AiEvent::Confirm(Box::new(ConfirmRequest::from_ipc(
                tool, level, arguments, consequence, echo_required, token, origin,
            ))));
        }
        Response::Error { message, .. } => {
            let _ = tx.send(AiEvent::ToolDone { ok: false, output: message, origin });
        }
        _ => {
            let _ = tx.send(AiEvent::ToolDone { ok: false, output: "aetherd 返回了意外响应".into(), origin });
        }
    }
    Ok(())
}

/// §4.1 自动 e2e：**无界面**执行一段动作脚本，逐条输出结果（JSONL）。
///
/// 为什么需要它：FEATURE-GAPS §4.1 说"现在每个功能都要人工点一次"，
/// 于是所有验证都退化成"我看着没问题"，而 Linux 专属路径在开发机上根本跑不到。
/// 这个运行器把"动作 → 结果"变成可脚本化、可比对的文本，
/// 让 e2e 至少覆盖**不依赖真实显示与硬件**的那一半（布局 / 开窗 / 撤销 / 查询）。
///
/// 三条自我约束：
/// 1. **只暴露真实动作**（`apply_action` 的那几个 + `undo` + `query`）——
///    不新造"只在这个模式里存在"的动作，否则 e2e 通过而真实点击失败；
/// 2. 非法输入（不是 JSON / 未知动作 / 参数不合法）**逐条如实报错并继续**，
///    不整批中止 —— 一次跑完看到全部问题，比修一个跑一次省时间；
/// 3. 输出是**机器可读**的 JSONL（Python 侧断言用），不是给人看的散文。
///
/// 画一帧，把**命中表**刷新到当前状态（§4.1）。
///
/// 点击与 `query: hits` 共用它：命中区是画帧时登记的，
/// 而"展开控制中心"这个状态变化发生在渲染**之后** ——
/// 不重画就会读到上一帧的空表。
pub(crate) fn inj_render_once(
    renderer: &mut draw::Renderer,
    buf: &mut [u32],
    tr: Option<&text::TextRenderer>,
    desktop: &Desktop,
    ai_input: &str,
    ime: &ime::Ime,
    mouse: (f32, f32),
) {
    let ui = draw::UiState {
        snap: None,
        toast: None,
        ai_input,
        ime,
        // 注入渲染的是一句话的指令条：键盘归它
        text_focus: TextField::Ai,
        ime_owned_by_client: false,
        ai_cursor: 0,
        ai_focused: false,
        ai_thinking: false,
        ai_status: draw::AiStatus::Offline,
        ai_reply: None,
        mouse,
        mouse_down: false,
        audio_label: "",
        audio_volume: 0,
        audio_enabled: false,
        open_menu: None,
        show_installer: false,
        installer: None,
        confirm: None,
    };
    renderer.prepare_background(WIDTH, HEIGHT, 1.2);
    renderer.render_frame(buf, WIDTH, HEIGHT, 1.2, desktop, &ui, tr);
}

pub(crate) fn run_e2e_script(
    script: &str,
    desktop: &mut Desktop,
    undo: &mut UndoStack,
    spaces: &mut spaces::Spaces<draw::Win>,
) -> Vec<String> {
    let mut out = Vec::new();
    // §4.1：注入用的 UI 侧状态。
    // 为什么只到这里为止：`dispatch_nav` 是**两条真实输入路径共用**的分流器，
    // 所以用同一个函数就等于注入到了真实逻辑上，而不是另写一套按键处理。
    let mut inj_input = String::new();
    let mut inj_cursor = textview::TextCursor::default();
    let mut inj_ime = ime::Ime::default();
    let (inj_tx, _inj_rx) = mpsc::channel::<AiEvent>();
    // 点击要用：命中表是**画帧时**填的，所以这里要有一个真实的 Renderer。
    // 无显示设备也能画（画进内存缓冲）—— 这正是 `--shot` 那条路径的做法。
    let mut inj_renderer = draw::Renderer::new(WIDTH, HEIGHT);
    let inj_tr = text::TextRenderer::load();
    let mut inj_buf = vec![0u32; WIDTH * HEIGHT];
    let mut inj_toast: Option<(ToastMsg, Instant)> = None;
    // 通知历史也要有一份：`push_toast` 是"显示 + 记历史"的同一个入口，
    // 少一半就不是真实路径了（§4.1 的原则：注入要打在真实函数上）。
    let mut inj_notifs = notifications::Notifications::new();
    // `probe()` 是真实的构造入口（会去问一次 mixer；拿不到就如实标未检测）
    let mut inj_audio = audio::Audio::probe();
    for (idx, raw) in script.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let emit = |action: &str, ok: bool, result: &str, out: &mut Vec<String>| {
            let res = serde_json::to_string(result).unwrap_or_else(|_| "\"\"".into());
            out.push(format!(
                "{{\"line\":{lineno},\"action\":\"{action}\",\"ok\":{ok},\"result\":{res}}}"
            ));
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            emit("(parse)", false, "不是合法 JSON", &mut out);
            continue;
        };
        let action = v.get("action").and_then(|a| a.as_str()).unwrap_or("").to_string();
        let args = v.get("args").cloned().unwrap_or(serde_json::Value::Null);
        match action.as_str() {
            // 查询：让脚本能**断言状态**（否则只能断言"动作返回了成功"）
            "query" => {
                let what = args.get("what").and_then(|w| w.as_str()).unwrap_or("");
                match what {
                    "layout" => emit("query", true, desktop.layout.label(), &mut out),
                    "windows" => emit("query", true, &desktop.wins.len().to_string(), &mut out),
                    "active" => emit("query", true, &desktop.active.to_string(), &mut out),
                    // §4.1：注入之后要**断得准**，所以把注入产生的结果也做成可查询状态
                    "ai_input" => emit("query", true, &inj_input, &mut out),
                    "space" => emit("query", true, &spaces.current().to_string(), &mut out),
                    // §3.5 遗留项 #43：通知正文现在存的是**结构化双语**，
                    // 所以"当前这条提示用哪种语言、有没有漏译"可以被脚本断言。
                    "toast" => {
                        let t = inj_toast.as_ref().map(|(m, _)| m.text().to_string());
                        emit("query", true, t.as_deref().unwrap_or(""), &mut out)
                    }
                    // §4.1：点击的效果要能断言
                    "dark" => emit(
                        "query",
                        true,
                        if inj_renderer.settings.dark_mode { "true" } else { "false" },
                        &mut out,
                    ),
                    "control_open" => emit(
                        "query",
                        true,
                        if inj_renderer.control_open { "true" } else { "false" },
                        &mut out,
                    ),
                    // §4.1：把**真实**可点区域报出来。
                    // 脚本是静态的、测试是动态的 —— 后者据此算出坐标再点，
                    // 所以"点得到"这件事有据可依，而不是把坐标写死。
                    "status_cluster" => {
                        // 与 hits 同理：状态簇的位置也是**画帧时**定的，不先画就是 0,0,0,0
                        inj_render_once(
                            &mut inj_renderer,
                            &mut inj_buf,
                            inj_tr.as_ref(),
                            desktop,
                            &inj_input,
                            &inj_ime,
                            (0.0, 0.0),
                        );
                        let r = inj_renderer.status_cluster;
                        emit("query", true, &format!("{},{},{},{}", r.x, r.y, r.w, r.h), &mut out)
                    }
                    "hits" => {
                        // 先刷新到当前状态，否则读到的是"上一次点击之前"的命中表
                        inj_render_once(
                            &mut inj_renderer,
                            &mut inj_buf,
                            inj_tr.as_ref(),
                            desktop,
                            &inj_input,
                            &inj_ime,
                            (0.0, 0.0),
                        );
                        let list: Vec<String> = inj_renderer
                            .control_hits
                            .iter()
                            .map(|(r, h)| format!("{},{},{},{},{:?}", r.x, r.y, r.w, r.h, h))
                            .collect();
                        emit("query", true, &list.join("|"), &mut out)
                    }
                    // 窗口标题用连接符分隔：脚本据此判断"打开的是不是设置窗口"
                    "titles" => {
                        let names: Vec<&str> =
                            desktop.wins.iter().map(|w| w.title.as_str()).collect();
                        emit("query", true, &names.join("|"), &mut out)
                    }
                    other => emit(
                        "query",
                        false,
                        &format!("未知查询「{other}」（可用：layout / windows / active / titles）"),
                        &mut out,
                    ),
                }
            }
            // §4.1 键盘注入：`{"action":"nav","args":{"key":"down"}}`
            // 走 `dispatch_nav`（真机 evdev 与预览 minifb 共用它），
            // 所以"注入"跑的就是真实分流，不是平行实现。
            "nav" => {
                let key = args.get("key").and_then(|k| k.as_str()).unwrap_or("");
                let nav = match key {
                    "up" => Some(input::NavKey::Up),
                    "down" => Some(input::NavKey::Down),
                    "left" => Some(input::NavKey::Left),
                    "right" => Some(input::NavKey::Right),
                    "home" => Some(input::NavKey::Home),
                    "end" => Some(input::NavKey::End),
                    "pageup" | "pgup" => Some(input::NavKey::PageUp),
                    "pagedown" | "pgdn" => Some(input::NavKey::PageDown),
                    "delete" | "del" => Some(input::NavKey::Delete),
                    _ => None,
                };
                match nav {
                    Some(nav) => {
                        let _ = dispatch_nav(
                            desktop,
                            nav,
                            &mut inj_input,
                            &mut inj_cursor,
                            &mut inj_ime,
                            &inj_tx,
                        );
                        emit("nav", true, key, &mut out);
                    }
                    None => emit(
                        "nav",
                        false,
                        &format!("未知导航键「{key}」（up/down/left/right/home/end/pageup/pagedown/delete）"),
                        &mut out,
                    ),
                }
            }
            // §4.1 坐标点击：`{"action":"click","args":{"x":120,"y":8}}`
            // 命中表由 `render_frame` 填写 → 找命中的控件 → `control_center_click`
            // （主循环用的同一个函数）→ 产生的 `UiIntent` 交给 `apply_ui_intent`（同一个）。
            "click" => {
                let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(-1.0) as f32;
                let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(-1.0) as f32;
                inj_render_once(
                    &mut inj_renderer,
                    &mut inj_buf,
                    inj_tr.as_ref(),
                    desktop,
                    &inj_input,
                    &inj_ime,
                    (x, y),
                );
                let mut intent = None;
                let handled = control_center_click(
                    &mut inj_renderer,
                    desktop,
                    &mut inj_ime,
                    x,
                    y,
                    true,
                    &mut intent,
                );
                if let Some(intent) = intent {
                    apply_ui_intent(intent, &inj_tx, &mut inj_toast, &mut inj_renderer, &mut inj_audio);
                }
                if handled {
                    emit("click", true, &format!("{x},{y}"), &mut out);
                } else {
                    emit("click", false, &format!("({x},{y}) 处没有可点的控件"), &mut out);
                }
            }
            // §4.1 字符注入：`{"action":"key","args":{"ch":"a"}}` —— 打进 AI 指令条
            "key" => {
                let ch = args.get("ch").and_then(|c| c.as_str()).unwrap_or("");
                let mut it = ch.chars();
                match (it.next(), it.next()) {
                    (Some(c), None) => {
                        inj_input.push(c);
                        inj_cursor.end(inj_input.chars().count());
                        emit("key", true, ch, &mut out);
                    }
                    _ => emit("key", false, "ch 必须是恰好一个字符", &mut out),
                }
            }
            "undo" => match undo_last(desktop, undo) {
                Some(msg) => emit("undo", true, msg.text(), &mut out),
                None => emit("undo", false, "没有可撤销的动作", &mut out),
            },
            // §3.5 遗留项 #43：脚本内切语言（**不是 CLI 顺序问题**：
            // `--e2e` 在 main 里提前 return，`--lang` 那种走查参数够不着这里）。
            "lang" => {
                let want = args.get("lang").and_then(|v| v.as_str()).unwrap_or("zh");
                let l = if want.eq_ignore_ascii_case("en") {
                    crate::i18n::Lang::En
                } else {
                    crate::i18n::Lang::Zh
                };
                crate::i18n::set_lang(l);
                emit("lang", true, if l == crate::i18n::Lang::En { "en" } else { "zh" }, &mut out);
            }
            _ => match apply_action(desktop, &action, &args, undo) {
                Some(msg) => {
                    // 真实产出的通知正文同时进 toast 槽与历史 —— `query: toast`
                    // 断言的因此是**主循环同一个 `push_toast`** 的结果。
                    push_toast(&mut inj_toast, &mut inj_notifs, msg.clone(), notifications::Kind::Info);
                    emit(&action, true, msg.text(), &mut out)
                }
                None => emit(
                    &action,
                    false,
                    &format!("未知动作或参数不合法：{action}"),
                    &mut out,
                ),
            },
        }
    }
    out
}

/// 在后台线程里连接 aetherd、发送 Chat、收集响应直到 done。
/// 每一步都打串口/控制台日志（QEMU TCG 下截图窗口太窄，日志是可靠诊断通路）。
///
/// `frame`：调用方按设置决定是否携带的屏幕快照 —— **当前帧的拷贝**，不是渲染器引用。
/// 之所以拷贝：主循环不能在这里停下来等 PNG 压缩（zlib + CRC 要几十毫秒，
/// 足够掉两帧），所以编码放在本线程里做。
pub(crate) fn query_aether(
    text: String,
    timeout_secs: u64,
    tx: mpsc::Sender<AiEvent>,
    frame: Option<(Vec<u32>, usize, usize)>,
) {
    let run = || -> anyhow::Result<()> {
        println!("aether-compositor: AI 查询「{text}」连接 aetherd…");
        // connect_timeout：aetherd 不可达时快速失败，而不是无限阻塞
        let mut stream = IpcStream::connect(Duration::from_secs(3))
            .map_err(|e| anyhow::anyhow!("aetherd 不可达（127.0.0.1:{}）：{e}", aether_ipc::DEFAULT_PORT))?;
        println!("aether-compositor: AI 查询已连接，发送请求（超时 {timeout_secs}s）");
        stream.set_read_timeout(Some(Duration::from_secs(timeout_secs))).ok();
        let mut reader = BufReader::new(stream.try_clone()?);
        // 先注册为 UI 通道：否则 AI 触发的 L2+ 操作拿不到确认令牌（P1-8）
        register_ui(&mut stream, &mut reader)?;
        // 缩放到送模型尺寸 + PNG + base64（在**本线程**里做，见函数文档）
        let wire = frame
            .as_ref()
            .and_then(|(b, w, h)| crate::image::frame_for_model(b, *w, *h));
        match &wire {
            Some(f) => println!(
                "aether-compositor: 附带屏幕快照 {}×{}（base64 {} KiB）",
                f.w,
                f.h,
                f.png_b64.len() / 1024
            ),
            None if frame.is_some() => {
                println!("aether-compositor: 快照压缩后仍超出 IPC 行长上限，本轮不带图")
            }
            None => {}
        }
        stream.write_all(
            aether_ipc::encode(&Request::Chat {
        session_id: "shell-preview".into(),
        text,
        en: crate::i18n::is_en(),
        frame: wire,
    }).as_bytes(),
        )?;
        // 响应行在循环里读（每轮覆盖），这里不预置初值 —— 预置了反而会得到
        // "赋值后从未读取"的警告，而且容易让人以为它有意义。
        let mut line: String;
        let mut reply = String::new();
        let mut action: Option<(String, serde_json::Value)> = None;
        let mut confirm: Option<ConfirmRequest> = None;
        // 最后一条 ChatChunk 携带的推理通道（"local"/"cloud"），决定顶栏三态
        let mut channel: Option<String> = None;
        loop {
            line = read_line_capped(&mut reader, MAX_IPC_LINE)?;
            if line.is_empty() {
                break;
            }
            match aether_ipc::decode::<Response>(&line) {
                Ok(Response::ChatChunk { delta, done, channel: ch, .. }) => {
                    // 累计上限（审计 L-14）：模型可以一直吐，合成器不能一直吃
                    if reply.len() + delta.len() > MAX_CHAT_BYTES {
                        anyhow::bail!(
                            "AI 回复超过 {} 字节上限，已中止本轮（防内存耗尽）",
                            MAX_CHAT_BYTES
                        );
                    }
                    reply.push_str(&delta);
                    if let Some(c) = ch {
                        channel = Some(c);
                    }
                    if done {
                        break;
                    }
                }
                Ok(Response::Action { name, arguments }) => {
                    println!("aether-compositor: 收到 Action {name} {arguments}");
                    action = Some((name, arguments));
                }
                // L2+ 操作：AI 想动手但需要用户点头，先弹确认卡片
                Ok(Response::NeedsConfirmation { tool, level, arguments, consequence, echo_required, token }) => {
                    println!("aether-compositor: AI 请求确认 {tool}（L{level}）");
                    confirm = Some(ConfirmRequest::from_ipc(
                        tool, level, arguments, consequence, echo_required, token, ConfirmOrigin::Ai,
                    ));
                }
                Ok(Response::Error { message, .. }) => {
                    reply = format!("⚠ {message}");
                    break;
                }
                _ => {}
            }
        }
        if let Some(c) = confirm {
            let _ = tx.send(AiEvent::Confirm(Box::new(c)));
            return Ok(());
        }
        println!("aether-compositor: AI 查询完成，回复 {} 字", reply.chars().count());
        let preview: String = reply.chars().take(96).collect();
        println!("aether-compositor: AI 回复: {preview}");
        let _ = tx.send(AiEvent::Reply(reply, channel));
        if let Some((name, args)) = action {
            let _ = tx.send(AiEvent::Action(name, args));
        }
        Ok(())
    };
    if let Err(e) = run() {
        println!("aether-compositor: AI 查询失败: {e}");
        let _ = tx.send(AiEvent::Error(e.to_string()));
    }
}
