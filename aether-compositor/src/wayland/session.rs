//! 一个客户端连接的会话状态与请求分发。
//!
//! **刻意与传输分离**：`Session::handle` 只吃字节、吐事件，不碰 socket ——
//! 所以能在开发机上用"手工构造的字节流"完整测试协议流程。socket 集成
//! （`$XDG_RUNTIME_DIR/wayland-0`）是真机阶段的事，只做字节搬运。
//!
//! 每个连接一个 `Session`：对象表是 per-connection 的（Wayland 的 id 只在
//! 一个连接内有意义），surface 状态也是。

use std::collections::HashMap;

use super::object::{ObjectTable, DISPLAY_ID, MAX_OBJECTS};
use super::protocol::*;
use super::shm::{close_fd, map_pool_fd, read_pixels, BufferInfo};
use super::wire::{self, Arg, Message};

/// pool 的数据来源。
///
/// Linux 真机：`create_pool` 收到的 fd 经 `mmap` 读出字节 → [`PoolData::Ready`]。
/// [`PoolData::Pending`] 只出现在：测试用占位 fd（-1）注入、或当前平台不支持
/// fd 传递。Pending 时协议流程照常走，commit 读不到像素（像素为 None，不报错）。
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PoolData {
    Ready(Vec<u8>),
    #[default]
    Pending,
}

/// surface 的状态。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SurfaceState {
    /// 被赋予的角色（`xdg_surface.get_toplevel` 之后）
    pub role: Option<Role>,
    pub has_buffer: bool,
    /// 最近一次 attach 的 buffer id（commit 时据此读像素）
    pub attached_buffer: Option<u32>,
    /// 对应的 `xdg_surface` 对象 id（发 configure 事件用）
    pub xdg_surface: Option<u32>,
    /// 最近一次 commit 读出的像素（RGBA8888）。pool 未 Ready 时为 None
    pub pixels: Option<Vec<u8>>,
}

/// 顶层窗口的角色数据。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Role {
    pub title: String,
    pub app_id: String,
    /// 拥有该角色的 `xdg_toplevel` 对象 id
    pub toplevel: Option<u32>,
    /// 客户端 `ack_configure` 过的 serial（未 ack 前 map 是协议错误）
    pub acked_serial: Option<u32>,
}

/// 协议错误 → `wl_display.error` 事件 / 断开连接。
#[derive(Clone, Debug, PartialEq)]
pub struct ProtocolError {
    pub object_id: u32,
    pub code: u32,
    pub message: String,
}

/// 一个 `zwp_text_input_v3` 对象的协议状态（2026-12-12）。
///
/// **请求与生效之间隔着一个 `commit`**：`set_surrounding_text` /
/// `set_content_type` / `set_cursor_rectangle` 只是"攒着"，客户端发
/// `commit` 之后才算数。这不是形式主义 —— 客户端会连着改三次再 commit 一次，
/// 服务端在 commit 之前就按中间态去算候选，界面会看到"拼音还没打完就换词"。
/// 所以每个设置都有 pending 与 applied 两份。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextInputState {
    /// 绑定的 `wl_seat` 对象 id
    pub seat: u32,
    /// 客户端是否 enable（enable 之前、disable 之后都不该收到任何事件）
    pub enabled: bool,
    // ---- 待提交的一批（commit 前的暂存）----
    pending_surrounding: Option<(String, u32, u32)>,
    pending_content_type: Option<(u32, u32)>,
    pending_cursor_rect: Option<[i32; 4]>,
    // ---- 已生效的一批 ----
    /// 光标前后的文本、以及光标在其中的字节偏移
    pub surrounding: Option<(String, u32, u32)>,
    /// `(hint, purpose)` —— purpose=8 是密码框
    pub content_type: Option<(u32, u32)>,
    /// 光标矩形（surface 本地坐标），用于把候选框摆到光标附近
    pub cursor_rect: Option<[i32; 4]>,
    /// 收到过多少次 commit（诊断用：客户端一直不 commit 说明它在等焦点）
    pub commits: u32,
}

impl TextInputState {
    /// 这个框是不是密码框 / 敏感输入。命中时**不要**把拼音串发给它 ——
    /// 拼字会把口令变成屏幕上的拼音与候选词（与设置页口令框同一条理由）。
    pub fn is_sensitive(&self) -> bool {
        match self.content_type {
            Some((hint, purpose)) => {
                hint & crate::wayland::protocol::ti_hint::SENSITIVE != 0
                    || purpose == crate::wayland::protocol::ti_purpose::PASSWORD
            }
            None => false,
        }
    }
}

/// 一个客户端连接。
///
/// `Clone` 是给 socket 层用的：连接线程持有自己的会话，每处理完一批消息
/// 就克隆一份同步给渲染主循环（spike 阶段的开销可接受）。
#[derive(Clone)]
pub struct Session {
    pub objects: ObjectTable,
    pub surfaces: HashMap<u32, SurfaceState>,
    /// pool id → 数据（Linux 下 fd 经 mmap 后填 `Ready`；占位/不支持时为 `Pending`）
    pub pools: HashMap<u32, PoolData>,
    /// buffer id → 参数（像素在 pool 里）
    pub buffers: HashMap<u32, BufferInfo>,
    /// global name → 接口名（`wl_registry.bind` 靠它校验）
    pub globals: HashMap<u32, &'static str>,
    next_serial: u32,
    /// 已 map（有 buffer + 有角色 + 已 ack）的 surface，按 map 顺序
    pub mapped: Vec<u32>,
    /// bind 过的 `wl_seat` 对象 id（一个连接通常只有一个）
    pub seat: Option<u32>,
    /// `get_pointer` 创建的 `wl_pointer` 对象 id —— 没有它就不产生任何指针事件
    pub pointer: Option<u32>,
    /// 指针当前所在的 surface（本连接内的对象 id）。
    ///
    /// **没有它就没法收敛事件**：`wl_pointer.motion` 的语义是"相对 enter 时的
    /// 那个 surface"，服务端必须记住是谁，否则客户端收到一个它不认识坐标系的运动。
    pub pointer_focus: Option<u32>,
    /// `get_keyboard` 创建的 `wl_keyboard` 对象 id
    pub keyboard: Option<u32>,
    /// 键盘焦点所在的 surface（点击窗口内容区时设，点别处清）
    pub keyboard_focus: Option<u32>,
    /// `wl_keyboard.modifiers` 的 depressed 位（xkb 的 modifier index 位图）
    mods_depressed: u32,
    /// 锁定位（CapsLock，xkb index 1）
    mods_locked: u32,
    /// 当前按下的键（evdev keycode）—— `enter` 要把它们一起发给客户端，
    /// 否则客户端不知道"进来的时候 Shift 是按住还是松开"
    pressed_keys: Vec<u32>,
    /// bind 过的 `zwp_text_input_manager_v3` 对象 id
    pub text_input_manager: Option<u32>,
    /// `get_text_input` 创建的对象：id → 协议状态（一般一个连接只有一个）
    pub text_inputs: HashMap<u32, TextInputState>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    /// 新连接：对象表里只有 `wl_display`。
    ///
    /// global name **跨客户端一致**（`global_names_are_stable_across_registries`
    /// 钉住这一点）—— name 是"服务端的全局对象编号"，不是"这次 advertise 的序号"。
    pub fn new() -> Self {
        let mut objects = ObjectTable::new();
        objects.insert(DISPLAY_ID, "wl_display", 1, 0);
        let mut globals = HashMap::new();
        for (i, (_, name, _)) in GLOBALS.iter().enumerate() {
            globals.insert((i + 1) as u32, *name);
        }
        Self {
            objects,
            surfaces: HashMap::new(),
            pools: HashMap::new(),
            buffers: HashMap::new(),
            globals,
            next_serial: 1,
            mapped: Vec::new(),
            seat: None,
            pointer: None,
            pointer_focus: None,
            keyboard: None,
            keyboard_focus: None,
            mods_depressed: 0,
            mods_locked: 0,
            pressed_keys: Vec::new(),
            text_input_manager: None,
            text_inputs: HashMap::new(),
        }
    }

