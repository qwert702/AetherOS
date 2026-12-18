//! Wayland 服务端：Unix socket 监听与连接生命周期（**Linux-only**）。
//!
//! 这一层**只做字节搬运**：socket 收字节 → `Session::handle` → 事件写回。
//! 协议逻辑全在 `session` 里 —— 那样才能在开发机上测（W1–W4 的全部测试
//! 都不碰 socket）。所以这个文件出问题时，范围是明确的。
//!
//! ## 线程模型
//!
//! 每个连接一个 `Session`（Wayland 的对象 id 只在连接内有意义），
//! 连接线程处理完一批消息就把自己的会话**克隆一份**同步进 `sessions`；
//! 渲染主循环每帧读一遍（`sync_wayland`）。克隆在 spike 阶段的开销可接受 ——
//! 换来的是渲染线程完全不用加锁等 I/O。
//!
//! ## fd 的处理
//!
//! `wl_shm.create_pool` 带一个 fd，经 `SCM_RIGHTS` 传（**不在消息体里**）。
//! 本层用 `recvmsg` 收 ancillary data，解析出的 fd 进 `Session` 的 fd 队列，
//! 由 `handle_with_fds` 按 `h` 参数顺序回填；`shm` 模块在 Linux 下 mmap 成
//! pool 数据。收包解析见 `fd` 模块，映射见 `shm::map_pool_fd`。
//!
//! 平台边界：本文件整体在 `cfg(target_os = "linux")` 下；Windows 开发机
//! 不编译此实现，fd 映射走 `shm` 的 stub（明确报错，不 panic）。
//!
//! ## 槽位的生命周期（2026-11-21 审计）
//!
//! 早期版本断开连接只把槽位**覆盖**成空会话、从不回收，`Vec` 长度只增不减：
//! 桌面正常开关 16 次客户端之后，`len == MAX_WAYLAND_CONNS`，之后所有新连接
//! 全被拒 —— 表现是"新窗口再也开不出来"，直到合成器重启。现在槽位是
//! `Option<Session>`，断开置 `None`，新连接优先复用。

#[cfg(target_os = "linux")]
mod imp {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// 同时连接的客户端上限（2026-10-02 审计 L-16）：此前每来一个连接就 push 一个
    /// `Session` 并起一条线程，**没有上限** —— 本机任何进程都能把合成器（root）的
    /// 线程与内存吃光。取 16：一个桌面上同时说话的 Wayland 客户端不会有这么多，
    /// 而这个数字**与 aetherd 的 32 不是同一口径**（aetherd 面向本机所有工具连接，
    /// 合成器只面向桌面客户端，后者更小是刻意的）。
    const MAX_WAYLAND_CONNS: usize = 16;

    /// 跨读待解析缓冲的上限（超过即认定对端在灌垃圾，断开）。
    const MAX_PENDING: usize = 1024 * 1024;

    // `imp` 是 server 的**子模块**，所以这里必须写全路径 ——
    // `super::object` 只到 server，够不到 wayland 的兄弟模块
    use crate::wayland::object::DISPLAY_ID;
    use crate::wayland::protocol::Interface;
    use crate::wayland::session::{iface_by_name, Session};
    use crate::wayland::wire::{Arg, Message};

    /// 一个连接槽：**连接号 + 会话**。
    ///
    /// 连接号必须与 `Session` 存在一起，而不是由渲染侧按下标推 —— 槽位会被
    /// 复用到别的客户端身上（见 `alloc_slot`），下标不等于身份。
    struct Slot {
        conn: u32,
        session: Session,
    }

    /// 合成器要推给某个连接的输入意图。
    ///
    /// **为什么不直接推 `Message`**：事件要带 serial、而且只有连接线程手里的
    /// `Session` 才知道客户端有没有 `wl_pointer` 对象、指针停在哪个 surface。
    /// 所以队列里放"意图"，由连接线程在自己的会话上生成事件 —— 这样协议状态
    /// 始终只有一个所有者，不需要跨线程加锁。
    ///
    /// 2026-12-12：输入法的 `TiPreedit`/`TiCommit` 带 `String`，所以这里
    /// **不能再 `Copy`** —— 从"全是定长标量"变成"有堆数据"，拷贝一次就是
    /// 一次分配。克隆的成本落在"每次上屏一次"上，可忽略。
    #[derive(Debug, Clone, PartialEq)]
    pub enum Input {
        Enter { surface: u32, x: f32, y: f32 },
        Leave,
        Motion { x: f32, y: f32 },
        Button { button: u32, pressed: bool },
        Axis { axis: u32, value: f32 },
        /// 键盘焦点交给某块 surface
        KbdEnter { surface: u32 },
        /// 收回键盘焦点
        KbdLeave,
        /// 一个按键（evdev 原值；+8 由 `Session` 做）
        Key { code: u16, pressed: bool },
        /// 拼音串（未上屏的拼字），`cursor` 是字节位置
        TiPreedit { text: String, cursor: u32 },
        /// 上屏文本
        TiCommit { text: String },
        /// 让客户端删光标前后各若干字符
        TiDelete { before: u32, after: u32 },
    }

