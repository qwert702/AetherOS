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

    /// 监听中的 Wayland 服务端。
    pub struct WaylandServer {
        /// 所有连接的会话快照（渲染主循环按 `revision` 增量读）；`None` = 已断开的空槽
        slots: Arc<Mutex<Vec<Option<Slot>>>>,
        /// 状态版本号：连接线程每同步一次 +1，渲染侧据此跳过整帧无变化的重拷贝
        rev: Arc<AtomicU64>,
        /// 连接号分配器（从 1 起，**不复用**：复用了就会把旧窗口认成新客户端的）
        next_conn: Arc<AtomicU32>,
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
            {
                // 线程拿的是**同一组** Arc（克隆），断掉任何一个链接都会让渲染侧
                // 的版本号永远不变 —— 那表现是"第一个客户端之后就再也不刷新"
                let (s, r, n) = (Arc::clone(&slots), Arc::clone(&rev), Arc::clone(&next_conn));
                std::thread::spawn(move || accept_loop(listener, s, r, n));
            }
            Ok(Self { slots, rev, next_conn, socket_path: path.to_path_buf() })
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
            let shared = Arc::clone(&slots);
            let shared_rev = Arc::clone(&rev);
            std::thread::spawn(move || handle_conn(stream, shared, shared_rev, idx, conn));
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
    ) {
        let mut session = Session::new();
        let mut buf = [0u8; 16384];
        // 跨读残留（不足一条完整消息的尾巴），见 complete_prefix_len 的说明
        let mut pending: Vec<u8> = Vec::new();
        // 本连接收到、尚未被消息消费的 fd（FIFO）。fd 随 `SCM_RIGHTS` 到，
        // 由 `Session::handle_with_fds` 按 `h` 参数顺序取走；连接断开时
        // 队列里残余的 fd 必须关闭 —— `SCM_RIGHTS` 传过来的是独立描述符
        // 副本，不关会泄漏在合成器进程里。
        let mut fd_queue: Vec<i32> = Vec::new();
        loop {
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
                    let _ = stream.write_all(&encode_event(&session, &err));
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
                if stream.write_all(&encode_event(&session, ev)).is_err() {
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
    }
}

// W5：渲染主循环已接（2026-12-04，A2）。`runtime_dir`/`socket_path` 供启动侧取默认位置，
// 客户端通过环境变量 `XDG_RUNTIME_DIR` + `WAYLAND_DISPLAY=wayland-0` 找到这里。
#[cfg(target_os = "linux")]
pub use imp::{runtime_dir, socket_path, WaylandServer};