    fn next_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial += 1;
        s
    }

    /// 处理一批字节（可能含多条消息），返回要发回客户端的事件。
    ///
    /// 不带随附 fd 的入口（测试 / 非 fd 路径）：fd 槽保留 `-1` 占位，pool 走
    /// `Pending`。真实 socket 通道用 [`Self::handle_with_fds`]。
    pub fn handle(&mut self, buf: &[u8]) -> Result<Vec<Message>, ProtocolError> {
        self.handle_inner(buf, &mut Vec::new(), false)
    }

    /// 处理一批字节，`fds` 是本批报文从 `SCM_RIGHTS` 收到的 fd 队列（FIFO）。
    ///
    /// 消息体里的 `h` 参数不占字节，解码时先填 `-1` 占位；这里按参数出现顺序
    /// 从队列取真实 fd 回填。严格模式下队列耗尽仍有 `h` 参数 → 协议错误
    /// （对端没按协议随附 fd）。
    pub fn handle_with_fds(
        &mut self,
        buf: &[u8],
        fds: &mut Vec<i32>,
    ) -> Result<Vec<Message>, ProtocolError> {
        self.handle_inner(buf, fds, true)
    }

    fn handle_inner(
        &mut self,
        buf: &[u8],
        fds: &mut Vec<i32>,
        strict_fds: bool,
    ) -> Result<Vec<Message>, ProtocolError> {
        let mut out = Vec::new();
        let mut rest = buf;
        while !rest.is_empty() {
            let (obj_id, opcode, _) = wire::peek_header(rest).map_err(|e| ProtocolError {
                object_id: obj_id_from(rest),
                code: 0,
                message: e.to_string(),
            })?;
            let iface_name =
                self.objects
                    .interface_of(obj_id)
                    .ok_or_else(|| ProtocolError {
                        object_id: obj_id,
                        code: 0,
                        message: format!("未知对象 id {obj_id}"),
                    })?;
            let Some(iface) = iface_by_name(iface_name) else {
                return Err(ProtocolError {
                    object_id: obj_id,
                    code: 0,
                    message: format!("服务端未实现接口 {iface_name}"),
                });
            };
            let Some(sig) = iface.signature_of(opcode) else {
                return Err(ProtocolError {
                    object_id: obj_id,
                    code: 1,
                    message: format!("{}.{} 非法 opcode {opcode}", iface.name, iface.name),
                });
            };
            let (mut msg, used) = wire::decode(rest, sig).map_err(|e| ProtocolError {
                object_id: obj_id,
                code: 0,
                message: e.to_string(),
            })?;
            Self::fill_fd_slots(&mut msg, fds, strict_fds)?;
            rest = &rest[used..];

            let mut events = self.handle_one(&msg)?;
            out.append(&mut events);
        }
        Ok(out)
    }

    /// 按参数顺序把队列里的真实 fd 回填到 `Arg::Fd` 占位槽。
    ///
    /// `strict_fds` 为真（真实 socket 通道）时，队列耗尽仍有 fd 槽 → 协议错误；
    /// 为假（测试占位入口）时保留 `-1`，pool 记 `Pending`。
    fn fill_fd_slots(
        msg: &mut Message,
        fds: &mut Vec<i32>,
        strict_fds: bool,
    ) -> Result<(), ProtocolError> {
        for arg in &mut msg.args {
            if let Arg::Fd(_) = arg {
                match fds.first().copied() {
                    Some(fd) => {
                        fds.remove(0);
                        *arg = Arg::Fd(fd);
                    }
                    None if strict_fds => {
                        return Err(ProtocolError {
                            object_id: msg.object_id,
                            code: 0,
                            message: "消息携带 fd 参数，但 SCM_RIGHTS 未随附文件描述符".into(),
                        });
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    fn handle_one(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        let Some(iface_name) = self.objects.interface_of(msg.object_id) else {
            return Err(ProtocolError {
                object_id: msg.object_id,
                code: 0,
                message: "未知对象".into(),
            });
        };
        match iface_name {
            "wl_display" => self.handle_display(msg),
            "wl_registry" => self.handle_registry(msg),
            "wl_compositor" => self.handle_compositor(msg),
            "wl_surface" => self.handle_surface(msg),
            "wl_shm" => self.handle_shm(msg),
            "wl_shm_pool" => self.handle_shm_pool(msg),
            "xdg_wm_base" => self.handle_xdg_wm_base(msg),
            "xdg_surface" => self.handle_xdg_surface(msg),
            "xdg_toplevel" => self.handle_xdg_toplevel(msg),
            "wl_buffer" => self.handle_buffer(msg),
            "wl_seat" => self.handle_seat(msg),
            "wl_pointer" => self.handle_pointer(msg),
            "zwp_text_input_manager_v3" => self.handle_text_input_manager(msg),
            "zwp_text_input_v3" => self.handle_text_input(msg),
            // wl_callback / wl_region：无需要响应的请求
            _ => Ok(vec![]),
        }
    }

    /// 插入一个对象并**检查上限**（超过 [`MAX_OBJECTS`] 回协议错误）。
    ///
    /// 2026-11-21：`ObjectTable::insert` 本来就会在超限时返回 `false`，但此前
    /// 所有调用点都忽略了它 —— 对象表拒绝插入、`surfaces`/`pools`/`buffers`
    /// 这些辅助表却照样插入。结果是"内存上限只挡住一半"，且客户端与服务端
    /// 的对象状态分叉（后续请求全报"未知对象"）。
    fn insert_object(
        &mut self,
        id: u32,
        interface: &'static str,
        version: u32,
    ) -> Result<(), ProtocolError> {
        if self.objects.insert(id, interface, version, 0) {
            Ok(())
        } else {
            Err(ProtocolError {
                object_id: id,
                code: 0,
                message: format!("对象数超过上限（{MAX_OBJECTS}）"),
            })
        }
    }

    fn handle_display(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                // sync(new_id) → 对该 callback 发 done，然后声明它可回收
                let cb = arg_newid(msg, 0)?;
                self.insert_object(cb, "wl_callback", 1)?;
                let serial = self.next_serial();
                Ok(vec![
                    event(cb, 0, vec![Arg::Uint(serial)]),
                    event(DISPLAY_ID, 1, vec![Arg::Uint(cb)]),
                ])
            }
            1 => {
                // get_registry(new_id) → 逐个 advertise 全局
                let reg = arg_newid(msg, 0)?;
                self.insert_object(reg, "wl_registry", 1)?;
                let mut out = Vec::new();
                for (iface, _, ver) in GLOBALS {
                    out.push(event(
                        reg,
                        0,
                        vec![
                            Arg::Uint(self.global_name_of(iface.name)),
                            Arg::Str(iface.name.into()),
                            Arg::Uint(*ver),
                        ],
                    ));
                }
                Ok(out)
            }
            _ => Err(bad_opcode(msg, "wl_display")),
        }
    }

    fn handle_registry(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        debug_assert!(msg.opcode == 0, "wl_registry 只有 bind");
        let name = arg_uint(msg, 0)?;
        let iface_str = arg_str(msg, 1)?;
        let ver = arg_uint(msg, 2)?;
        let new_id = arg_newid(msg, 3)?;

        let iface = iface_by_name(&iface_str).ok_or_else(|| ProtocolError {
            object_id: msg.object_id,
            code: 0,
            message: format!("bind 了未实现的全局 {iface_str}"),
        })?;
        if self.globals.get(&name).copied() != Some(iface.name) {
            return Err(ProtocolError {
                object_id: msg.object_id,
                code: 0,
                message: format!("global name {name} 与接口 {iface_str} 不匹配"),
            });
        }
        // 客户端要求的版本不能超过我们 advertise 的版本 —— 夹到交集，
        // 否则客户端会按它自己以为的版本发请求，服务端解析不了
        let ver = ver.min(iface.version);
        self.insert_object(new_id, iface.name, ver)?;
        let mut out = Vec::new();
        if iface.name == "wl_shm" {
            // 协议要求：bind wl_shm 后服务端逐个发 format 事件，客户端据此
            // 决定支持哪些像素格式。spike 只支持 8888 系列（ARGB8888=0,
            // XRGB8888=1，常量见 `shm::format`）。
            out.push(event(new_id, 0, vec![Arg::Uint(super::shm::format::ARGB8888)]));
            out.push(event(new_id, 0, vec![Arg::Uint(super::shm::format::XRGB8888)]));
        }
        if iface.name == "wl_seat" {
            // bind 之后必须立刻告诉客户端"这张椅子有什么"：不发 capabilities
            // 客户端会一直等（它不知道要不要 get_pointer）。
            //
            // 2026-12-05 起 KEYBOARD 也报了：键盘事件已经能发；keymap 走
            // format=0（no_keymap）—— 客户端用自己的 xkb 数据编译键位表。
            // 这不是"标准做法"（标准是服务端用 memfd 发 xkb 文本），
            // 但它是协议内的合法值，且不需要 fd 通道。代价写在 README 里。
            self.seat = Some(new_id);
            out.push(event(
                new_id,
                0,
                vec![Arg::Uint(seat_cap::POINTER | seat_cap::KEYBOARD)],
            ));
            // name 是 v2 起才有的字段；客户端按 v1 bind 时发它会被当成未知事件
            if ver >= 2 {
                out.push(event(new_id, 1, vec![Arg::Str("seat0".into())]));
            }
        }
        Ok(out)
    }

    fn handle_compositor(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                let id = arg_newid(msg, 0)?;
                self.insert_object(id, "wl_surface", 4)?;
                self.surfaces.insert(id, SurfaceState::default());
                Ok(vec![])
            }
            1 => {
                let id = arg_newid(msg, 0)?;
                self.insert_object(id, "wl_region", 1)?;
                Ok(vec![])
            }
            _ => Err(bad_opcode(msg, "wl_compositor")),
        }
    }

    fn handle_surface(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        let surface = msg.object_id;
        match msg.opcode {
            // destroy：对象、surface 状态与 mapped 一起清。
            //
            // 2026-11-21：此前它落在"无操作"分支里 —— 反复开关窗口时
            // `surfaces`/`mapped` 只增不减，已销毁的 surface 还会继续上屏，
            // 客户端复用 id 时还会命中旧状态。
            0 => {
                self.drop_surface(surface);
                Ok(vec![])
            }
            2 | 7 | 8 | 9 => Ok(vec![]),
            1 => {
                // attach：buffer 为 0 表示"解除"，非 0 记下 id（commit 读像素用）
                let buf = match msg.args.first() {
                    Some(Arg::Object(b)) => *b,
                    _ => 0,
                };
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.has_buffer = buf != 0;
                    s.attached_buffer = if buf != 0 { Some(buf) } else { None };
                }
                Ok(vec![])
            }
            3 => {
                // frame(new_id)：spike 阶段立即回 done（真实实现要等 vblank）
                let cb = arg_newid(msg, 0)?;
                self.insert_object(cb, "wl_callback", 1)?;
                Ok(vec![event(cb, 0, vec![Arg::Uint(self.next_serial())])])
            }
            6 => self.commit(surface),
            _ => Err(bad_opcode(msg, "wl_surface")),
        }
    }

    /// commit 是 surface 生命周期的关键节点。
    ///
    /// Wayland 是**显式状态机**：attach 只是暂存，commit 才生效。map 的条件是
    /// 「有 buffer + 有角色 + 角色的 configure 已被 ack」—— 少一个都不能上屏，
    /// 否则客户端还没准备好就被合成器当成"已可见"。
    fn commit(&mut self, surface: u32) -> Result<Vec<Message>, ProtocolError> {
        let Some(st) = self.surfaces.get(&surface).cloned() else {
            return Err(ProtocolError {
                object_id: surface,
                code: 0,
                message: "commit 了不存在的 surface".into(),
            });
        };
        if !st.has_buffer {
            // 没内容就不 map（unmap 的情形），不是错误
            self.mapped.retain(|m| *m != surface);
            return Ok(vec![]);
        }
        // 读像素：buffer → pool → 格式转换。
        //
        // pool 未 Ready（占位注入 / 平台不支持 fd 传递 / 客户端还没写完）或读
        // 失败都**不阻断协议流程** —— 像素为 None 只表示"这次 commit 没有可
        // 显示的内容"。把读像素失败当成协议错误会误伤合法的时序（客户端先
        // commit 后写像素是常见模式，帧回调之后才画）。
        let pixels = st
            .attached_buffer
            .and_then(|bid| self.buffers.get(&bid).cloned())
            .and_then(|info| match self.pools.get(&info.pool_id) {
                Some(PoolData::Ready(data)) => read_pixels(data, &info).ok(),
                _ => None,
            });
        if let Some(s) = self.surfaces.get_mut(&surface) {
            s.pixels = pixels;
        }
        let Some(role) = &st.role else {
            return Ok(vec![]); // 没角色的 surface（光标之类）map 与否 spike 不关心
        };
        if role.acked_serial.is_none() {
            return Err(ProtocolError {
                object_id: surface,
                code: 0,
                message: "xdg_surface 未 ack configure 就 commit（协议要求先等配置）".into(),
            });
        }
        if !self.mapped.contains(&surface) {
            self.mapped.push(surface);
        }
        let mut out = Vec::new();
        let serial = self.next_serial();
        if let Some(xdg) = st.xdg_surface {
            out.push(event(xdg, 0, vec![Arg::Uint(serial)]));
        }
        if let Some(tl) = role.toplevel {
            // toplevel.configure(0, 0, [])：0 表示"由客户端决定尺寸"，
            // 这是合成器对新窗口的礼貌做法
            out.push(event(
                tl,
                0,
                vec![Arg::Int(0), Arg::Int(0), Arg::Array(vec![])],
            ));
        }
        Ok(out)
    }

    fn handle_shm(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        debug_assert!(msg.opcode == 0);
        let id = arg_newid(msg, 0)?;
        // fd 在签名 "nhi" 里占**索引 1**（wire 解码时保留槽位、值来自 SCM_RIGHTS），
        // 所以 size 在索引 2 —— 按索引 1 取会拿到 Fd
        let fd = arg_fd(msg, 1)?;
        let size = arg_int(msg, 2)?;
        if size < 0 {
            close_fd(fd);
            return Err(ProtocolError {
                object_id: msg.object_id,
                code: 0,
                message: format!("create_pool 的 size 为负（{size}）"),
            });
        }
        self.insert_object(id, "wl_shm_pool", 1)
            .inspect_err(|_| close_fd(fd))?;
        if fd < 0 {
            // 没有真实 fd：测试占位注入，或平台不支持 fd 传递。pool 先记 Pending，
            // 协议流程照常走（commit 时像素为 None，不阻断）。
            self.pools.insert(id, PoolData::Pending);
            return Ok(vec![]);
        }
        match map_pool_fd(fd, size as usize) {
            Ok(data) => {
                self.pools.insert(id, PoolData::Ready(data));
                Ok(vec![])
            }
            Err(e) => Err(ProtocolError {
                object_id: msg.object_id,
                code: 0,
                message: format!("create_pool 映射 fd 失败：{e}"),
            }),
        }
    }

    /// 给 pool 直接挂字节数据。
    ///
    /// 真机路径是 `create_pool` 收到 fd 后由 `shm::map_pool_fd` 填 `Ready`；
    /// 本方法只用于测试注入，或上层绕过 fd 通道直接喂数据。
    pub fn attach_pool_data(&mut self, pool_id: u32, data: Vec<u8>) {
        self.pools.insert(pool_id, PoolData::Ready(data));
    }

    fn handle_shm_pool(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                let id = arg_newid(msg, 0)?;
                let offset = arg_int(msg, 1)?;
                let width = arg_int(msg, 2)?;
                let height = arg_int(msg, 3)?;
                let stride = arg_int(msg, 4)?;
                let format = arg_uint(msg, 5)?;
                // offset 是**缓冲区内的偏移**，负数没有意义。
                // 此前直接 `as usize` 会把它变成巨大值，配合 shm 侧的
                // 边界计算可以绕过检查（见 shm.rs 的 checked 重写）。
                if offset < 0 {
                    return Err(ProtocolError {
                        object_id: msg.object_id,
                        code: 0,
                        message: format!("create_buffer 的 offset 为负（{offset}）"),
                    });
                }
                self.insert_object(id, "wl_buffer", 1)?;
                self.buffers.insert(
                    id,
                    BufferInfo {
                        pool_id: msg.object_id,
                        offset: offset as usize,
                        width,
                        height,
                        stride,
                        format,
                    },
                );
                Ok(vec![])
            }
            1 => {
                // destroy：**pool 数据与它名下的 buffer 一起清**。
                //
                // 2026-11-21：此前是 `self.buffers.remove(&msg.object_id)` ——
                // 拿 pool id 去删 buffers，删错了表（pool 数据永久驻留）。
                self.drop_pool(msg.object_id);
                Ok(vec![])
            }
            2 => Ok(vec![]), // resize：尚未实现（需要重新 mmap / 调整 pool 长度），当前忽略
            _ => Err(bad_opcode(msg, "wl_shm_pool")),
        }
    }

    /// `wl_buffer.destroy`：删对象与参数，并断开所有 surface 对它的引用。
    ///
    /// 2026-11-21：此前 `wl_buffer` 落在 `handle_one` 的"无操作"分支里，
    /// `buffers` 永不删除。
    fn handle_buffer(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                self.drop_buffer(msg.object_id);
                Ok(vec![])
            }
            _ => Err(bad_opcode(msg, "wl_buffer")),
        }
    }

    /// `wl_seat` 的请求（2026-12-04）。
    ///
    /// `get_pointer` 是唯一真正提供能力的：返回的 `wl_pointer` 对象本身不发事件，
    /// 事件由合成器在指针位置变化时通过 [`Self::pointer_enter`] 等方法生成。
    ///
    /// `get_keyboard` 也**创建对象但不发事件**：capabilities 里没报 KEYBOARD，
    /// 守规矩的客户端不会调它；万一调了，给一个死对象比断连接好 ——
    /// 至少窗口还活着，只是打字没反应。
    fn handle_seat(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                let id = arg_newid(msg, 0)?;
                self.insert_object(id, "wl_pointer", 4)?;
                self.pointer = Some(id);
                Ok(vec![])
            }
            1 => {
                let id = arg_newid(msg, 0)?;
                self.insert_object(id, "wl_keyboard", 4)?;
                self.keyboard = Some(id);
                // **必须先发 keymap**，客户端收到它之前不会接受任何 key 事件。
                //
                // 2026-12-11 起走 `format=1`（XKB_V1）+ 真键位表：文本在本进程
                // 内嵌（`wayland::keymap::KEYMAP_US`），发送时写进 memfd、经
                // `SCM_RIGHTS` 随这条消息送出（server 侧 `send_event` 负责）。
                // 这里放 `Arg::Fd(-1)` 只是**占位**，让参数序列与签名 "uhu" 对齐。
                //
                // 为什么不再用 `format=0`：那等于要求客户端自带 xkb 数据，
                // 而我们自己的系统里没有 —— 客户端只能把键码原样吐回来。
                Ok(vec![event(
                    id,
                    0,
                    vec![
                        Arg::Uint(1),
                        Arg::Fd(-1),
                        Arg::Uint(crate::wayland::keymap::KEYMAP_US.len() as u32),
                    ],
                )])
            }
            2 => Err(ProtocolError {
                object_id: msg.object_id,
                code: 0,
                message: "本合成器没有触摸设备（capabilities 未声明 TOUCH）".into(),
            }),
            _ => Err(bad_opcode(msg, "wl_seat")),
        }
    }

    /// `wl_pointer` 只有一个请求：`set_cursor`。
    ///
    /// 我们**忽略**它：光标是合成器自己画的（桌面光标要支持缩放、主题、隐藏）。
    /// 但必须接受这个请求 —— 客户端每次 enter 后都会调一次，回错误就等于
    /// "指针一进入窗口连接就断"。
    fn handle_pointer(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                // 参数是 (serial, surface, hotspot_x, hotspot_y)。
                // surface 为 0 表示"客户端不想管光标"，两种都不需要动作。
                Ok(vec![])
            }
            _ => Err(bad_opcode(msg, "wl_pointer")),
        }
    }

    // ---- 指针事件生成（合成器 → 客户端）----
    //
    // 四个方法都是"没有 `wl_pointer` 对象就静默返回空" —— 客户端没要指针
    // 就没有事件通道，这不是错误（很多客户端只画不交互）。

    /// 指针进入 `surface`。`x`/`y` 是 surface 本地坐标。
    pub fn pointer_enter(&mut self, surface: u32, x: f32, y: f32) -> Vec<Message> {
        let Some(ptr) = self.pointer else { return Vec::new() };
        if !self.surfaces.contains_key(&surface) {
            return Vec::new();
        }
        self.pointer_focus = Some(surface);
        let serial = self.next_serial();
        vec![event(
            ptr,
            0,
            vec![
                Arg::Uint(serial),
                Arg::Object(surface),
                Arg::Fixed(x),
                Arg::Fixed(y),
            ],
        )]
    }

    /// 指针离开当前 surface。参数必须是 enter 时的那个 surface ——
    /// 传 None 时用记下来的那个，避免调用方算错。
    pub fn pointer_leave(&mut self, surface: Option<u32>) -> Vec<Message> {
        let Some(ptr) = self.pointer else { return Vec::new() };
        let target = surface.or(self.pointer_focus);
        let Some(target) = target else { return Vec::new() };
        if self.pointer_focus != Some(target) {
            return Vec::new();
        }
        self.pointer_focus = None;
        let serial = self.next_serial();
        vec![event(ptr, 1, vec![Arg::Uint(serial), Arg::Object(target)])]
    }

    /// 指针在当前 surface 内移动（本地坐标）。没有 focus 时不发 ——
    /// 协议规定 motion 只能跟在 enter 之后。
    pub fn pointer_motion(&mut self, x: f32, y: f32) -> Vec<Message> {
        let Some(ptr) = self.pointer else { return Vec::new() };
        if self.pointer_focus.is_none() {
            return Vec::new();
        }
        vec![event(ptr, 2, vec![Arg::Fixed(x), Arg::Fixed(y)])]
    }

    /// 按键。`button` 用 Linux input 的 `BTN_LEFT/MIDDLE/RIGHT`；
    /// `time_ms` 是毫秒时间戳（协议要求，客户端靠它做双击判定）。
    ///
    /// **不要拿 serial 冒充时间**：单调 +1 的"时间"会让每次点击都落在双击窗口内。
    pub fn pointer_button(&mut self, button: u32, pressed: bool, time_ms: u32) -> Vec<Message> {
        let Some(ptr) = self.pointer else { return Vec::new() };
        if self.pointer_focus.is_none() {
            return Vec::new();
        }
        let serial = self.next_serial();
        let state = if pressed { 1 } else { 0 };
        vec![event(
            ptr,
            3,
            vec![
                Arg::Uint(serial),
                Arg::Uint(time_ms),
                Arg::Uint(button),
                Arg::Uint(state),
            ],
        )]
    }

    /// 滚轮。`axis` 0 = 垂直，`value` 用 10 的整数倍表示"一格"
    /// （协议约定：一步 = 10，正值 = 向下/向右）。
    pub fn pointer_axis(&mut self, axis: u32, value: f32, time_ms: u32) -> Vec<Message> {
        let Some(ptr) = self.pointer else { return Vec::new() };
        if self.pointer_focus.is_none() {
            return Vec::new();
        }
        vec![event(
            ptr,
            4,
            vec![Arg::Uint(time_ms), Arg::Uint(axis), Arg::Fixed(value)],
        )]
    }

    // ---- 输入法（zwp_text_input_v3，2026-12-12）----
    //
    // 分工：**协议只是通道**。客户端告诉我们"光标周围有什么、是不是密码框"，
    // 我们告诉客户端"拼音串长这样、这几个字上屏、删几个字符"。拼音转汉字
    // 仍由内置引擎（`ime.rs`）做 —— 没有外部输入法进程这一层。

    fn handle_text_input_manager(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                if self.text_input_manager == Some(msg.object_id) {
                    self.text_input_manager = None;
                }
                Ok(vec![])
            }
            1 => {
                let id = arg_newid(msg, 0)?;
                let seat = arg_object(msg, 1)?;
                // 只认自己 advertise 出去的那张椅子。放行一个不存在的 seat id
                // 等于让客户端拿到一个永远不会有焦点事件的输入法对象。
                if self.seat != Some(seat) {
                    return Err(ProtocolError {
                        object_id: msg.object_id,
                        code: 0,
                        message: format!("get_text_input 的 seat {seat} 不是已 bind 的 wl_seat"),
                    });
                }
                self.insert_object(id, "zwp_text_input_v3", 1)?;
                self.text_inputs.insert(
                    id,
                    TextInputState {
                        seat,
                        ..Default::default()
                    },
                );
                self.text_input_manager = Some(msg.object_id);
                Ok(vec![])
            }
            _ => Err(bad_opcode(msg, "zwp_text_input_manager_v3")),
        }
    }

    fn text_input_mut(&mut self, id: u32, what: &str) -> Result<&mut TextInputState, ProtocolError> {
        self.text_inputs.get_mut(&id).ok_or_else(|| ProtocolError {
            object_id: id,
            code: 0,
            message: format!("{what} 打在一个不存在的 text_input 上"),
        })
    }

    fn handle_text_input(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        let id = msg.object_id;
        match msg.opcode {
            0 => {
                self.text_inputs.remove(&id);
                Ok(vec![])
            }
            // enable：客户端说"我要输入了"。焦点**已经**在这块 surface 上时，
            // 协议要求补一次 enter —— 否则客户端永远等不到 enter，界面上的
            // 光标不会变成输入态（这是最常见的"接了但打不出字"）。
            1 => {
                let already = self.text_input_mut(id, "enable")?.enabled;
                if already {
                    return Ok(vec![]);
                }
                self.text_input_mut(id, "enable")?.enabled = true;
                Ok(self.ti_notify_enter(id))
            }
            2 => {
                let was = self.text_input_mut(id, "disable")?.enabled;
                self.text_input_mut(id, "disable")?.enabled = false;
                if !was {
                    return Ok(vec![]);
                }
                let target = self.keyboard_focus;
                Ok(self.ti_notify_leave(id, target))
            }
            3 => {
                let text = arg_str(msg, 0)?;
                let mut begin = arg_uint(msg, 1)?;
                let mut end = arg_uint(msg, 2)?;
                // 游标是**字节**偏移。越界就夹回来：客户端算错一次，
                // 之后按它切片会 panic（字符串边界还会炸在 char 中间）。
                begin = begin.min(text.len() as u32);
                end = end.min(text.len() as u32);
                let st = self.text_input_mut(id, "set_surrounding_text")?;
                st.pending_surrounding = Some((text, begin, end));
                Ok(vec![])
            }
            // set_text_change_cause：客户端解释"为什么变了"（打字/删字/换行）。
            // 我们不做输入法学习，收到即丢 —— 但必须**接住 opcode**，否则会
            // 被当成非法请求断开连接。
            4 => {
                self.text_input_mut(id, "set_text_change_cause")?;
                Ok(vec![])
            }
            5 => {
                let hint = arg_uint(msg, 0)?;
                let purpose = arg_uint(msg, 1)?;
                let st = self.text_input_mut(id, "set_content_type")?;
                st.pending_content_type = Some((hint, purpose));
                Ok(vec![])
            }
            6 => {
                let x = arg_int(msg, 0)?;
                let y = arg_int(msg, 1)?;
                let w = arg_int(msg, 2)?.max(0);
                let h = arg_int(msg, 3)?.max(0);
                let st = self.text_input_mut(id, "set_cursor_rectangle")?;
                st.pending_cursor_rect = Some([x, y, w, h]);
                Ok(vec![])
            }
            7 => {
                let st = self.text_input_mut(id, "commit")?;
                if let Some(v) = st.pending_surrounding.take() {
                    st.surrounding = Some(v);
                }
                if let Some(v) = st.pending_content_type.take() {
                    st.content_type = Some(v);
                }
                if let Some(v) = st.pending_cursor_rect.take() {
                    st.cursor_rect = Some(v);
                }
                st.commits += 1;
                Ok(vec![])
            }
            _ => Err(bad_opcode(msg, "zwp_text_input_v3")),
        }
    }

    /// 有没有一个"正在等输入"的 text_input（桌面据此决定要不要把字母交给输入法）。
    pub fn text_input_enabled(&self) -> bool {
        self.ti_target().is_some()
    }

    /// 焦点 surface 上那个 enabled 的 text_input。多个时取 id 最小的 ——
    /// `HashMap` 的遍历顺序随机，取"随便一个"会让同一帧的两次事件发到
    /// 不同对象上（客户端看到拼音串闪一下又空）。
    fn ti_target(&self) -> Option<u32> {
        self.keyboard_focus?;
        self.text_inputs
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(id, _)| *id)
            .min()
    }

    /// enable 之后补 enter（焦点已在时）。
    fn ti_notify_enter(&mut self, id: u32) -> Vec<Message> {
        let Some(surface) = self.keyboard_focus else {
            return vec![];
        };
        let serial = self.next_serial();
        vec![
            event(id, 0, vec![Arg::Object(surface)]),
            event(id, 5, vec![Arg::Uint(serial)]),
        ]
    }

    /// 收回焦点 / disable 时发 leave。`surface` 由调用方给 —— 焦点此时
    /// 已经清掉了，`self.keyboard_focus` 里查不到"离开的是谁"。
    fn ti_notify_leave(&mut self, id: u32, surface: Option<u32>) -> Vec<Message> {
        let Some(surface) = surface else {
            return vec![];
        };
        let serial = self.next_serial();
        vec![
            event(id, 1, vec![Arg::Object(surface)]),
            event(id, 5, vec![Arg::Uint(serial)]),
        ]
    }

    /// 拼音串（未上屏的拼字）。`cursor` 是拼字里的光标字节位置。
    ///
    /// 敏感输入（密码框）**不发** —— 拼字会把口令变成屏幕上的拼音与候选词。
    pub fn text_input_preedit(&mut self, text: &str, cursor: u32) -> Vec<Message> {
        let Some(id) = self.ti_target() else {
            return vec![];
        };
        if self.text_inputs.get(&id).is_some_and(|s| s.is_sensitive()) {
            return vec![];
        }
        let n = text.len() as u32;
        let cursor = cursor.min(n);
        let serial = self.next_serial();
        vec![
            event(
                id,
                2,
                vec![Arg::Str(text.to_string()), Arg::Uint(cursor), Arg::Uint(cursor)],
            ),
            event(id, 5, vec![Arg::Uint(serial)]),
        ]
    }

    /// 上屏：先清 preedit 再 commit_string，最后 done —— **一次 done 收一整批**。
    /// 分成两次 done 的话，客户端会把"清拼音"和"插字"当成两个独立操作，
    /// 中间那一帧能看到光标跳一下。
    pub fn text_input_commit(&mut self, text: &str) -> Vec<Message> {
        let Some(id) = self.ti_target() else {
            return vec![];
        };
        if text.is_empty() {
            return vec![];
        }
        let serial = self.next_serial();
        vec![
            event(id, 2, vec![Arg::Str(String::new()), Arg::Uint(0), Arg::Uint(0)]),
            event(id, 3, vec![Arg::Str(text.to_string())]),
            event(id, 5, vec![Arg::Uint(serial)]),
        ]
    }

    /// 让客户端自己删掉光标前后各若干字符（退格交给输入法处理时用）。
    pub fn text_input_delete(&mut self, before: u32, after: u32) -> Vec<Message> {
        let Some(id) = self.ti_target() else {
            return vec![];
        };
        if before == 0 && after == 0 {
            return vec![];
        }
        let serial = self.next_serial();
        vec![
            event(id, 4, vec![Arg::Uint(before), Arg::Uint(after)]),
            event(id, 5, vec![Arg::Uint(serial)]),
        ]
    }


    // ---- 键盘事件生成（2026-12-05）----
    //
    // 与指针一样：没有 `wl_keyboard` 对象就静默返回空。多一条约束 ——
    // **客户端在收到 `keymap` 之前不会接受任何 key 事件**，所以 keymap 是在
    // `get_keyboard` 那一刻就发出去的（见 `handle_seat`）。

    /// 把键盘焦点移交给 `surface`（桌面点击窗口内容区时调用）。
    ///
    /// 2026-12-12：输入法的 `enter` **也挂在这里**。协议规定 text_input 的
    /// enter/leave 跟随键盘焦点；两处各发一次必然出现"焦点在 B、输入法
    /// 以为在 A"。所以只留这一个入口，谁也别在别处发 enter。
    pub fn keyboard_enter(&mut self, surface: u32) -> Vec<Message> {
        if !self.surfaces.contains_key(&surface) || self.keyboard_focus == Some(surface) {
            return Vec::new();
        }
        let mut out = self.keyboard_leave();
        self.keyboard_focus = Some(surface);
        if let Some(kb) = self.keyboard {
            let serial = self.next_serial();
            // `keys` 是"进入时还按着的键"：不带它，客户端不知道 Shift 现在是按住的
            let mut keys = Vec::with_capacity(self.pressed_keys.len() * 4);
            for k in &self.pressed_keys {
                keys.extend_from_slice(&(*k + 8).to_le_bytes());
            }
            out.push(event(
                kb,
                1,
                vec![Arg::Uint(serial), Arg::Object(surface), Arg::Array(keys)],
            ));
        }
        let ids: Vec<u32> = self
            .text_inputs
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            out.extend(self.ti_notify_enter(id));
        }
        out
    }

    /// 收回键盘焦点（点到非 Wayland 区域、或窗口销毁时）。
    pub fn keyboard_leave(&mut self) -> Vec<Message> {
        let Some(target) = self.keyboard_focus else {
            return Vec::new();
        };
        self.keyboard_focus = None;
        let mut out = Vec::new();
        if let Some(kb) = self.keyboard {
            let serial = self.next_serial();
            out.push(event(kb, 2, vec![Arg::Uint(serial), Arg::Object(target)]));
        }
        let ids: Vec<u32> = self
            .text_inputs
            .iter()
            .filter(|(_, s)| s.enabled)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            out.extend(self.ti_notify_leave(id, Some(target)));
        }
        out
    }

    /// 一个按键。`code` 是 evdev 原值，发出去时 **+8**（Wayland 的 keycode
    /// 就是这个偏移，xkb 的 keycode 也一致）。
    ///
    /// 修饰键状态变化时先发 `modifiers` 再发 `key`：顺序反了客户端会用旧的
    /// 修饰状态去解释这一次按键（Ctrl+C 变成一个裸 'c'）。
    pub fn keyboard_key(&mut self, code: u16, pressed: bool, time_ms: u32) -> Vec<Message> {
        let Some(kb) = self.keyboard else { return Vec::new() };
        if self.keyboard_focus.is_none() {
            return Vec::new();
        }
        let code32 = code as u32;
        let bit = mods_bit(code);
        let before = self.mods_depressed;
        let locked_before = self.mods_locked;
        // CapsLock 是**锁存**，不是按住：按一次翻转一位
        if code == KEY_CAPSLOCK && pressed {
            self.mods_locked ^= 1 << 1;
        }
        if pressed {
            if !self.pressed_keys.contains(&code32) {
                self.pressed_keys.push(code32);
            }
            self.mods_depressed |= bit;
        } else {
            self.pressed_keys.retain(|k| *k != code32);
            self.mods_depressed &= !bit;
        }

        let mut out = Vec::new();
        if self.mods_depressed != before || self.mods_locked != locked_before {
            let serial = self.next_serial();
            out.push(event(
                kb,
                4,
                vec![
                    Arg::Uint(serial),
                    Arg::Uint(self.mods_depressed),
                    Arg::Uint(0), // latched
                    Arg::Uint(self.mods_locked),
                    Arg::Uint(0), // group
                ],
            ));
        }
        let serial = self.next_serial();
        out.push(event(
            kb,
            3,
            vec![
                Arg::Uint(serial),
                Arg::Uint(time_ms),
                Arg::Uint(code32 + 8),
                Arg::Uint(if pressed { 1 } else { 0 }),
            ],
        ));
        out
    }

    fn handle_xdg_wm_base(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            2 => {
                let id = arg_newid(msg, 0)?;
                let surface = arg_object(msg, 1)?;
                if !self.surfaces.contains_key(&surface) {
                    return Err(ProtocolError {
                        object_id: msg.object_id,
                        code: 0,
                        message: "get_xdg_surface 的参数不是 wl_surface".into(),
                    });
                }
                self.insert_object(id, "xdg_surface", 1)?;
                if let Some(s) = self.surfaces.get_mut(&surface) {
                    s.xdg_surface = Some(id);
                }
                Ok(vec![])
            }
            0 => {
                self.objects.remove(msg.object_id);
                Ok(vec![])
            }
            1 => Ok(vec![]),
            _ => Err(bad_opcode(msg, "xdg_wm_base")),
        }
    }

    fn handle_xdg_surface(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                // destroy：解除 xdg 关联（wl_surface 本身仍然存在，协议如此）。
                // 2026-11-21：此前它与 2/3 一起落在"无操作"分支，role 与 mapped
                // 都不清理 —— 已销毁的窗口会留在 `mapped` 里继续上屏。
                self.objects.remove(msg.object_id);
                let mut orphaned = Vec::new();
                for (sid, st) in self.surfaces.iter_mut() {
                    if st.xdg_surface == Some(msg.object_id) {
                        st.xdg_surface = None;
                        st.role = None;
                        orphaned.push(*sid);
                    }
                }
                self.mapped.retain(|m| !orphaned.contains(m));
                Ok(vec![])
            }
            1 => {
                let id = arg_newid(msg, 0)?;
                self.insert_object(id, "xdg_toplevel", 1)?;
                // 找到拥有这个 xdg_surface 的 wl_surface，给它赋予角色
                for st in self.surfaces.values_mut() {
                    if st.xdg_surface == Some(msg.object_id) {
                        st.role = Some(Role {
                            toplevel: Some(id),
                            ..Role::default()
                        });
                        break;
                    }
                }
                Ok(vec![])
            }
            4 => {
                // ack_configure(serial)
                let serial = arg_uint(msg, 0)?;
                for st in self.surfaces.values_mut() {
                    if st.xdg_surface == Some(msg.object_id) {
                        if let Some(role) = &mut st.role {
                            role.acked_serial = Some(serial);
                        }
                        break;
                    }
                }
                Ok(vec![])
            }
            2 | 3 => Ok(vec![]),
            _ => Err(bad_opcode(msg, "xdg_surface")),
        }
    }

    fn handle_xdg_toplevel(&mut self, msg: &Message) -> Result<Vec<Message>, ProtocolError> {
        match msg.opcode {
            0 => {
                // destroy：清角色与 mapped 记录
                self.objects.remove(msg.object_id);
                let mut orphaned = Vec::new();
                for (sid, st) in self.surfaces.iter_mut() {
                    let mine = st.role.as_ref().and_then(|r| r.toplevel) == Some(msg.object_id);
                    if mine {
                        st.role = None;
                        orphaned.push(*sid);
                    }
                }
                self.mapped.retain(|m| !orphaned.contains(m));
                Ok(vec![])
            }
            // set_title：**只改这个 toplevel 所属的 surface**。
            //
            // 2026-11-21：此前遍历所有 surface 的 role 无差别赋值 —— 多窗口时
            // 改一个窗口标题会把所有窗口标题一起改掉（app_id 同理）。
            2 => {
                let title = arg_str(msg, 0)?;
                for st in self.surfaces.values_mut() {
                    if let Some(role) = &mut st.role {
                        if role.toplevel == Some(msg.object_id) {
                            role.title = title.clone();
                            break;
                        }
                    }
                }
                Ok(vec![])
            }
            3 => {
                let app_id = arg_str(msg, 0)?;
                for st in self.surfaces.values_mut() {
                    if let Some(role) = &mut st.role {
                        if role.toplevel == Some(msg.object_id) {
                            role.app_id = app_id.clone();
                            break;
                        }
                    }
                }
                Ok(vec![])
            }
            1 | 4..=13 => Ok(vec![]),
            _ => Err(bad_opcode(msg, "xdg_toplevel")),
        }
    }

    /// 彻底移除一个 surface（对象表 + surface 状态 + mapped 记录）。
    fn drop_surface(&mut self, surface: u32) {
        self.objects.remove(surface);
        self.surfaces.remove(&surface);
        self.mapped.retain(|m| *m != surface);
        // 指针还停在这块 surface 上时也要断开：否则下一次 motion 会对着
        // 一个已销毁的对象发事件，客户端收到就是协议错误
        if self.pointer_focus == Some(surface) {
            self.pointer_focus = None;
        }
        // 键盘焦点同理：焦点 surface 没了还继续发 key，客户端会拿着一个
        // 已销毁的 surface 去解释事件
        if self.keyboard_focus == Some(surface) {
            self.keyboard_focus = None;
        }
    }

    /// 移除一个 buffer：参数表、对象表，以及所有 surface 对它的引用。
    fn drop_buffer(&mut self, buffer: u32) {
        self.objects.remove(buffer);
        self.buffers.remove(&buffer);
        for st in self.surfaces.values_mut() {
            if st.attached_buffer == Some(buffer) {
                st.attached_buffer = None;
                st.has_buffer = false;
            }
        }
    }

    /// 移除一个 shm pool：pool 数据与它名下的 buffer 一并清理。
    ///
    /// 清理 buffer 时必须同时断开 surface 的引用 —— 否则 commit 会拿着
    /// 已删除的 `BufferInfo` 去读像素（读不到只是空白，但状态是"悬空"的）。
    fn drop_pool(&mut self, pool: u32) {
        self.objects.remove(pool);
        self.pools.remove(&pool);
        let doomed: Vec<u32> = self
            .buffers
            .iter()
            .filter(|(_, b)| b.pool_id == pool)
            .map(|(id, _)| *id)
            .collect();
        for b in doomed {
            self.drop_buffer(b);
        }
    }

    fn global_name_of(&self, iface: &str) -> u32 {
        self.globals
            .iter()
            .find(|(_, n)| **n == iface)
            .map(|(k, _)| *k)
            .unwrap_or(0)
    }
}