    /// 输入通道表：连接号 → 该连接线程的收件箱。
    ///
    /// 起这个名字不只是为了压掉 clippy 的 type_complexity：同一个类型在
    /// `WaylandServer`、`accept_loop`、`handle_conn` 三处出现，
    /// 以后要换成有界通道或别的容器，只改这一行。
    type Sinks = Arc<Mutex<Vec<(u32, std::sync::mpsc::Sender<Input>)>>>;

    /// 监听中的 Wayland 服务端。
    pub struct WaylandServer {
        /// 所有连接的会话快照（渲染主循环按 `revision` 增量读）；`None` = 已断开的空槽
        slots: Arc<Mutex<Vec<Option<Slot>>>>,
        /// 状态版本号：连接线程每同步一次 +1，渲染侧据此跳过整帧无变化的重拷贝
        rev: Arc<AtomicU64>,
        /// 连接号分配器（从 1 起，**不复用**：复用了就会把旧窗口认成新客户端的）
        next_conn: Arc<AtomicU32>,
        /// 输入通道：连接号 → 该连接线程的收件箱
        sinks: Sinks,
        socket_path: PathBuf,
    }

    /// 给 Wayland 客户端用的 runtime 目录。
    ///
    /// 优先 `$XDG_RUNTIME_DIR`（若存在且是目录），否则 `/run/user/<uid>`。
    /// 都没有时退回 `/run/aether` —— 一个确定的、root 可写的位置，
    /// 好过"什么都连不上但不说是哪一步失败"。
    pub fn runtime_dir() -> PathBuf {
        if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR") {
            let p = PathBuf::from(d);
            if p.is_dir() {
                return p;
            }
        }
        // SAFETY: getuid 无参数、不会失败，读的是本进程真实 uid
        let uid = unsafe { libc::getuid() };
        let p = PathBuf::from(format!("/run/user/{uid}"));
        if p.is_dir() {
            return p;
        }
        PathBuf::from("/run/aether")
    }

    /// 默认 socket 路径：`<runtime_dir>/wayland-0`。
    ///
    /// 名字是 `wayland-0` 而不是 `aether-0`：客户端库按这个约定找显示，
    /// 换名字等于要用户自己设 `WAYLAND_DISPLAY`，那这道门就白开了。
    pub fn socket_path() -> PathBuf {
        runtime_dir().join("wayland-0")
    }

    impl WaylandServer {
        /// 在指定路径上监听（通常是 `$XDG_RUNTIME_DIR/wayland-0`）。
        pub fn bind(path: &Path) -> std::io::Result<Self> {
            // 上次没清干净的 socket 文件会让 bind 直接失败（EADDRINUSE），
            // 而"服务起不来"的表现是"客户端连不上"，很难联想到残留文件
            let _ = std::fs::remove_file(path);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
                // 客户端要能连上：目录 0700（只有本用户）。失败不改流程 ——
                // 例如在已有 /run/user/0（0755 但属 root）的环境里这步本来就会失败
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
            let listener = UnixListener::bind(path)?;
            // socket 本身也收紧：默认受 umask 影响，可能是 0777
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            let slots = Arc::new(Mutex::new(Vec::new()));
            let rev = Arc::new(AtomicU64::new(0));
            let next_conn = Arc::new(AtomicU32::new(1));
            let sinks = Arc::new(Mutex::new(Vec::new()));
            {
                // 线程拿的是**同一组** Arc（克隆），断掉任何一个链接都会让渲染侧
                // 的版本号永远不变 —— 那表现是"第一个客户端之后就再也不刷新"
                let (s, r, n, k) = (
                    Arc::clone(&slots),
                    Arc::clone(&rev),
                    Arc::clone(&next_conn),
                    Arc::clone(&sinks),
                );
                std::thread::spawn(move || accept_loop(listener, s, r, n, k));
            }
            Ok(Self { slots, rev, next_conn, sinks, socket_path: path.to_path_buf() })
        }

        /// 当前活着的连接（连接号 + 会话快照）。已断开的槽位不在结果里。
        pub fn sessions(&self) -> Vec<(u32, Session)> {
            self.slots
                .lock()
                .map(|g| {
                    g.iter()
                        .flatten()
                        .map(|s| (s.conn, s.session.clone()))
                        .collect()
                })
                .unwrap_or_default()
        }

        /// 状态版本号。变了才需要重新取 `sessions()`。
        pub fn revision(&self) -> u64 {
            self.rev.load(Ordering::Acquire)
        }

        /// 只有状态变化过才返回快照，否则 `None`。
        ///
        /// 为什么需要：`sessions()` 会克隆每个会话（含每个 surface 的像素，
        /// 960×540 就是 2 MB/帧）。空闲时每帧白拷一次，CPU 与内存带宽都白烧。
        pub fn sessions_if_changed(&self, seen: &mut u64) -> Option<Vec<(u32, Session)>> {
            let now = self.revision();
            if now == *seen {
                return None;
            }
            *seen = now;
            Some(self.sessions())
        }

        /// 有客户端在连吗（没有任何 surface 时可以让渲染省一次同步）。
        pub fn has_clients(&self) -> bool {
            self.slots
                .lock()
                .map(|g| {
                    g.iter()
                        .flatten()
                        .any(|s| !s.session.mapped.is_empty())
                })
                .unwrap_or(false)
        }

        /// 这个连接上有没有"正在等输入"的 text_input（焦点在其 surface 上）。
        ///
        /// 桌面侧按一个字母前要先问这一句：**没有它就不能拦字母** ——
        /// 拦下来又发不出去（客户端没 enable text_input），用户看到的是
        /// "在客户端窗口里打字，字全丢了"。
        pub fn text_input_enabled(&self, conn: u32) -> bool {
            self.slots
                .lock()
                .map(|g| {
                    g.iter()
                        .flatten()
                        .any(|s| s.conn == conn && s.session.text_input_enabled())
                })
                .unwrap_or(false)
        }

        /// 把输入意图投给某个连接。
        ///
        /// 找不到连接（已断开）就丢弃：合成器不该因为"刚才那个客户端关了"
        /// 而改变输入处理流程。**不阻塞、不重试** —— 有界通道满了说明这个
        /// 客户端已经不读自己的 socket 了，丢事件比拖住 60fps 的主循环正确。
        fn push(&self, conn: u32, input: Input) {
            if let Ok(g) = self.sinks.lock() {
                if let Some((_, tx)) = g.iter().find(|(c, _)| *c == conn) {
                    let _ = tx.send(input);
                }
            }
        }

        /// 指针进入某个 surface（坐标是 surface 本地坐标）。
        pub fn pointer_enter(&self, conn: u32, surface: u32, x: f32, y: f32) {
            self.push(conn, Input::Enter { surface, x, y });
        }

        /// 指针离开当前 surface。
        pub fn pointer_leave(&self, conn: u32) {
            self.push(conn, Input::Leave);
        }

        /// 指针在 surface 内移动（本地坐标，调用方负责换算）。
        pub fn pointer_motion(&self, conn: u32, x: f32, y: f32) {
            self.push(conn, Input::Motion { x, y });
        }

        /// 按键（`btn::LEFT/MIDDLE/RIGHT`）。
        pub fn pointer_button(&self, conn: u32, button: u32, pressed: bool) {
            self.push(conn, Input::Button { button, pressed });
        }

        /// 滚轮：`value` 以 10 为一格，正值向下。
        pub fn pointer_axis(&self, conn: u32, axis: u32, value: f32) {
            self.push(conn, Input::Axis { axis, value });
        }

        /// 把键盘焦点交给某块 surface（桌面点击它的内容区时）。
        pub fn keyboard_enter(&self, conn: u32, surface: u32) {
            self.push(conn, Input::KbdEnter { surface });
        }

        /// 收回键盘焦点（点到别处、或窗口关掉）。
        pub fn keyboard_leave(&self, conn: u32) {
            self.push(conn, Input::KbdLeave);
        }

        /// 一个按键。`code` 是 evdev 原值，`pressed=false` 表示松开。
        pub fn keyboard_key(&self, conn: u32, code: u16, pressed: bool) {
            self.push(conn, Input::Key { code, pressed });
        }

        /// 拼字串（输入法候选还没上屏的那一段）。
        pub fn text_input_preedit(&self, conn: u32, text: &str, cursor: u32) {
            self.push(
                conn,
                Input::TiPreedit {
                    text: text.to_string(),
                    cursor,
                },
            );
        }

        /// 上屏：客户端把这段文本插进它自己的输入框。
        pub fn text_input_commit(&self, conn: u32, text: &str) {
            self.push(
                conn,
                Input::TiCommit {
                    text: text.to_string(),
                },
            );
        }

        /// 退格（焦点在客户端里时，删字由客户端自己做）。
        pub fn text_input_delete(&self, conn: u32, before: u32, after: u32) {
            self.push(conn, Input::TiDelete { before, after });
        }
    }


    impl Drop for WaylandServer {
        fn drop(&mut self) {
            // socket 文件不删会挡住下次启动（见 bind 里的注释）
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }

    /// 分配一个连接槽：优先复用已断开的空槽，其次追加；满则 `None`。
    ///
    /// 抽成独立函数是为了能在开发机上单测"断开后槽位能被复用"——
    /// 这正是早期版本丢掉的那条不变量。**连接号由调用方给且不复用**：
    /// 槽位可以复用，身份不行。
    fn alloc_slot(slots: &mut Vec<Option<Slot>>, conn: u32) -> Option<usize> {
        if let Some(i) = slots.iter().position(|s| s.is_none()) {
            slots[i] = Some(Slot { conn, session: Session::new() });
            return Some(i);
        }
        if slots.len() < MAX_WAYLAND_CONNS {
            slots.push(Some(Slot { conn, session: Session::new() }));
            return Some(slots.len() - 1);
        }
        None
    }

    fn accept_loop(
        listener: UnixListener,
        slots: Arc<Mutex<Vec<Option<Slot>>>>,
        rev: Arc<AtomicU64>,
        next_conn: Arc<AtomicU32>,
        sinks: Sinks,
    ) {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let conn = next_conn.fetch_add(1, Ordering::Relaxed);
            // 占一个槽位；连接线程之后一直写这个索引
            let idx = match slots.lock() {
                Ok(mut g) => match alloc_slot(&mut g, conn) {
                    Some(i) => i,
                    None => {
                        drop(g);
                        eprintln!("[wayland] 连接数已达上限（{MAX_WAYLAND_CONNS}），拒绝新连接");
                        // 拒绝也要节流：否则对端狂连会把控制台与日志刷爆。
                        // 注意必须在**放锁之后**睡 —— 持锁睡会卡住渲染线程的
                        // `sessions()` / `has_clients()`（每帧都调）。
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                },
                Err(_) => continue,
            };
            // 每连接一条输入通道。有界（默认无界，但发送端只有本进程主循环，
            // 且 `push` 不做重试 —— 真正的背压保护是"丢了就丢了"）。
            let (tx, rx) = std::sync::mpsc::channel::<Input>();
            if let Ok(mut g) = sinks.lock() {
                g.push((conn, tx));
            }
            let shared = Arc::clone(&slots);
            let shared_rev = Arc::clone(&rev);
            let shared_sinks = Arc::clone(&sinks);
            std::thread::spawn(move || {
                handle_conn(stream, shared, shared_rev, idx, conn, rx, shared_sinks)
            });
        }
    }

    /// 缓冲区里"完整消息"的总长度（跨读重组）。
    ///
    /// 实现放在 `wire`（纯逻辑，可在开发机上单测）；这里只做转发，
    /// 让 server 这一层继续保持"只做字节搬运"。
    fn complete_prefix_len(buf: &[u8]) -> usize {
        crate::wayland::wire::complete_prefix_len(buf)
    }

    fn handle_conn(
        mut stream: UnixStream,
        slots: Arc<Mutex<Vec<Option<Slot>>>>,
        rev: Arc<AtomicU64>,
        idx: usize,
        conn: u32,
        rx: std::sync::mpsc::Receiver<Input>,
        sinks: Sinks,
    ) {
        use std::os::unix::io::AsRawFd;
        let mut session = Session::new();
        let mut buf = [0u8; 16384];
        // 跨读残留（不足一条完整消息的尾巴），见 complete_prefix_len 的说明
        let mut pending: Vec<u8> = Vec::new();
        // 本连接收到、尚未被消息消费的 fd（FIFO）。fd 随 `SCM_RIGHTS` 到，
        // 由 `Session::handle_with_fds` 按 `h` 参数顺序取走；连接断开时
        // 队列里残余的 fd 必须关闭 —— `SCM_RIGHTS` 传过来的是独立描述符
        // 副本，不关会泄漏在合成器进程里。
        let mut fd_queue: Vec<i32> = Vec::new();
        // 输入事件的时间戳基准（协议里 button/axis 要毫秒时间）
        let start = std::time::Instant::now();
        let raw_fd = stream.as_raw_fd();
        'conn: loop {
            // ---- 1) 先发输入事件 ----
            //
            // 为什么在这里而不是另起线程：事件要带 serial、要知道客户端有没有
            // `wl_pointer` —— 那些状态只有本线程手里的 `Session` 有。
            while let Ok(input) = rx.try_recv() {
                let ms = start.elapsed().as_millis() as u32;
                let events = match input {
                    Input::Enter { surface, x, y } => session.pointer_enter(surface, x, y),
                    Input::Leave => session.pointer_leave(None),
                    Input::Motion { x, y } => session.pointer_motion(x, y),
                    Input::Button { button, pressed } => {
                        session.pointer_button(button, pressed, ms)
                    }
                    Input::Axis { axis, value } => session.pointer_axis(axis, value, ms),
                    Input::KbdEnter { surface } => session.keyboard_enter(surface),
                    Input::KbdLeave => session.keyboard_leave(),
                    Input::Key { code, pressed } => session.keyboard_key(code, pressed, ms),
                    Input::TiPreedit { text, cursor } => {
                        session.text_input_preedit(&text, cursor)
                    }
                    Input::TiCommit { text } => session.text_input_commit(&text),
                    Input::TiDelete { before, after } => session.text_input_delete(before, after),
                };
                for ev in &events {
                    if send_event(&mut stream, &session, ev).is_err() {
                        break 'conn;
                    }
                }
            }

            // ---- 2) 等 socket 可读（16ms 超时）----
            //
            // 为什么不用阻塞 read：输入事件要主动推给客户端，阻塞在 read 上
            // 就没有机会看输入队列。16ms 是"约一帧"，人感知不到，而 16 个
            // 连接全空闲时也只是每秒 960 次空转。
            //
            // 不用 eventfd/自管道唤醒：那要把 poll 从 1 个 fd 变成 2 个、
            // 还要管 pipe 的读写端生命周期，收益只有 16ms 延迟。
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: pfd 是栈上单个合法结构，nfds=1，poll 只读该内存
            let rc = unsafe { libc::poll(&mut pfd, 1, 16) };
            if rc < 0 {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if errno == libc::EINTR {
                    continue;
                }
                break;
            }
            if rc == 0 {
                continue; // 超时：只是没数据，回去看输入队列
            }

            // ---- 3) 读请求 ----
            // 必须用 `recvmsg`（而不是 `read`）：pool fd 在 ancillary data 里，
            // 普通读会把 fd 丢掉，pool 永远停在 Pending。
            let received = match crate::wayland::fd::recvmsg_fds(&stream, &mut buf) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("[wayland] recvmsg 失败: {e}");
                    break;
                }
            };
            if received.bytes == 0 {
                break; // 客户端正常关闭
            }
            fd_queue.extend(received.fds);
            pending.extend_from_slice(&buf[..received.bytes]);
            if pending.len() > MAX_PENDING {
                eprintln!("[wayland] 待解析缓冲超过 {MAX_PENDING} 字节，断开连接");
                break;
            }
            let complete = complete_prefix_len(&pending);
            if complete == 0 {
                continue; // 还没凑够一条完整消息，继续读
            }
            let events = match session.handle_with_fds(&pending[..complete], &mut fd_queue) {
                Ok(ev) => ev,
                Err(e) => {
                    // 协议错误：按协议回 wl_display.error 再断开。
                    // 不发这一条客户端只会看到"连接莫名断了"，无从排查
                    let err = Message {
                        object_id: DISPLAY_ID,
                        opcode: 0,
                        args: vec![
                            Arg::Object(e.object_id),
                            Arg::Uint(e.code),
                            Arg::Str(e.message.clone()),
                        ],
                    };
                    let _ = send_event(&mut stream, &session, &err);
                    break;
                }
            };
            pending.drain(..complete);
            // 把会话状态同步出去（渲染主循环按版本号增量读）
            if let Ok(mut g) = slots.lock() {
                if idx < g.len() {
                    g[idx] = Some(Slot { conn, session: session.clone() });
                    rev.fetch_add(1, Ordering::Release);
                }
            }
            for ev in &events {
                if send_event(&mut stream, &session, ev).is_err() {
                    break;
                }
            }
        }
        // 断开：关掉队列里残余的 fd，再释放槽位（置 `None` 而不是覆盖成空会话，
        // 否则槽位永不回收、连接数上限会在开关 16 次客户端之后把新客户端全挡在外面）。
        // `sync_wayland` 会把对应窗口移除。
        for fd in fd_queue {
            crate::wayland::shm::close_fd(fd);
        }
        // 输入通道也要摘掉：留着会让 `pointer_*` 一直往一个没人收的队列里塞
        if let Ok(mut g) = sinks.lock() {
            g.retain(|(c, _)| *c != conn);
        }
        if let Ok(mut g) = slots.lock() {
            if idx < g.len() {
                g[idx] = None;
                // 断开也要 +1：否则最后一个客户端关掉后，渲染侧永远收不到
                // "这个窗口该消失"的信号，窗口会一直挂在桌面上
                rev.fetch_add(1, Ordering::Release);
            }
        }
    }

    /// 按对象接口 + opcode 查**事件**签名并编码。
    ///
    /// 查不到签名时用空签名 —— 那意味着对象表里没有这个 id（不该发生），
    /// 编出一条空消息也比 panic 好：合成器 `restart:false`，崩一次桌面就没了。
    fn encode_event(session: &Session, msg: &Message) -> Vec<u8> {
        let sig = session
            .objects
            .interface_of(msg.object_id)
            .and_then(iface_by_name)
            .and_then(|i: &'static Interface| i.event_signature_of(msg.opcode))
            .unwrap_or("");
        msg.encode(sig)
    }

    /// 发一条事件：消息体走 `write`，**带 fd 的走 `sendmsg`**。
    ///
    /// 目前只有 `wl_keyboard.keymap` 带 fd：把内嵌的键位表写进 memfd，随消息
    /// 经 `SCM_RIGHTS` 送出去。fd 建不出来时**退回 no_keymap**（format=0）：
    /// 宁可客户端翻不出字符，也不要因为一个 fd 把整条 Wayland 连接断掉 ——
    /// 连接一断，那个窗口就整个消失了。
    fn send_event(stream: &mut UnixStream, session: &Session, ev: &Message) -> std::io::Result<()> {
        let bytes = encode_event(session, ev);
        if !ev.args.iter().any(|a| matches!(a, Arg::Fd(_))) {
            return stream.write_all(&bytes);
        }
        use std::os::unix::io::AsRawFd;
        match crate::wayland::keymap::memfd("aether-keymap", crate::wayland::keymap::KEYMAP_US.as_bytes())
        {
            Ok(fd) => crate::wayland::fd::sendmsg_fds(stream, &bytes, &[fd.as_raw_fd()])
                .map_err(|e| std::io::Error::other(e.to_string())),
            Err(e) => {
                eprintln!("[wayland] keymap memfd 失败（{e}），退回 no_keymap");
                let mut patched = ev.clone();
                patched.args = vec![Arg::Uint(0), Arg::Fd(-1), Arg::Uint(0)];
                stream.write_all(&encode_event(session, &patched))
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn slots_are_reused_after_disconnect() {
            let mut slots: Vec<Option<Slot>> = Vec::new();
            for i in 1..=MAX_WAYLAND_CONNS as u32 {
                assert!(alloc_slot(&mut slots, i).is_some());
            }
            assert_eq!(slots.len(), MAX_WAYLAND_CONNS);
            // 满了：拒绝，而不是无限增长
            assert_eq!(alloc_slot(&mut slots, 99), None);

            // 第 3 个客户端断开
            slots[3] = None;
            // 新客户端复用这个槽，而不是被上限拒绝 —— 但**连接号是新的**
            assert_eq!(alloc_slot(&mut slots, 100), Some(3));
            assert_eq!(slots.len(), MAX_WAYLAND_CONNS);
            assert_eq!(slots[3].as_ref().map(|s| s.conn), Some(100));
        }

        #[test]
        fn allocate_prefers_lowest_free_slot() {
            // `vec![None; n]` 要求元素 Clone，Slot 不是（它持有 Session）——
            // 用 repeat_with 造空槽，别给 Slot 加一个只为测试存在的 Clone
            let mut slots: Vec<Option<Slot>> = std::iter::repeat_with(|| None).take(4).collect();
            assert_eq!(alloc_slot(&mut slots, 1), Some(0));
            slots[1] = None;
            slots[2] = Some(Slot { conn: 2, session: Session::new() });
            // 0 已占，1 空 → 取 1
            assert_eq!(alloc_slot(&mut slots, 3), Some(1));
        }

        /// A2 的端到端证据：**真的 bind、真的连、真的回包**。
        ///
        /// 之前所有测试都在 `Session` 层，socket 这一层从没跑过 —— 那正是
        /// "实现了但没接线"能藏这么久的原因（编译通过 ≠ 客户端连得上）。
        /// 只在 Linux 上跑（CI 的 ubuntu job 覆盖）。
        #[test]
        fn bind_accepts_client_and_advertises_globals() {
            use std::io::Read;
            let dir = std::env::temp_dir().join(format!("aether-wl-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("wayland-0");
            let srv = WaylandServer::bind(&path).expect("bind 应成功");
            let mut s = UnixStream::connect(&path).expect("客户端应能连上");
            s.set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .expect("设读超时");

            // wl_display.get_registry(new_id = 2)，签名 "n"
            let msg = Message {
                object_id: DISPLAY_ID,
                opcode: 1,
                args: vec![Arg::NewId(2)],
            }
            .encode("n");
            s.write_all(&msg).expect("写请求");

            let mut buf = [0u8; 8192];
            let n = s.read(&mut buf).expect("服务端应回包");
            assert!(n >= 8, "至少一条完整消息头，实际 {n} 字节");
            let text = String::from_utf8_lossy(&buf[..n]);
            assert!(
                text.contains("wl_compositor") || text.contains("wl_shm"),
                "回包应 advertise 全局接口：{text:?}"
            );

            // 版本号机制：客户端连上并 commit 后，rev 必须动过
            assert!(srv.revision() > 0, "收到消息后版本号应递增");
            drop(srv);
            let _ = std::fs::remove_dir_all(&dir);
        }

        fn path_for(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
            let dir = std::env::temp_dir()
                .join(format!("aether-wl-{tag}-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join("wayland-0");
            (dir, path)
        }

        fn send_req(s: &mut UnixStream, obj: u32, op: u16, args: Vec<Arg>, sig: &str) {
            let m = Message { object_id: obj, opcode: op, args };
            s.write_all(&m.encode(sig)).expect("写请求");
        }

        /// 读若干条消息头。
        ///
        /// **必须按"期望条数"读，不能假设一次 `read` 就是全部**：服务端对
        /// capabilities 与 name 是两次 `write_all`，Unix socket 上客户端一次
        /// read 可能只拿到第一条 —— 第一次写这个测试时就是这么在 CI 上挂的。
        fn recv_heads(s: &mut UnixStream, want: usize) -> Vec<(u32, u16)> {
            use std::io::Read;
            let mut out = Vec::new();
            let mut buf = [0u8; 8192];
            while out.len() < want {
                let n = match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => break, // 超时：把已有的还给调用方去断言
                };
                let mut rest = &buf[..n];
                while rest.len() >= 8 {
                    let Ok((obj, op, len)) = crate::wayland::wire::peek_header(rest) else { break };
                    out.push((obj, op));
                    if len == 0 || len > rest.len() {
                        break;
                    }
                    rest = &rest[len..];
                }
            }
            out
        }

        /// 输入链路的端到端证据（Linux-only）：真客户端 bind `wl_seat` →
        /// `get_pointer` → 合成器推 `enter` → 客户端真的收到。
        ///
        /// 这条比"Session 层生成的事件对不对"重要得多：它同时覆盖 poll 循环、
        /// 输入通道（mpsc）、事件编码与 socket 写 —— 任何一环断了都收不到。
        #[test]
        fn pointer_events_reach_a_real_client() {
            let (dir, path) = path_for("seat");
            let srv = WaylandServer::bind(&path).expect("bind 应成功");
            let mut s = UnixStream::connect(&path).expect("客户端应能连上");
            s.set_read_timeout(Some(std::time::Duration::from_secs(3))).expect("读超时");

            // 1) registry → 5 个 global（compositor / shm / xdg_wm_base / seat / text_input_manager）
            send_req(&mut s, DISPLAY_ID, 1, vec![Arg::NewId(2)], "n");
            let globals = recv_heads(&mut s, 5);
            assert!(globals.len() >= 5, "应有 5 个 global，实得 {globals:?}");

            // 2) bind wl_compositor（name=1）→ create_surface(5)；两者都无回包
            send_req(
                &mut s,
                2,
                0,
                vec![Arg::Uint(1), Arg::Str("wl_compositor".into()), Arg::Uint(4), Arg::NewId(3)],
                "usun",
            );
            send_req(&mut s, 3, 0, vec![Arg::NewId(5)], "n");

            // 3) bind wl_seat（name=4）→ capabilities + name
            send_req(
                &mut s,
                2,
                0,
                vec![Arg::Uint(4), Arg::Str("wl_seat".into()), Arg::Uint(4), Arg::NewId(4)],
                "usun",
            );
            let seat = recv_heads(&mut s, 2);
            assert_eq!(seat.first(), Some(&(4, 0)), "第一条应是 capabilities：{seat:?}");
            assert_eq!(seat.get(1), Some(&(4, 1)), "第二条应是 name：{seat:?}");

            // 4) get_pointer(new_id = 6) + sync(7)
            //
            // **sync 不能省**：服务端是另一个线程、16ms 一个 poll 周期，
            // `pointer_enter` 若在它处理 get_pointer 之前到达，会话里还没有
            // `wl_pointer` 对象，事件会被正确但"过早"地丢弃 —— 那是协议语义，
            // 不是 bug。`wl_display.sync` 保证"到这为止的请求都已处理"。
            send_req(&mut s, 4, 0, vec![Arg::NewId(6)], "n");
            send_req(&mut s, DISPLAY_ID, 0, vec![Arg::NewId(7)], "n");
            let done = recv_heads(&mut s, 2);
            assert!(done.contains(&(7, 0)), "sync 应回 done：{done:?}");

            // 5) 合成器推 enter —— 这是"指针能进窗口"的全部含义
            srv.pointer_enter(1, 5, 12.0, 34.0);
            let ev = recv_heads(&mut s, 1);
            assert_eq!(ev.first(), Some(&(6, 0)), "客户端应收到 wl_pointer.enter：{ev:?}");

            // 6) 移出 → leave 也必须到
            srv.pointer_leave(1);
            let ev = recv_heads(&mut s, 1);
            assert_eq!(ev.first(), Some(&(6, 1)), "应收到 wl_pointer.leave：{ev:?}");

            drop(srv);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// 键盘端到端：get_keyboard → keymap → enter → key(evdev+8) 真的走过 socket。
        ///
        /// 这条测的是"接线"而不是协议细节：服务端是另一个线程，任何一步少一个
        /// `sync`，事件就会被（正确地）丢在一个还不存在的对象上 —— 客户端"连上了
        /// 却一个键都收不到"的典型原因就在这里。
        #[test]
        fn keyboard_events_reach_a_real_client() {
            let (dir, path) = path_for("kbd");
            let srv = WaylandServer::bind(&path).expect("bind 应成功");
            let mut s = UnixStream::connect(&path).expect("客户端应能连上");
            s.set_read_timeout(Some(std::time::Duration::from_secs(3))).expect("读超时");

            // 1) registry → 5 个 global
            send_req(&mut s, DISPLAY_ID, 1, vec![Arg::NewId(2)], "n");
            let globals = recv_heads(&mut s, 5);
            assert!(globals.len() >= 5, "应有 5 个 global：{globals:?}");

            // 2) compositor + surface（都在同一次批处理里，无回包）
            send_req(
                &mut s,
                2,
                0,
                vec![Arg::Uint(1), Arg::Str("wl_compositor".into()), Arg::Uint(4), Arg::NewId(3)],
                "usun",
            );
            send_req(&mut s, 3, 0, vec![Arg::NewId(5)], "n");

            // 3) bind wl_seat → capabilities（必须含 KEYBOARD，否则客户端不会 get_keyboard）
            send_req(
                &mut s,
                2,
                0,
                vec![Arg::Uint(4), Arg::Str("wl_seat".into()), Arg::Uint(4), Arg::NewId(4)],
                "usun",
            );
            let seat = recv_heads(&mut s, 2);
            assert_eq!(seat.first(), Some(&(4, 0)), "第一条应是 capabilities：{seat:?}");

            // 4) get_keyboard + sync：keymap 是 get_keyboard 的直接回包，
            //    客户端在这条到达前不接受任何 key 事件
            send_req(&mut s, 4, 1, vec![Arg::NewId(6)], "n");
            send_req(&mut s, DISPLAY_ID, 0, vec![Arg::NewId(7)], "n");
            let out = recv_heads(&mut s, 3);
            assert!(out.contains(&(6, 0)), "应收到 wl_keyboard.keymap：{out:?}");

            // 5) enter：桌面点击窗口内容区时推的
            srv.keyboard_enter(1, 5);
            let ev = recv_heads(&mut s, 1);
            assert_eq!(ev.first(), Some(&(6, 1)), "应收到 wl_keyboard.enter：{ev:?}");

            // 6) 一个按键：evdev 30(A) 到客户端应是 38（这条真走 encode_event）
            srv.keyboard_key(1, 30, true);
            let ev = recv_heads(&mut s, 1);
            assert_eq!(ev.first(), Some(&(6, 3)), "应收到 wl_keyboard.key：{ev:?}");

            // 7) 收回焦点：leave 也必须到
            srv.keyboard_leave(1);
            let ev = recv_heads(&mut s, 1);
            assert_eq!(ev.first(), Some(&(6, 2)), "应收到 wl_keyboard.leave：{ev:?}");

            drop(srv);
            let _ = std::fs::remove_dir_all(&dir);
        }

        /// 输入法端到端：bind 管理器 → `get_text_input` → enable → 焦点到达 →
        /// 拼音 / 上屏真的走过 socket。
        ///
        /// **注意这条不 bind `wl_keyboard`**：客户端只要有 text_input 就能进入
        /// 输入态（enter/leave 跟随键盘焦点，而不是"必须先有 wl_keyboard"）。
        /// 这正是真实 toolkit 的顺序（先建窗口、再 enable 输入法）。
        #[test]
        fn text_input_events_reach_a_real_client() {
            let (dir, path) = path_for("text-input");
            let srv = WaylandServer::bind(&path).expect("bind 应成功");
            let mut s = UnixStream::connect(&path).expect("客户端应能连上");
            s.set_read_timeout(Some(std::time::Duration::from_secs(3))).expect("读超时");

            // 1) registry → 5 个 global
            send_req(&mut s, DISPLAY_ID, 1, vec![Arg::NewId(2)], "n");
            let globals = recv_heads(&mut s, 5);
            assert!(globals.len() >= 5, "应有 5 个 global：{globals:?}");

            // 2) compositor + surface
            send_req(
                &mut s,
                2,
                0,
                vec![Arg::Uint(1), Arg::Str("wl_compositor".into()), Arg::Uint(4), Arg::NewId(3)],
                "usun",
            );
            send_req(&mut s, 3, 0, vec![Arg::NewId(5)], "n");

            // 3) seat（capabilities + name）
            send_req(
                &mut s,
                2,
                0,
                vec![Arg::Uint(4), Arg::Str("wl_seat".into()), Arg::Uint(4), Arg::NewId(4)],
                "usun",
            );
            let seat = recv_heads(&mut s, 2);
            assert_eq!(seat.first(), Some(&(4, 0)), "应收到 capabilities：{seat:?}");

            // 4) bind 管理器（name=5）→ get_text_input(9) → enable → sync
            send_req(
                &mut s,
                2,
                0,
                vec![
                    Arg::Uint(5),
                    Arg::Str("zwp_text_input_manager_v3".into()),
                    Arg::Uint(1),
                    Arg::NewId(8),
                ],
                "usun",
            );
            send_req(&mut s, 8, 1, vec![Arg::NewId(9), Arg::Object(4)], "no");
            send_req(&mut s, 9, 1, vec![], "");
            send_req(&mut s, DISPLAY_ID, 0, vec![Arg::NewId(10)], "n");
            // **要读 2 条**：sync 回的是 `done` + `wl_display.delete_id` 两条。
            // 原来写 `recv_heads(1)`，在"两条恰好同一读到达"时侥幸没事（内层循环把
            // 一个 read 里的消息全收下），Linux CI 上两条被拆成两读时 delete_id 就
            // 留在流里，下一步把 (1, 1) 当成了第一条事件（PR #15 后 CI 红在这）。
            let done = recv_heads(&mut s, 2);
            assert!(done.contains(&(10, 0)), "sync 应回 done：{done:?}");

            // 5) 焦点到达：enable 时没焦点，enter 必须在这里补上（+ done）
            srv.keyboard_enter(1, 5);
            let ev = recv_heads(&mut s, 2);
            assert_eq!(ev.first(), Some(&(9, 0)), "应收到 text_input.enter：{ev:?}");
            assert_eq!(ev.get(1), Some(&(9, 5)), "enter 之后必须跟 done：{ev:?}");

            // 6) 拼音串
            srv.text_input_preedit(1, "ni", 2);
            let ev = recv_heads(&mut s, 2);
            assert_eq!(ev.first(), Some(&(9, 2)), "应收到 preedit_string：{ev:?}");

            // 7) 上屏：清拼音 + commit_string + done 三条一起到
            srv.text_input_commit(1, "你好");
            let ev = recv_heads(&mut s, 3);
            let ops: Vec<u16> = ev.iter().map(|(_, op)| *op).collect();
            assert_eq!(ops, vec![2, 3, 5], "preedit 清零 → commit_string → done：{ev:?}");

            drop(srv);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

// W5：渲染主循环已接（2026-12-04，A2）。`runtime_dir`/`socket_path` 供启动侧取默认位置，
// 客户端通过环境变量 `XDG_RUNTIME_DIR` + `WAYLAND_DISPLAY=wayland-0` 找到这里。
#[cfg(target_os = "linux")]
pub use imp::{runtime_dir, socket_path, WaylandServer};