// ---- 事件构造与参数读取 ----

fn event(object_id: u32, opcode: u16, args: Vec<Arg>) -> Message {
    Message { object_id, opcode, args }
}

fn bad_opcode(msg: &Message, iface: &str) -> ProtocolError {
    ProtocolError {
        object_id: msg.object_id,
        code: 0,
        message: format!("{iface} 非法 opcode {}", msg.opcode),
    }
}

macro_rules! arg_getter {
    ($name:ident, $variant:ident, $ty:ty, $desc:expr) => {
        fn $name(msg: &Message, i: usize) -> Result<$ty, ProtocolError> {
            match msg.args.get(i) {
                Some(Arg::$variant(v)) => Ok(*v),
                other => Err(ProtocolError {
                    object_id: msg.object_id,
                    code: 0,
                    message: format!("参数 {i} 应为 {}，实得 {:?}", $desc, other),
                }),
            }
        }
    };
}

arg_getter!(arg_uint, Uint, u32, "uint");
arg_getter!(arg_int, Int, i32, "int");
arg_getter!(arg_object, Object, u32, "object");
arg_getter!(arg_newid, NewId, u32, "new_id");

fn arg_fd(msg: &Message, i: usize) -> Result<i32, ProtocolError> {
    match msg.args.get(i) {
        Some(Arg::Fd(v)) => Ok(*v),
        other => Err(ProtocolError {
            object_id: msg.object_id,
            code: 0,
            message: format!("参数 {i} 应为 fd，实得 {:?}", other),
        }),
    }
}

fn arg_str(msg: &Message, i: usize) -> Result<String, ProtocolError> {
    match msg.args.get(i) {
        Some(Arg::Str(v)) => Ok(v.clone()),
        other => Err(ProtocolError {
            object_id: msg.object_id,
            code: 0,
            message: format!("参数 {i} 应为 string，实得 {:?}", other),
        }),
    }
}

/// 按接口名查定义。socket 层编码事件时也要用它（查事件签名）。
pub(crate) fn iface_by_name(name: &str) -> Option<&'static Interface> {
    Some(match name {
        "wl_display" => &WL_DISPLAY,
        "wl_registry" => &WL_REGISTRY,
        "wl_callback" => &WL_CALLBACK,
        "wl_compositor" => &WL_COMPOSITOR,
        "wl_surface" => &WL_SURFACE,
        "wl_shm" => &WL_SHM,
        "wl_shm_pool" => &WL_SHM_POOL,
        "wl_buffer" => &WL_BUFFER,
        "wl_region" => &WL_REGION,
        "xdg_wm_base" => &XDG_WM_BASE,
        "xdg_surface" => &XDG_SURFACE,
        "xdg_toplevel" => &XDG_TOPLEVEL,
        "wl_seat" => &WL_SEAT,
        "wl_pointer" => &WL_POINTER,
        "wl_keyboard" => &WL_KEYBOARD,
        "zwp_text_input_manager_v3" => &ZWP_TEXT_INPUT_MANAGER_V3,
        "zwp_text_input_v3" => &ZWP_TEXT_INPUT_V3,
        _ => return None,
    })
}

fn obj_id_from(buf: &[u8]) -> u32 {
    if buf.len() >= 4 {
        u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已知对象 id 的约定（与 full_map_flow 测试配套）：
    /// 1=wl_display 2=registry 3=compositor 4=shm 5=xdg_wm_base
    /// 6=surface 7=buffer 8=xdg_surface 9=xdg_toplevel
    const REGISTRY: u32 = 2;
    const COMPOSITOR: u32 = 3;
    const SHM: u32 = 4;
    const WM_BASE: u32 = 5;
    const SURFACE: u32 = 6;
    const BUFFER: u32 = 7;
    const XDG_SURFACE: u32 = 8;
    const TOPLEVEL: u32 = 9;
    /// 输入相关的对象 id（避开上面那组，免得撞车）
    const SEAT: u32 = 20;
    const POINTER: u32 = 21;
    const KEYBOARD: u32 = 22;
    /// 第二块 surface（测"焦点换窗口"用；别拿 `SURFACE + 1`，那是 BUFFER）
    const SURFACE2: u32 = 23;

    fn setup_registry() -> Session {
        let mut s = Session::new();
        s.handle(&Message { object_id: DISPLAY_ID, opcode: 1, args: vec![Arg::NewId(REGISTRY)] }
            .encode("n"))
        .unwrap();
        s
    }

    /// 建一个"有 compositor + surface + seat + pointer"的会话，
    /// 让指针事件的测试不必每次都把协议握手抄一遍。
    fn setup_input() -> Session {
        let mut s = setup_registry();
        let cname = s.global_name_of("wl_compositor");
        s.handle(
            &Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![
                    Arg::Uint(cname),
                    Arg::Str("wl_compositor".into()),
                    Arg::Uint(4),
                    Arg::NewId(COMPOSITOR),
                ],
            }
            .encode("usun"),
        )
        .unwrap();
        s.handle(
            &Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE)] }
                .encode("n"),
        )
        .unwrap();
        let sname = s.global_name_of("wl_seat");
        s.handle(
            &Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![
                    Arg::Uint(sname),
                    Arg::Str("wl_seat".into()),
                    Arg::Uint(4),
                    Arg::NewId(SEAT),
                ],
            }
            .encode("usun"),
        )
        .unwrap();
        s.handle(
            &Message { object_id: SEAT, opcode: 0, args: vec![Arg::NewId(POINTER)] }.encode("n"),
        )
        .unwrap();
        s
    }

    #[test]
    fn sync_roundtrips_with_delete_id() {
        let mut s = Session::new();
        let out = s
            .handle(&Message { object_id: DISPLAY_ID, opcode: 0, args: vec![Arg::NewId(2)] }
                .encode("n"))
            .expect("sync 不该报错");
        assert_eq!(out.len(), 2, "应回 done + delete_id");
        assert_eq!(out[0].opcode, 0, "第一个事件是 wl_callback.done");
        assert_eq!(out[1].opcode, 1, "第二个事件是 wl_display.delete_id");
        assert_eq!(out[1].args[0], Arg::Uint(2), "delete_id 带回那个 callback 的 id");
    }

    #[test]
    fn registry_advertises_all_globals() {
        // 这个 session 只用来确认 `setup_registry` 能把会话建起来（它的回包在
        // 上一个测试里断言），下面才重新走一遍拿事件
        let s = setup_registry();
        let mut s2 = Session::new();
        let out = s2
            .handle(&Message { object_id: DISPLAY_ID, opcode: 1, args: vec![Arg::NewId(REGISTRY)] }
                .encode("n"))
            .unwrap();
        assert_eq!(out.len(), GLOBALS.len(), "每个全局一条 global 事件");
        let names: Vec<&str> = out
            .iter()
            .filter_map(|m| match m.args.get(1) {
                Some(Arg::Str(n)) => Some(n.as_str()),
                _ => None,
            })
            .collect();
        let expected: Vec<&str> = GLOBALS.iter().map(|(_, n, _)| *n).collect();
        assert_eq!(names, expected);
        assert!(names.contains(&"wl_seat"), "2026-12-04 起 seat 要在表里");
        assert!(!names.contains(&"wl_output"), "多显示器仍不做");
        let _ = s;
    }

    #[test]
    fn bind_records_object_and_clamps_version() {
        let mut s = setup_registry();
        // 客户端要版本 99 —— 必须被夹到 advertise 的版本
        s.handle(&Message {
            object_id: REGISTRY,
            opcode: 0,
            args: vec![
                Arg::Uint(1),
                Arg::Str("wl_compositor".into()),
                Arg::Uint(99),
                Arg::NewId(COMPOSITOR),
            ],
        }
        .encode("usun"))
        .expect("bind 不该报错");
        assert_eq!(s.objects.interface_of(COMPOSITOR), Some("wl_compositor"));
        assert_eq!(
            s.objects.get(COMPOSITOR).unwrap().version,
            4,
            "客户端不能单方面升版本"
        );
    }

    #[test]
    fn bind_rejects_unknown_global() {
        let mut s = setup_registry();
        // `wl_output` 仍不在 GLOBALS 里（多显示器是范围外）
        let err = s
            .handle(&Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![
                    Arg::Uint(1),
                    Arg::Str("wl_output".into()),
                    Arg::Uint(1),
                    Arg::NewId(3),
                ],
            }
            .encode("usun"))
            .expect_err("未实现的全局应报错");
        assert!(err.message.contains("未实现"), "实得: {}", err.message);
    }

    /// bind `wl_seat` 必须**立刻**回 capabilities 与 name。
    ///
    /// 不回 capabilities 的后果不是"少一个事件"：客户端会停在"我不知道这张
    /// 椅子有什么"的状态上，永远不调 `get_pointer` —— 表现就是"窗口能看不能点"。
    #[test]
    fn bind_seat_advertises_pointer_and_name() {
        let mut s = setup_registry();
        let name = s.global_name_of("wl_seat");
        let out = s
            .handle(
                &Message {
                    object_id: REGISTRY,
                    opcode: 0,
                    args: vec![
                        Arg::Uint(name),
                        Arg::Str("wl_seat".into()),
                        Arg::Uint(4),
                        Arg::NewId(SEAT),
                    ],
                }
                .encode("usun"),
            )
            .expect("bind wl_seat 不该报错");
        assert_eq!(out.len(), 2, "capabilities + name");
        assert_eq!(out[0].object_id, SEAT);
        assert_eq!(out[0].opcode, 0, "第一个是 capabilities");
        assert_eq!(
            out[0].args[0],
            Arg::Uint(seat_cap::POINTER | seat_cap::KEYBOARD)
        );
        assert_eq!(out[1].opcode, 1, "第二个是 name");
        assert_eq!(out[1].args[0], Arg::Str("seat0".into()));
        assert_eq!(s.seat, Some(SEAT), "会话要记住 seat 对象");
    }

    /// v1 客户端不该收到 name（那是 v2 才加的）—— 多发一个事件等于给它
    /// 一个它不认识的 opcode。
    #[test]
    fn seat_bound_as_v1_gets_no_name_event() {
        let mut s = setup_registry();
        let name = s.global_name_of("wl_seat");
        let out = s
            .handle(
                &Message {
                    object_id: REGISTRY,
                    opcode: 0,
                    args: vec![
                        Arg::Uint(name),
                        Arg::Str("wl_seat".into()),
                        Arg::Uint(1),
                        Arg::NewId(SEAT),
                    ],
                }
                .encode("usun"),
            )
            .unwrap();
        assert_eq!(out.len(), 1, "只有 capabilities");
        assert_eq!(out[0].opcode, 0);
    }

    /// **诚实性**：不声明 TOUCH（没有触摸设备）。
    /// KEYBOARD 从 2026-12-05 起如实声明 —— 键盘事件已经能发。
    #[test]
    fn seat_claims_pointer_and_keyboard_but_not_touch() {
        let mut s = setup_registry();
        let name = s.global_name_of("wl_seat");
        let out = s
            .handle(
                &Message {
                    object_id: REGISTRY,
                    opcode: 0,
                    args: vec![
                        Arg::Uint(name),
                        Arg::Str("wl_seat".into()),
                        Arg::Uint(4),
                        Arg::NewId(SEAT),
                    ],
                }
                .encode("usun"),
            )
            .unwrap();
        let Arg::Uint(caps) = out[0].args[0] else { panic!("capabilities 应是 uint") };
        assert_eq!(caps & seat_cap::KEYBOARD, seat_cap::KEYBOARD, "键盘已实现，要报");
        assert_eq!(caps & seat_cap::TOUCH, 0, "没有触摸设备");
    }

    /// `get_pointer` 之前不产生任何指针事件（客户端只画不交互是合法的）。
    #[test]
    fn pointer_events_need_a_pointer_object() {
        let mut s = setup_registry();
        let out = s.pointer_enter(6, 10.0, 20.0);
        assert!(out.is_empty(), "没有 wl_pointer 对象时不该发事件");
        assert_eq!(s.pointer_focus, None);
    }

    /// 指针事件全链路：enter → motion → button → axis → leave。
    #[test]
    fn pointer_events_carry_local_coords_and_serial() {
        let mut s = setup_input();
        let enter = s.pointer_enter(SURFACE, 12.0, 34.0);
        assert_eq!(enter.len(), 1);
        assert_eq!(enter[0].opcode, 0, "enter");
        assert_eq!(enter[0].object_id, POINTER);
        assert_eq!(enter[0].args[1], Arg::Object(SURFACE), "第二个参数是 surface");
        assert_eq!(enter[0].args[2], Arg::Fixed(12.0));
        assert_eq!(enter[0].args[3], Arg::Fixed(34.0));
        assert_eq!(s.pointer_focus, Some(SURFACE));

        let motion = s.pointer_motion(13.5, 35.5);
        assert_eq!(motion[0].opcode, 2);
        assert_eq!(motion[0].args, vec![Arg::Fixed(13.5), Arg::Fixed(35.5)]);

        // 时间戳必须真的用传入的毫秒值 —— 拿 serial 冒充会让每次点击都像双击
        let btn = s.pointer_button(btn::LEFT, true, 12345);
        assert_eq!(btn[0].opcode, 3);
        assert_eq!(btn[0].args[1], Arg::Uint(12345), "时间戳");
        assert_eq!(btn[0].args[2], Arg::Uint(btn::LEFT));
        assert_eq!(btn[0].args[3], Arg::Uint(1), "1 = 按下");

        let axis = s.pointer_axis(0, 10.0, 12346);
        assert_eq!(axis[0].opcode, 4);
        assert_eq!(axis[0].args[2], Arg::Fixed(10.0), "一格 = 10");

        let leave = s.pointer_leave(None);
        assert_eq!(leave[0].opcode, 1, "leave");
        assert_eq!(leave[0].args[1], Arg::Object(SURFACE));
        assert_eq!(s.pointer_focus, None);
        // 离开之后 motion / button 一律不发 —— 协议要求它们在 enter 之后
        assert!(s.pointer_motion(1.0, 1.0).is_empty());
        assert!(s.pointer_button(btn::LEFT, false, 1).is_empty());
    }

    /// 离开必须是"当前的"那个 surface：对着别的 surface 发 leave
    /// 是协议错误（客户端会认为自己的状态机被打乱）。
    #[test]
    fn leave_only_for_the_focused_surface() {
        let mut s = setup_input();
        s.pointer_enter(SURFACE, 0.0, 0.0);
        assert!(s.pointer_leave(Some(SURFACE + 99)).is_empty(), "不是它就不发");
        assert_eq!(s.pointer_focus, Some(SURFACE), "焦点也不能被误清");
        assert_eq!(s.pointer_leave(Some(SURFACE)).len(), 1);
    }

    /// surface 被 destroy 之后焦点要断开：下一个 motion 不该对着已销毁的对象发。
    #[test]
    fn destroying_focused_surface_clears_pointer_focus() {
        let mut s = setup_input();
        s.pointer_enter(SURFACE, 0.0, 0.0);
        assert_eq!(s.pointer_focus, Some(SURFACE));
        s.handle(&Message { object_id: SURFACE, opcode: 0, args: vec![] }.encode(""))
            .unwrap();
        assert_eq!(s.pointer_focus, None, "destroy 后焦点必须清");
        assert!(s.pointer_motion(1.0, 1.0).is_empty());
    }

    /// `set_cursor` 必须被接受但忽略：客户端每次 enter 后都会调，
    /// 回错误等于"指针一进窗口连接就断"。
    #[test]
    fn set_cursor_is_accepted_and_ignored() {
        let mut s = setup_input();
        s.pointer_enter(SURFACE, 0.0, 0.0);
        let out = s
            .handle(
                &Message {
                    object_id: POINTER,
                    opcode: 0,
                    args: vec![Arg::Uint(7), Arg::Object(0), Arg::Int(0), Arg::Int(0)],
                }
                .encode("uoii"),
            )
            .expect("set_cursor 不该报错");
        assert!(out.is_empty());
        assert_eq!(s.pointer_focus, Some(SURFACE), "也不能顺手把焦点清了");
    }

    #[test]
    fn bind_rejects_mismatched_name() {
        let mut s = setup_registry();
        // name=1 是 wl_compositor，却报 wl_shm —— 一致性校验
        let err = s
            .handle(&Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![Arg::Uint(1), Arg::Str("wl_shm".into()), Arg::Uint(1), Arg::NewId(3)],
            }
            .encode("usun"))
            .expect_err("name 与接口不匹配应报错");
        assert!(err.message.contains("不匹配"), "实得: {}", err.message);
    }

    #[test]
    fn unknown_object_is_protocol_error() {
        let mut s = Session::new();
        let err = s
            .handle(&Message { object_id: 999, opcode: 0, args: vec![] }.encode(""))
            .expect_err("未知对象应报错");
        assert!(err.message.contains("未知对象"), "实得: {}", err.message);
    }

    /// ★ spike 的核心场景：纯逻辑下走完「registry → bind ×3 → surface →
    /// buffer → xdg → ack → map」全流程，不碰 socket。
    #[test]
    fn full_map_flow_without_socket() {
        let mut s = setup_registry();
        let bind = |s: &mut Session, name: u32, iface: &str, new_id: u32| {
            s.handle(&Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![Arg::Uint(name), Arg::Str(iface.into()), Arg::Uint(1), Arg::NewId(new_id)],
            }
            .encode("usun"))
            .unwrap();
        };
        bind(&mut s, 1, "wl_compositor", COMPOSITOR);
        bind(&mut s, 2, "wl_shm", SHM);
        bind(&mut s, 3, "xdg_wm_base", WM_BASE);

        // create_surface
        s.handle(&Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE)] }
            .encode("n"))
        .unwrap();
        // create_pool → create_buffer（签名含 new_id："nhi" / "niiiiu"）
        s.handle(&Message { object_id: SHM, opcode: 0, args: vec![Arg::NewId(BUFFER), Arg::Fd(-1), Arg::Int(4096)] }
            .encode("nhi"))
        .unwrap();
        s.handle(&Message {
            object_id: BUFFER,
            opcode: 0,
            args: vec![Arg::NewId(BUFFER), Arg::Int(0), Arg::Int(64), Arg::Int(64), Arg::Int(256), Arg::Uint(0)],
        }
        .encode("niiiiu"))
        .unwrap();
        // attach + get_xdg_surface + get_toplevel + set_title
        s.handle(&Message {
            object_id: SURFACE,
            opcode: 1,
            args: vec![Arg::Object(BUFFER), Arg::Int(0), Arg::Int(0)],
        }
        .encode("oii"))
        .unwrap();
        s.handle(&Message {
            object_id: WM_BASE,
            opcode: 2,
            args: vec![Arg::NewId(XDG_SURFACE), Arg::Object(SURFACE)],
        }
        .encode("no"))
        .unwrap();
        s.handle(&Message { object_id: XDG_SURFACE, opcode: 1, args: vec![Arg::NewId(TOPLEVEL)] }
            .encode("n"))
        .unwrap();
        s.handle(&Message { object_id: TOPLEVEL, opcode: 2, args: vec![Arg::Str("测试窗口".into())] }
            .encode("s"))
        .unwrap();

        // ★ 未 ack 就 commit：必须报协议错误，而不是直接 map
        let err = s
            .handle(&Message { object_id: SURFACE, opcode: 6, args: vec![] }.encode(""))
            .expect_err("未 ack 就 commit 应报错");
        assert!(err.message.contains("ack"), "实得: {}", err.message);

        // ack 后再 commit → map + 发 configure 事件
        // ack 本身不产生需要断言的回包（`.unwrap()` 已经保证它没报错）
        s
            .handle(&Message { object_id: XDG_SURFACE, opcode: 4, args: vec![Arg::Uint(1)] }.encode("u"))
            .unwrap();
        let out = s
            .handle(&Message { object_id: SURFACE, opcode: 6, args: vec![] }.encode(""))
            .unwrap();
        assert!(
            s.mapped.contains(&SURFACE),
            "commit 后 surface 应已 map，事件: {out:?}"
        );
        // 标题被记下了（中文也要完好）
        assert_eq!(s.surfaces[&SURFACE].role.as_ref().unwrap().title, "测试窗口");
        // 事件里有 toplevel.configure（发给 xdg_toplevel 对象）
        assert!(
            out.iter().any(|m| m.object_id == TOPLEVEL && m.opcode == 0),
            "应有 toplevel.configure: {out:?}"
        );
    }

    /// ★ W3 核心场景：pool 数据就位后，commit 能读出像素（客户端画红+蓝，
    /// 合成器读回 RGBA —— 字节序错了这里立刻现形）。
    #[test]
    fn commit_reads_pixels_from_pool() {
        let mut s = setup_registry();
        s.handle(&Message {
            object_id: REGISTRY,
            opcode: 0,
            args: vec![Arg::Uint(2), Arg::Str("wl_shm".into()), Arg::Uint(1), Arg::NewId(SHM)],
        }
        .encode("usun"))
        .unwrap();
        // create_pool：fd 占索引 1（值 -1 占位），size 在索引 2（签名 "nhi"）
        const POOL: u32 = 10;
        s.handle(&Message {
            object_id: SHM,
            opcode: 0,
            args: vec![Arg::NewId(POOL), Arg::Fd(-1), Arg::Int(64)],
        }
        .encode("nhi"))
        .unwrap();
        // 客户端往 pool 里画两个 XRGB 像素：纯红、纯蓝
        // 小端字节序：0x00FF0000 → [00,00,FF,00]，0x000000FF → [FF,00,00,00]
        s.attach_pool_data(POOL, vec![0, 0, 0xff, 0, 0xff, 0, 0, 0]);
        // create_buffer：2×1，XRGB8888（签名 "niiiiu"）
        s.handle(&Message {
            object_id: POOL,
            opcode: 0,
            args: vec![
                Arg::NewId(BUFFER),
                Arg::Int(0),
                Arg::Int(2),
                Arg::Int(1),
                Arg::Int(8),
                Arg::Uint(1), // XRGB8888
            ],
        }
        .encode("niiiiu"))
        .unwrap();
        // surface + attach + commit
        s.objects.insert(COMPOSITOR, "wl_compositor", 4, 0);
        s.handle(&Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE)] }
            .encode("n"))
        .unwrap();
        s.handle(&Message {
            object_id: SURFACE,
            opcode: 1,
            args: vec![Arg::Object(BUFFER), Arg::Int(0), Arg::Int(0)],
        }
        .encode("oii"))
        .unwrap();
        s.handle(&Message { object_id: SURFACE, opcode: 6, args: vec![] }.encode("")).unwrap();

        let pixels = s.surfaces[&SURFACE].pixels.as_deref().expect("像素应已读出");
        assert_eq!(pixels, &[0xff, 0, 0, 255, 0, 0, 0xff, 255], "XRGB → RGBA");
    }

    /// fd 队列按 FIFO 顺序回填占位槽：先出现的 `h` 先取到先到的 fd。
    #[test]
    fn fd_queue_fills_slots_in_fifo_order() {
        let mut msg = Message {
            object_id: SHM,
            opcode: 0,
            args: vec![Arg::NewId(10), Arg::Fd(-1), Arg::Uint(42), Arg::Fd(-1)],
        };
        let mut fds = vec![30, 31];
        Session::fill_fd_slots(&mut msg, &mut fds, true).unwrap();
        assert_eq!(msg.args[1], Arg::Fd(30), "第一个 h 取队列头");
        assert_eq!(msg.args[2], Arg::Uint(42), "非 fd 参数不受影响");
        assert_eq!(msg.args[3], Arg::Fd(31), "第二个 h 取剩下的 fd");
        assert!(fds.is_empty());
    }

    /// 消息带 `h` 参数但队列里没有 fd → 协议错误，而不是把 -1 当成真实 fd 放行。
    #[test]
    fn missing_fd_is_protocol_error() {
        let mut msg = Message {
            object_id: SHM,
            opcode: 0,
            args: vec![Arg::NewId(10), Arg::Fd(-1)],
        };
        let mut fds = Vec::new();
        let err = Session::fill_fd_slots(&mut msg, &mut fds, true).expect_err("缺 fd 必须报错");
        assert!(err.message.contains("SCM_RIGHTS"), "实得: {}", err.message);
    }

    /// bind `wl_shm` 后必须通告支持的像素格式（`wl_shm.format` 事件）。
    #[test]
    fn bind_wl_shm_advertises_formats() {
        let mut s = setup_registry();
        let out = s
            .handle(&Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![
                    Arg::Uint(2),
                    Arg::Str("wl_shm".into()),
                    Arg::Uint(1),
                    Arg::NewId(SHM),
                ],
            }
            .encode("usun"))
            .unwrap();
        assert_eq!(out.len(), 2, "ARGB8888 与 XRGB8888 各一条 format 事件");
        assert_eq!(out[0].args[0], Arg::Uint(crate::wayland::shm::format::ARGB8888));
        assert_eq!(out[1].args[0], Arg::Uint(crate::wayland::shm::format::XRGB8888));
    }

    /// 非 Linux 平台若进来一个真实 fd（理论上 stub 路径不会发生），映射必须
    /// 回明确协议错误，而不是 panic 或静默当 Pending 放行。
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn real_fd_on_unsupported_platform_is_protocol_error() {
        let mut s = setup_registry();
        s.objects.insert(SHM, "wl_shm", 1, 0);
        let msg = Message {
            object_id: SHM,
            opcode: 0,
            args: vec![Arg::NewId(10), Arg::Fd(-1), Arg::Int(64)],
        }
        .encode("nhi");
        let err = s
            .handle_with_fds(&msg, &mut vec![42])
            .expect_err("非 Linux 收到真实 fd 应报错");
        assert!(
            err.message.contains("不支持") || err.message.contains("mmap"),
            "实得: {}",
            err.message
        );
    }

    /// Linux-only 端到端：真实文件 fd 经 `handle_with_fds` 进 create_pool，
    /// pool 从 Pending 走向 Ready，commit 读出像素。
    #[cfg(target_os = "linux")]
    #[test]
    fn create_pool_with_real_fd_maps_and_commits_pixels() {
        use std::fs::File;
        use std::io::Write as _;
        use std::os::unix::io::IntoRawFd;

        // 2×1 XRGB 像素：纯红、纯蓝（小端字节序，与 commit_reads_pixels_from_pool 对齐）
        let tmp = std::env::temp_dir().join("aether-session-shm");
        {
            let mut f = File::create(&tmp).unwrap();
            f.write_all(&[0u8, 0, 0xff, 0, 0xff, 0, 0, 0]).unwrap();
        }
        let file = File::open(&tmp).unwrap();
        let raw = file.into_raw_fd();

        let mut s = setup_registry();
        s.handle(&Message {
            object_id: REGISTRY,
            opcode: 0,
            args: vec![Arg::Uint(2), Arg::Str("wl_shm".into()), Arg::Uint(1), Arg::NewId(SHM)],
        }
        .encode("usun"))
        .unwrap();

        const POOL: u32 = 10;
        let pool_msg = Message {
            object_id: SHM,
            opcode: 0,
            args: vec![Arg::NewId(POOL), Arg::Fd(-1), Arg::Int(8)],
        }
        .encode("nhi");
        s.handle_with_fds(&pool_msg, &mut vec![raw]).unwrap();
        assert!(
            matches!(s.pools[&POOL], PoolData::Ready(_)),
            "真实 fd 映射后 pool 必须是 Ready"
        );

        s.handle(&Message {
            object_id: POOL,
            opcode: 0,
            args: vec![
                Arg::NewId(BUFFER),
                Arg::Int(0),
                Arg::Int(2),
                Arg::Int(1),
                Arg::Int(8),
                Arg::Uint(1), // XRGB8888
            ],
        }
        .encode("niiiiu"))
        .unwrap();

        s.objects.insert(COMPOSITOR, "wl_compositor", 4, 0);
        s.handle(&Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE)] }
            .encode("n"))
        .unwrap();
        s.handle(&Message {
            object_id: SURFACE,
            opcode: 1,
            args: vec![Arg::Object(BUFFER), Arg::Int(0), Arg::Int(0)],
        }
        .encode("oii"))
        .unwrap();
        s.handle(&Message { object_id: SURFACE, opcode: 6, args: vec![] }.encode("")).unwrap();

        let pixels = s.surfaces[&SURFACE].pixels.as_deref().expect("像素应已读出");
        assert_eq!(pixels, &[0xff, 0, 0, 255, 0, 0, 0xff, 255]);
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn commit_without_buffer_unmaps() {
        let mut s = setup_registry();
        s.objects.insert(COMPOSITOR, "wl_compositor", 4, 0);
        s.handle(&Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE)] }
            .encode("n"))
        .unwrap();
        s.surfaces.get_mut(&SURFACE).unwrap().role = Some(Role {
            toplevel: Some(TOPLEVEL),
            acked_serial: Some(1),
            ..Default::default()
        });
        s.mapped.push(SURFACE);
        // attach(0) = 解除 buffer
        s.handle(&Message {
            object_id: SURFACE,
            opcode: 1,
            args: vec![Arg::Object(0), Arg::Int(0), Arg::Int(0)],
        }
        .encode("oii"))
        .unwrap();
        s.handle(&Message { object_id: SURFACE, opcode: 6, args: vec![] }.encode("")).unwrap();
        assert!(!s.mapped.contains(&SURFACE), "解除 buffer 后应 unmap");
    }

    #[test]
    fn get_xdg_surface_rejects_non_surface() {
        let mut s = Session::new();
        s.objects.insert(WM_BASE, "xdg_wm_base", 1, 0);
        let err = s
            .handle(&Message {
                object_id: WM_BASE,
                opcode: 2,
                args: vec![Arg::NewId(4), Arg::Object(99)],
            }
            .encode("no"))
            .expect_err("非 surface 应报错");
        assert!(err.message.contains("wl_surface"), "实得: {}", err.message);
    }

    /// global name 是**服务端的全局编号**，必须跨客户端一致 ——
    /// 不然第二个客户端 bind 的 name 在语义上对不上。
    #[test]
    fn global_names_are_stable_across_sessions() {
        let name_of = |s: &Session, iface: &str| {
            s.globals.iter().find(|(_, n)| **n == iface).map(|(k, _)| *k)
        };
        let a = Session::new();
        let b = Session::new();
        assert_eq!(name_of(&a, "wl_shm"), name_of(&b, "wl_shm"));
        assert_eq!(name_of(&a, "xdg_wm_base"), name_of(&b, "xdg_wm_base"));
    }

    #[test]
    fn partial_message_is_not_consumed_silently() {
        // 截断的消息必须报错，而不是"静默忽略" —— 静默丢消息会让客户端
        // 卡在等一个永远不会来的回复上
        let mut s = Session::new();
        let full = Message { object_id: DISPLAY_ID, opcode: 0, args: vec![Arg::NewId(2)] }
            .encode("n");
        assert!(s.handle(&full[..full.len() - 2]).is_err());
    }

    // ── 2026-11-21 回归：资源生命周期与对象上限 ───────────────────────────

    /// `wl_surface.destroy` 必须把对象、surface 状态、mapped 一起清掉，
    /// 否则反复开关窗口会让状态只增不减，已销毁的窗口还会继续上屏。
    #[test]
    fn surface_destroy_clears_state_and_unmaps() {
        let mut s = Session::new();
        s.objects.insert(COMPOSITOR, "wl_compositor", 4, 0);
        s.handle(
            &Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE)] }
                .encode("n"),
        )
        .unwrap();
        s.surfaces.get_mut(&SURFACE).unwrap().role = Some(Role {
            toplevel: Some(TOPLEVEL),
            acked_serial: Some(1),
            ..Default::default()
        });
        s.mapped.push(SURFACE);

        s.handle(&Message { object_id: SURFACE, opcode: 0, args: vec![] }.encode(""))
            .unwrap();

        assert!(!s.surfaces.contains_key(&SURFACE), "surface 状态必须删掉");
        assert!(!s.mapped.contains(&SURFACE), "mapped 必须删掉");
        assert_eq!(s.objects.interface_of(SURFACE), None, "对象表必须删掉");
        // 销毁后再发请求 → 未知对象（而不是"照旧工作"）
        assert!(
            s.handle(&Message { object_id: SURFACE, opcode: 6, args: vec![] }.encode(""))
                .is_err(),
            "已销毁的 surface 不该还能 commit"
        );
    }

    /// `wl_shm_pool.destroy` 要清 pool 数据与它名下的 buffer，并断开 surface 的
    /// attach 引用。修复前它拿 pool id 去删 `buffers` —— 删错了表。
    #[test]
    fn pool_destroy_clears_pool_data_and_its_buffers() {
        let mut s = Session::new();
        const SHM_X: u32 = 40;
        const POOL: u32 = 41;
        const BUF: u32 = 42;
        const COMP: u32 = 43;
        s.objects.insert(SHM_X, "wl_shm", 1, 0);
        s.handle(
            &Message { object_id: SHM_X, opcode: 0, args: vec![Arg::NewId(POOL), Arg::Fd(-1), Arg::Int(64)] }
                .encode("nhi"),
        )
        .unwrap();
        s.objects.insert(COMP, "wl_compositor", 4, 0);
        s.handle(&Message { object_id: COMP, opcode: 0, args: vec![Arg::NewId(SURFACE)] }.encode("n"))
            .unwrap();
        s.handle(
            &Message {
                object_id: POOL,
                opcode: 0,
                args: vec![Arg::NewId(BUF), Arg::Int(0), Arg::Int(2), Arg::Int(1), Arg::Int(8), Arg::Uint(1)],
            }
            .encode("niiiiu"),
        )
        .unwrap();
        s.handle(
            &Message { object_id: SURFACE, opcode: 1, args: vec![Arg::Object(BUF), Arg::Int(0), Arg::Int(0)] }
                .encode("oii"),
        )
        .unwrap();
        assert!(s.pools.contains_key(&POOL));

        s.handle(&Message { object_id: POOL, opcode: 1, args: vec![] }.encode(""))
            .unwrap();

        assert!(!s.pools.contains_key(&POOL), "pool 数据必须删（修复前会永久驻留）");
        assert!(!s.buffers.contains_key(&BUF), "名下的 buffer 必须一起删");
        assert_eq!(s.surfaces[&SURFACE].attached_buffer, None, "surface 的 attach 引用必须断开");
        assert!(!s.surfaces[&SURFACE].has_buffer);
    }

    /// `wl_buffer.destroy` 要删参数并把 surface 的 attach 引用断开。
    #[test]
    fn buffer_destroy_clears_attachment() {
        let mut s = Session::new();
        const POOL: u32 = 50;
        const BUF: u32 = 51;
        const SHM_X: u32 = 52;
        s.objects.insert(SHM_X, "wl_shm", 1, 0);
        s.handle(
            &Message { object_id: SHM_X, opcode: 0, args: vec![Arg::NewId(POOL), Arg::Fd(-1), Arg::Int(64)] }
                .encode("nhi"),
        )
        .unwrap();
        s.objects.insert(BUF, "wl_buffer", 1, 0);
        s.buffers.insert(
            BUF,
            BufferInfo { pool_id: POOL, offset: 0, width: 1, height: 1, stride: 4, format: 1 },
        );
        s.surfaces.insert(
            SURFACE,
            SurfaceState { has_buffer: true, attached_buffer: Some(BUF), ..Default::default() },
        );
        s.handle(&Message { object_id: BUF, opcode: 0, args: vec![] }.encode("")).unwrap();
        assert_eq!(s.objects.interface_of(BUF), None, "对象必须删");
        assert!(!s.buffers.contains_key(&BUF), "参数必须删");
        assert_eq!(s.surfaces[&SURFACE].attached_buffer, None);
    }

    /// `set_title` / `set_app_id` **只改自己那个 toplevel 的窗口**。
    /// 修复前是遍历所有 surface 无差别赋值 —— 多窗口时标题会互相串。
    #[test]
    fn set_title_only_touches_its_own_toplevel() {
        let mut s = Session::new();
        const TL_A: u32 = 61;
        const TL_B: u32 = 62;
        s.objects.insert(TL_A, "xdg_toplevel", 1, 0);
        s.objects.insert(TL_B, "xdg_toplevel", 1, 0);
        s.surfaces.insert(
            1,
            SurfaceState { role: Some(Role { toplevel: Some(TL_A), ..Default::default() }), ..Default::default() },
        );
        s.surfaces.insert(
            2,
            SurfaceState { role: Some(Role { toplevel: Some(TL_B), ..Default::default() }), ..Default::default() },
        );

        s.handle(
            &Message { object_id: TL_A, opcode: 2, args: vec![Arg::Str("窗口A".into())] }.encode("s"),
        )
        .unwrap();
        s.handle(
            &Message { object_id: TL_A, opcode: 3, args: vec![Arg::Str("app-a".into())] }.encode("s"),
        )
        .unwrap();

        assert_eq!(s.surfaces[&1].role.as_ref().unwrap().title, "窗口A");
        assert_eq!(s.surfaces[&1].role.as_ref().unwrap().app_id, "app-a");
        assert_eq!(
            s.surfaces[&2].role.as_ref().unwrap().title,
            "",
            "另一个窗口的标题不该被改（修复前会一起变）"
        );
        assert_eq!(s.surfaces[&2].role.as_ref().unwrap().app_id, "");
    }

    /// 对象数超过上限时**必须回协议错误，且不能留辅助表状态**。
    ///
    /// 修复前 `insert` 的 false 被忽略：对象表拒绝、surface 照样插入。
    #[test]
    fn object_limit_is_enforced() {
        let mut s = Session::new();
        // display 占 1 个；再填到"只差 1 个就满"，那最后一个空位留给 compositor
        for i in 0..(MAX_OBJECTS as u32 - 2) {
            assert!(
                s.objects.insert(1000 + i, "wl_callback", 1, 0),
                "填充到上限前不应失败（第 {i} 个）"
            );
        }
        assert!(s.objects.insert(COMPOSITOR, "wl_compositor", 4, 0), "最后一个空位给 compositor");

        let err = s
            .handle(&Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(3000)] }.encode("n"))
            .expect_err("超过对象上限必须回协议错误");
        assert!(err.message.contains("上限"), "要说清是对象上限：{}", err.message);
        assert!(
            !s.surfaces.contains_key(&3000),
            "对象没插进去时，surface 辅助表也不许插入（修复前会留下悬空状态）"
        );
    }
    // ---- 键盘（2026-12-05）----

    fn setup_keyboard() -> Session {
        let mut s = setup_input();
        s.handle(
            &Message { object_id: SEAT, opcode: 1, args: vec![Arg::NewId(KEYBOARD)] }
                .encode("n"),
        )
        .unwrap();
        s
    }

    /// `get_keyboard` 的**第一件事**是发 keymap。客户端拿到它之前会把 key
    /// 事件全部丢掉（协议要求），所以这条"必须先发"的性质要测。
    ///
    /// 2026-12-11 起是 `format=1`（XKB_V1）+ 真键位表：size 必须等于内嵌文本的
    /// 字节数 —— 客户端按 size 读 fd，写小了它会截断解析、写大了它会卡住等数据。
    #[test]
    fn get_keyboard_sends_the_keymap_first() {
        let mut s = setup_input();
        let out = s
            .handle(
                &Message { object_id: SEAT, opcode: 1, args: vec![Arg::NewId(KEYBOARD)] }
                    .encode("n"),
            )
            .unwrap();
        assert_eq!(out.len(), 1, "就一条 keymap");
        assert_eq!(out[0].object_id, KEYBOARD);
        assert_eq!(out[0].opcode, 0, "keymap");
        assert_eq!(out[0].args[0], Arg::Uint(1), "format=1 即 XKB_V1");
        assert_eq!(out[0].args[1], Arg::Fd(-1), "fd 是发送时补的占位");
        assert_eq!(
            out[0].args[2],
            Arg::Uint(crate::wayland::keymap::KEYMAP_US.len() as u32),
            "size 要与内嵌键位表一致"
        );
    }

    /// 有 `wl_keyboard` 但没有焦点：一个 key 都不能发（协议要求先 enter）。
    #[test]
    fn key_events_need_keyboard_focus() {
        let mut s = setup_keyboard();
        assert!(s.keyboard_key(30, true, 1).is_empty());
        assert_eq!(s.keyboard_focus, None);
    }

    /// keycode 发出去要 +8：evdev 的 30(A) 在 Wayland 上是 38。
    /// 少了这个偏移，客户端会把所有键当成别的键（A 变 Ctrl 之类）。
    #[test]
    fn key_events_add_the_eight_offset() {
        let mut s = setup_keyboard();
        s.keyboard_enter(SURFACE);
        let out = s.keyboard_key(30, true, 777);
        assert_eq!(out.len(), 1, "不带修饰位时只有 key");
        assert_eq!(out[0].opcode, 3, "key");
        assert_eq!(out[0].args[1], Arg::Uint(777), "时间戳");
        assert_eq!(out[0].args[2], Arg::Uint(38), "30 + 8");
        assert_eq!(out[0].args[3], Arg::Uint(1), "1 = 按下");
        assert_eq!(s.keyboard_key(30, false, 778)[0].args[3], Arg::Uint(0));
    }

    /// 修饰键状态变化必须**先**发 modifiers：顺序反了客户端会用旧状态解释
    /// 这一次按键（Ctrl+C 变成一个裸 'c'）。
    #[test]
    fn modifier_change_is_announced_before_the_key() {
        let mut s = setup_keyboard();
        s.keyboard_enter(SURFACE);
        let out = s.keyboard_key(29, true, 100); // LEFTCTRL
        assert_eq!(out.len(), 2, "modifiers + key");
        assert_eq!(out[0].opcode, 4, "modifiers");
        assert_eq!(out[0].args[1], Arg::Uint(mod_index::CONTROL), "depressed 只有 Ctrl 位");
        assert_eq!(out[1].opcode, 3, "key");
        // 松开 Ctrl：又一条 modifiers，位清零
        let out = s.keyboard_key(29, false, 101);
        assert_eq!(out[0].opcode, 4);
        assert_eq!(out[0].args[1], Arg::Uint(0));
    }

    /// CapsLock 是**锁存**：按住不放只翻转一次，松开不还原。
    #[test]
    fn capslock_latches_instead_of_holding() {
        let mut s = setup_keyboard();
        s.keyboard_enter(SURFACE);
        s.keyboard_key(KEY_CAPSLOCK, true, 1);
        let out = s.keyboard_key(KEY_CAPSLOCK, false, 2);
        let Arg::Uint(locked) = out[0].args[3] else { panic!("locked 应是 uint") };
        assert_eq!(locked, mod_index::LOCK, "按下后锁定位是 1");
        s.keyboard_key(KEY_CAPSLOCK, true, 3);
        s.keyboard_key(KEY_CAPSLOCK, false, 4);
        assert_eq!(s.mods_locked, 0, "再按一次解开");
    }

    /// 进入时要把"还按着的键"一起报上去：否则客户端不知道 Shift 是按住状态
    /// （它会把接下来的字母当小写）。
    #[test]
    fn keyboard_enter_reports_held_keys() {
        let mut s = setup_keyboard();
        s.keyboard_enter(SURFACE);
        s.keyboard_key(42, true, 1); // LEFTSHIFT 按住
        // 建第二块 surface 并进入
        s.handle(
            &Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE2)] }
                .encode("n"),
        )
        .unwrap();
        let out = s.keyboard_enter(SURFACE2);
        let enter = out.last().unwrap();
        assert_eq!(enter.opcode, 1, "最后一条是 enter 新的");
        let Arg::Array(keys) = &enter.args[2] else { panic!("第三个参数是 array") };
        assert_eq!(keys, &(42u32 + 8).to_le_bytes().to_vec(), "带上按住的 Shift(+8)");
        assert_eq!(s.keyboard_focus, Some(SURFACE2), "焦点已切换");
    }

    /// 焦点 surface 被销毁：焦点必须清掉，否则下一个按键会对着
    /// 一个已销毁的对象发（客户端会直接断开）。
    #[test]
    fn destroying_focused_surface_clears_keyboard_focus() {
        let mut s = setup_keyboard();
        s.keyboard_enter(SURFACE);
        s.handle(&Message { object_id: SURFACE, opcode: 0, args: vec![] }.encode(""))
            .unwrap();
        assert_eq!(s.keyboard_focus, None);
        assert!(s.keyboard_key(30, true, 1).is_empty());
    }

    /// 同一个 surface 重复 enter 不发第二条（否则客户端会重置输入上下文，
    /// 表现为正在输入的内容被清空）。
    #[test]
    fn entering_the_same_surface_twice_is_a_noop() {
        let mut s = setup_keyboard();
        assert_eq!(s.keyboard_enter(SURFACE).len(), 1);
        assert!(s.keyboard_enter(SURFACE).is_empty());
    }

    // ---- 输入法：zwp_text_input_v3（2026-12-12）----

    const MANAGER: u32 = 900;
    const TI: u32 = 901;

    /// 建一个"bind 了输入法管理器、取到一个 text_input"的会话。
    fn setup_text_input() -> (Session, u32) {
        let mut s = setup_keyboard();
        let g = s.global_name_of("zwp_text_input_manager_v3");
        s.handle(
            &Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![
                    Arg::Uint(g),
                    Arg::Str("zwp_text_input_manager_v3".into()),
                    Arg::Uint(1),
                    Arg::NewId(MANAGER),
                ],
            }
            .encode("usun"),
        )
        .unwrap();
        s.handle(
            &Message {
                object_id: MANAGER,
                opcode: 1,
                args: vec![Arg::NewId(TI), Arg::Object(SEAT)],
            }
            .encode("no"),
        )
        .unwrap();
        (s, TI)
    }

    /// `get_text_input` 只认已 bind 的 `wl_seat`：别的 id 一律拒绝。
    /// 放行的话客户端会拿到一个永远等不到焦点事件的输入法对象。
    #[test]
    fn get_text_input_rejects_a_foreign_seat() {
        let mut s = setup_keyboard();
        let g = s.global_name_of("zwp_text_input_manager_v3");
        s.handle(
            &Message {
                object_id: REGISTRY,
                opcode: 0,
                args: vec![
                    Arg::Uint(g),
                    Arg::Str("zwp_text_input_manager_v3".into()),
                    Arg::Uint(1),
                    Arg::NewId(MANAGER),
                ],
            }
            .encode("usun"),
        )
        .unwrap();
        let err = s
            .handle(
                &Message {
                    object_id: MANAGER,
                    opcode: 1,
                    args: vec![Arg::NewId(TI), Arg::Object(SEAT + 99)],
                }
                .encode("no"),
            )
            .expect_err("seat 不对必须报错");
        assert!(err.message.contains("seat"), "要说清是 seat 问题：{}", err.message);
        assert!(s.text_inputs.is_empty(), "报错时不许留下半截状态");
    }

    /// 先 enable、后有焦点：协议要求焦点到达时补 enter —— 不补的话客户端
    /// 永远等不到 enter，输入框不会进入输入态（最常见的"接了却打不出字"）。
    #[test]
    fn enable_then_focus_sends_enter_with_a_done() {
        let (mut s, _ti) = setup_text_input();
        let out = s
            .handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        assert!(out.is_empty(), "还没焦点，不该有任何事件");

        let out = s.keyboard_enter(SURFACE);
        let ti: Vec<_> = out.iter().filter(|m| m.object_id == TI).collect();
        assert_eq!(ti.len(), 2, "enter + done：{out:?}");
        assert_eq!(ti[0].opcode, 0, "enter");
        assert_eq!(ti[0].args[0], Arg::Object(SURFACE));
        assert_eq!(ti[1].opcode, 5, "done");
        assert!(s.text_input_enabled());
    }

    /// 焦点已经在、客户端才 enable：立刻补 enter（客户端晚于焦点 bind 很常见）。
    #[test]
    fn enable_after_focus_gets_enter_immediately() {
        let (mut s, _ti) = setup_text_input();
        s.keyboard_enter(SURFACE);
        let out = s
            .handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        assert_eq!(out[0].opcode, 0, "enter");
        assert_eq!(out[0].args[0], Arg::Object(SURFACE));
        assert_eq!(out.last().unwrap().opcode, 5, "done 收尾");
    }

    /// 没焦点 / 没 enable 时，preedit 与 commit 都不能发 —— 发了客户端会
    /// 往一个它已经不管的 surface 里插字。
    #[test]
    fn preedit_and_commit_need_focus_and_enable() {
        let (mut s, _ti) = setup_text_input();
        assert!(s.text_input_preedit("ni", 2).is_empty(), "没 enable 不该发");
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        assert!(s.text_input_commit("你").is_empty(), "没焦点不该发");
        s.keyboard_enter(SURFACE);
        let out = s.text_input_preedit("ni", 2);
        assert_eq!(out[0].opcode, 2, "preedit_string");
        assert_eq!(out[0].args[0], Arg::Str("ni".into()));
        assert_eq!(out[0].args[1], Arg::Uint(2), "光标在末尾");
        assert_eq!(out.last().unwrap().opcode, 5, "done");
    }

    /// 上屏是**一批**：清 preedit + commit_string + 一次 done。
    /// 两次 done 会让客户端把"清拼音"和"插字"当成两个操作，光标中间跳一帧。
    #[test]
    fn commit_clears_preedit_and_string_in_one_done() {
        let (mut s, _ti) = setup_text_input();
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        s.keyboard_enter(SURFACE);
        let out = s.text_input_commit("你好");
        let ops: Vec<u16> = out.iter().map(|m| m.opcode).collect();
        assert_eq!(ops, vec![2, 3, 5], "preedit 清零 → commit_string → done");
        assert_eq!(out[0].args[0], Arg::Str(String::new()), "先清掉拼音串");
        assert_eq!(out[1].args[0], Arg::Str("你好".into()));
        assert_eq!(out.iter().filter(|m| m.opcode == 5).count(), 1, "只能一次 done");
    }

    /// 密码框：拼音串**不发**（拼字会把口令变成屏幕上的拼音），
    /// 但上屏照发 —— 否则口令框根本打不进字。
    #[test]
    fn sensitive_content_type_suppresses_preedit_only() {
        let (mut s, _ti) = setup_text_input();
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        s.keyboard_enter(SURFACE);
        s.handle(
            &Message {
                object_id: TI,
                opcode: 5,
                args: vec![Arg::Uint(ti_hint::SENSITIVE), Arg::Uint(0)],
            }
            .encode("uu"),
        )
        .unwrap();
        s.handle(&Message { object_id: TI, opcode: 7, args: vec![] }.encode(""))
            .unwrap();
        assert!(s.text_input_preedit("mima", 4).is_empty(), "敏感框不发拼字");
        assert_eq!(s.text_input_commit("密码").len(), 3, "上屏仍要发");
        assert!(s.text_inputs[&TI].is_sensitive());
    }

    /// 设置项要等 `commit` 才生效：客户端会连改三次再 commit 一次，
    /// 服务端按中间态算候选会看到"拼音没打完就换词"。
    #[test]
    fn settings_take_effect_only_on_commit_and_cursors_are_clamped() {
        let (mut s, _ti) = setup_text_input();
        s.handle(
            &Message {
                object_id: TI,
                opcode: 3,
                // 游标故意越界：按它切字符串会 panic，必须夹回来
                args: vec![Arg::Str("abc".into()), Arg::Uint(0), Arg::Uint(999)],
            }
            .encode("suu"),
        )
        .unwrap();
        assert_eq!(s.text_inputs[&TI].surrounding, None, "commit 前不生效");
        assert!(s.text_inputs[&TI].pending_surrounding.is_some());

        s.handle(&Message { object_id: TI, opcode: 7, args: vec![] }.encode(""))
            .unwrap();
        let (text, begin, end) = s.text_inputs[&TI].surrounding.clone().unwrap();
        assert_eq!((text.as_str(), begin, end), ("abc", 0, 3), "越界游标夹到长度");
        assert_eq!(s.text_inputs[&TI].commits, 1);

        // 光标矩形：负宽高是协议禁止的，夹到 0
        s.handle(
            &Message {
                object_id: TI,
                opcode: 6,
                args: vec![Arg::Int(10), Arg::Int(20), Arg::Int(-5), Arg::Int(-1)],
            }
            .encode("iiii"),
        )
        .unwrap();
        s.handle(&Message { object_id: TI, opcode: 7, args: vec![] }.encode(""))
            .unwrap();
        assert_eq!(s.text_inputs[&TI].cursor_rect, Some([10, 20, 0, 0]));
    }

    /// `disable` 要发 leave 并停止后续事件；再 enable 时重新 enter。
    #[test]
    fn disable_sends_leave_and_stops_events() {
        let (mut s, _ti) = setup_text_input();
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        s.keyboard_enter(SURFACE);
        let out = s
            .handle(&Message { object_id: TI, opcode: 2, args: vec![] }.encode(""))
            .unwrap();
        assert_eq!(out[0].opcode, 1, "leave");
        assert_eq!(out[0].args[0], Arg::Object(SURFACE));
        assert!(!s.text_input_enabled());
        assert!(s.text_input_commit("x").is_empty(), "disable 后不许上屏");
    }

    /// 焦点换到别的 surface：旧对象收 leave、新焦点进 enter —— 两件事都做，
    /// 只做一半会让输入法对着看不见的窗口上屏。
    #[test]
    fn switching_focus_moves_the_text_input_too() {
        let (mut s, _ti) = setup_text_input();
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        s.handle(
            &Message { object_id: COMPOSITOR, opcode: 0, args: vec![Arg::NewId(SURFACE2)] }
                .encode("n"),
        )
        .unwrap();
        s.keyboard_enter(SURFACE);
        let out = s.keyboard_enter(SURFACE2);
        let ti: Vec<_> = out.iter().filter(|m| m.object_id == TI).collect();
        let ops: Vec<u16> = ti.iter().map(|m| m.opcode).collect();
        assert_eq!(ops, vec![1, 5, 0, 5], "leave+done, enter+done：{ti:?}");
        assert_eq!(ti[0].args[0], Arg::Object(SURFACE), "离开的是旧的");
        assert_eq!(ti[2].args[0], Arg::Object(SURFACE2), "进入的是新的");
    }

    /// 退格交给输入法时，删字要**让客户端自己做**（它才知道自己的文本模型）。
    #[test]
    fn delete_surrounding_text_reaches_the_client() {
        let (mut s, _ti) = setup_text_input();
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        s.keyboard_enter(SURFACE);
        let out = s.text_input_delete(1, 0);
        assert_eq!(out[0].opcode, 4, "delete_surrounding_text");
        assert_eq!(out[0].args, vec![Arg::Uint(1), Arg::Uint(0)]);
        assert_eq!(out[1].opcode, 5, "done");
        assert!(s.text_input_delete(0, 0).is_empty(), "删 0 个不发空事件");
    }

    /// `set_text_change_cause` 必须被接住：不接就成了非法 opcode，
    /// 客户端一打字就被断开（GTK 每次输入变化都发它）。
    #[test]
    fn set_text_change_cause_is_accepted() {
        let (mut s, _ti) = setup_text_input();
        let out = s
            .handle(
                &Message { object_id: TI, opcode: 4, args: vec![Arg::Uint(2)] }.encode("u"),
            )
            .unwrap();
        assert!(out.is_empty());
        // 非法 opcode 仍然要报错，别把校验整段删掉
        assert!(s
            .handle(&Message { object_id: TI, opcode: 8, args: vec![] }.encode(""))
            .is_err());
    }

    /// 对象销毁后不再有任何事件（客户端已经把它删了）。
    #[test]
    fn destroying_the_text_input_clears_its_state() {
        let (mut s, _ti) = setup_text_input();
        s.handle(&Message { object_id: TI, opcode: 1, args: vec![] }.encode(""))
            .unwrap();
        s.keyboard_enter(SURFACE);
        s.handle(&Message { object_id: TI, opcode: 0, args: vec![] }.encode(""))
            .unwrap();
        assert!(s.text_inputs.is_empty());
        assert!(!s.text_input_enabled());
        assert!(s.text_input_commit("x").is_empty());
    }
}
