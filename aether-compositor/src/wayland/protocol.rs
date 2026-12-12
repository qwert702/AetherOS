//! Wayland 协议定义：接口、方法、请求签名（纯数据）。
//!
//! 签名是**线协议的参数布局**（类型字符见 `wire` 模块）：
//! `i`=int `u`=uint `f`=fixed `s`=string `o`=object `n`=new_id `a`=array `h`=fd
//!
//! **这些定义必须与官方 wayland.xml 一致** —— 它们是线协议的契约：
//! 服务端按这里的签名解析客户端消息，客户端按它构造消息。写错一个字符，
//! 两端就会互相读出垃圾，而且往往只是"看起来能跑、值是错的"。
//! 所以每个接口的 `requests` 数组都配了 opcode 索引测试 ——
//! opcode 是协议定义的常量，不能按"加了一个方法"顺手推。

/// 一个接口的请求与事件表。数组索引即 opcode。
pub struct Interface {
    pub name: &'static str,
    pub version: u32,
    /// (请求名, 签名)。**索引即 opcode**（客户端 → 服务端）。
    pub requests: &'static [(&'static str, &'static str)],
    /// (事件名, 签名)。**索引即 opcode**（服务端 → 客户端）。
    ///
    /// 必须与 `requests` 分开：编码事件时要用**事件**签名打包，
    /// 拿请求签名去编码会打出格式错误的字节 —— 客户端解析时直接崩，
    /// 而服务端这边一点异常都看不到。
    pub events: &'static [(&'static str, &'static str)],
}

impl Interface {
    /// opcode → 请求签名。
    pub fn signature_of(&self, opcode: u16) -> Option<&'static str> {
        self.requests.get(opcode as usize).map(|(_, sig)| *sig)
    }

    pub fn request_of(&self, opcode: u16) -> Option<&'static str> {
        self.requests.get(opcode as usize).map(|(name, _)| *name)
    }

    /// opcode → 事件签名。
    pub fn event_signature_of(&self, opcode: u16) -> Option<&'static str> {
        self.events.get(opcode as usize).map(|(_, sig)| *sig)
    }

    pub fn event_of(&self, opcode: u16) -> Option<&'static str> {
        self.events.get(opcode as usize).map(|(name, _)| *name)
    }
}

// ---- 核心协议（wayland.xml）----

pub const WL_DISPLAY: Interface = Interface {
    name: "wl_display",
    version: 1,
    requests: &[("sync", "n"), ("get_registry", "n")],
    events: &[("error", "ous"), ("delete_id", "u")],
};

pub const WL_REGISTRY: Interface = Interface {
    name: "wl_registry",
    version: 1,
    requests: &[("bind", "usun")],
    events: &[("global", "usu"), ("global_remove", "u")],
};

/// `wl_callback` 只有事件（done），没有请求。
pub const WL_CALLBACK: Interface = Interface {
    name: "wl_callback",
    version: 1,
    requests: &[],
    events: &[("done", "u")],
};

pub const WL_COMPOSITOR: Interface = Interface {
    name: "wl_compositor",
    version: 4,
    requests: &[("create_surface", "n"), ("create_region", "n")],
    events: &[],
};

pub const WL_SURFACE: Interface = Interface {
    name: "wl_surface",
    version: 4,
    requests: &[
        ("destroy", ""),
        ("attach", "oii"),
        ("damage", "iiii"),
        ("frame", "n"),
        ("set_opaque_region", "o"),
        ("set_input_region", "o"),
        ("commit", ""),
        ("set_buffer_transform", "i"),
        ("set_buffer_scale", "i"),
        ("damage_buffer", "iiii"),
    ],
    events: &[("enter", "o"), ("leave", "o")],
};

pub const WL_SHM: Interface = Interface {
    name: "wl_shm",
    version: 1,
    // new_id **也在签名里**（"nhi"）—— spike 初版写成 "hi"，create_pool 时
    // 参数个数对不上直接触发 encode 的 debug_assert。这就是协议定义要逐条
    // 对照 wayland.xml 的原因
    requests: &[("create_pool", "nhi")],
    events: &[("format", "u")],
};

pub const WL_SHM_POOL: Interface = Interface {
    name: "wl_shm_pool",
    version: 1,
    requests: &[("create_buffer", "niiiiu"), ("destroy", ""), ("resize", "i")],
    events: &[],
};

pub const WL_BUFFER: Interface = Interface {
    name: "wl_buffer",
    version: 1,
    requests: &[("destroy", "")],
    events: &[("release", "")],
};

pub const WL_REGION: Interface = Interface {
    name: "wl_region",
    version: 1,
    requests: &[("destroy", ""), ("add", "iiii"), ("subtract", "iiii")],
    events: &[],
};

// ---- xdg-shell（稳定版，v1）----

pub const XDG_WM_BASE: Interface = Interface {
    name: "xdg_wm_base",
    version: 1,
    requests: &[
        ("destroy", ""),
        ("create_positioner", "n"),
        ("get_xdg_surface", "no"),
    ],
    events: &[("ping", "u")],
};

pub const XDG_SURFACE: Interface = Interface {
    name: "xdg_surface",
    version: 1,
    requests: &[
        ("destroy", ""),
        ("get_toplevel", "n"),
        ("get_popup", "nnoo"),
        ("set_window_geometry", "iiii"),
        ("ack_configure", "u"),
    ],
    events: &[("configure", "u")],
};

pub const XDG_TOPLEVEL: Interface = Interface {
    name: "xdg_toplevel",
    version: 1,
    requests: &[
        ("destroy", ""),
        ("set_parent", "o"),
        ("set_title", "s"),
        ("set_app_id", "s"),
        ("show_window_menu", "oii"),
        ("move", "ou"),
        ("resize", "ouu"),
        ("set_max_size", "ii"),
        ("set_min_size", "ii"),
        ("set_maximized", ""),
        ("unset_maximized", ""),
        ("set_fullscreen", "o"),
        ("unset_fullscreen", ""),
        ("set_minimized", ""),
    ],
    events: &[("configure", "iia"), ("close", "")],
};

// ---- 输入：wl_seat / wl_pointer（2026-12-04，A2 后续）----

/// `wl_seat`。**advertise v4 而不是 v5**，这是刻意的：
///
/// `wl_pointer.frame` 是 v5 加的，v5 起每个指针事件都要用 frame 包一层
/// （客户端按 frame 提交状态）。我们一次只发一两个事件，没有"一帧"的概念，
/// 报 v5 却不发 frame 会让客户端卡在"等这一帧结束"。v4 是最后一版
/// "逐事件即生效"的语义，正好匹配当前实现。
///
/// `release` 也是 v5 才有的请求，所以 v4 的 requests 只有三个 —— 列上去反而
/// 会让客户端在 v4 上调到不存在的 opcode。
pub const WL_SEAT: Interface = Interface {
    name: "wl_seat",
    version: 4,
    requests: &[("get_pointer", "n"), ("get_keyboard", "n"), ("get_touch", "n")],
    events: &[("capabilities", "u"), ("name", "s")],
};

/// `wl_pointer` v4。事件签名里的 `f` 是 24.8 定点（屏幕/窗口坐标）。
///
/// `set_cursor` 的第二个参数是**可空对象**（`?o`）：0 表示"服务端不管光标"。
/// 线协议里可空对象与普通对象编码一致，所以签名写 `o`，由实现判断 0。
pub const WL_POINTER: Interface = Interface {
    name: "wl_pointer",
    version: 4,
    requests: &[("set_cursor", "uoii")],
    events: &[
        ("enter", "uoff"),
        ("leave", "uo"),
        ("motion", "uff"),
        ("button", "uuuu"),
        ("axis", "uuf"),
    ],
};

/// 服务端要 advertise 给客户端的全局对象：`(接口定义, 全局名, 版本)`。
///
/// **没有 `wl_output`** —— 多显示器仍不做（见 mod 头注释）。
/// `wl_seat` 从 2026-12-04 起提供，capabilities 报 `POINTER | KEYBOARD`。
///
/// **新全局只能往后加**：global name 由下标决定（`Session::new` 里 `i + 1`），
/// 插在中间会让已有客户端的 name 全部漂移 —— 而 name 是用来 bind 的，
/// 漂了就是"bind 了别的接口"。所以 `zwp_text_input_manager_v3` 排在最后。
pub const GLOBALS: &[(&Interface, &str, u32)] = &[
    (&WL_COMPOSITOR, "wl_compositor", 4),
    (&WL_SHM, "wl_shm", 1),
    (&XDG_WM_BASE, "xdg_wm_base", 1),
    (&WL_SEAT, "wl_seat", 4),
    (&ZWP_TEXT_INPUT_MANAGER_V3, "zwp_text_input_manager_v3", 1),
];

/// `wl_keyboard` v4 —— **只定义、不 advertise**。
///
/// 键盘需要一条 `keymap` 事件把 xkb 键位表用 memfd 送进客户端，而 socket 层
/// 目前只写字节、不发 `SCM_RIGHTS`（见 `server` 头注释）。所以 capabilities
/// 里不报 KEYBOARD，这个接口只是为了让 `get_keyboard` 拿到的对象有一个
/// 合法的类型名（否则客户端一调就是"服务端未实现接口"并断连）。
pub const WL_KEYBOARD: Interface = Interface {
    name: "wl_keyboard",
    version: 4,
    requests: &[("release", "")],
    events: &[
        ("keymap", "uhu"),
        ("enter", "uoa"),
        ("leave", "uo"),
        ("key", "uuuu"),
        ("modifiers", "uuuuu"),
        ("repeat_info", "ii"),
    ],
};

/// `wl_seat.capabilities` 的位。
pub mod seat_cap {
    pub const POINTER: u32 = 1;
    pub const KEYBOARD: u32 = 2;
    pub const TOUCH: u32 = 4;
}

// ---- 输入法：zwp_text_input_v3（2026-12-12）----
//
// 为什么是 v3 而不是 v1：v1 的 IME 模型是"服务端替客户端上屏"（`commit_string`
// 之外还有按键重定向等一套），v3 才是现在各家 toolkit 通用的一套 ——
// "客户端告诉服务端光标周围有什么，服务端告诉客户端拼音串与上屏文本，
// 客户端自己决定怎么插进自己的文本里"。GTK/Qt/Chromium 都实现 v3。
//
// **两种角色要分清**：我们这个合成器既是"服务端"（对第三方客户端），
// 又内置了输入法引擎（`ime.rs`，拼音 → 候选词）。协议只是通道，
// 引擎仍是自己的 —— 没有 `zwp_input_method_v2` / 外部 fcitx 那一层。

/// `zwp_text_input_manager_v3`：一个全局，客户端 bind 后按 seat 取一个对象。
pub const ZWP_TEXT_INPUT_MANAGER_V3: Interface = Interface {
    name: "zwp_text_input_manager_v3",
    version: 1,
    requests: &[("destroy", ""), ("get_text_input", "no")],
    events: &[],
};

/// 一个客户端连接上某个 `wl_seat` 的文本输入通道。
///
/// **请求里的 `commit` 不是"提交文本"**，而是"把上面这一串设置生效"——
/// 协议用一次 commit 把 `set_surrounding_text` / `set_content_type` 等
/// 攒成一批，服务端在此之前不该读它们。把 commit 当成"上屏"是最容易
/// 写错的语义（上屏是**事件** `commit_string`）。
pub const ZWP_TEXT_INPUT_V3: Interface = Interface {
    name: "zwp_text_input_v3",
    version: 1,
    requests: &[
        ("destroy", ""),
        ("enable", ""),
        ("disable", ""),
        ("set_surrounding_text", "suu"),
        ("set_text_change_cause", "u"),
        ("set_content_type", "uu"),
        ("set_cursor_rectangle", "iiii"),
        ("commit", ""),
    ],
    events: &[
        ("enter", "o"),
        ("leave", "o"),
        ("preedit_string", "suu"),
        ("commit_string", "s"),
        ("delete_surrounding_text", "uu"),
        ("done", "u"),
    ],
};

/// `zwp_text_input_v3.set_content_type` 的 hint 位（ISO/IEC 9995 风格）。
pub mod ti_hint {
    /// 密码框：客户端在提示"这里的内容不要进输入法的学习/联想"。
    pub const SENSITIVE: u32 = 1 << 6;
}

/// `zwp_text_input_v3.set_content_type` 的 purpose 值。
pub mod ti_purpose {
    pub const NORMAL: u32 = 0;
    pub const PASSWORD: u32 = 8;
}

/// `wl_pointer.button` 的按键号：Linux input 事件的 `BTN_LEFT/MIDDLE/RIGHT`。
pub mod btn {
    pub const LEFT: u32 = 0x110;
    pub const RIGHT: u32 = 0x111;
    pub const MIDDLE: u32 = 0x112;
}

/// xkb 的修饰键索引（`wl_keyboard.modifiers` 的位就是这些索引）。
///
/// **这些数字不是随便定的**：它们来自 xkb 的"标准键位表"（evdev 默认规则），
/// 客户端拿到 `depressed` 位图后按同样的索引去查自己的修饰表。改成别的值，
/// Shift 就会被客户端理解成 CapsLock。
pub mod mod_index {
    pub const SHIFT: u32 = 1 << 0;
    pub const LOCK: u32 = 1 << 1;
    pub const CONTROL: u32 = 1 << 2;
    pub const MOD1: u32 = 1 << 3; // Alt
    pub const MOD4: u32 = 1 << 6; // Super
}

/// 把 evdev keycode 映射成它对应的修饰位（不是修饰键就是 0）。
pub fn mods_bit(code: u16) -> u32 {
    match code {
        42 | 54 => mod_index::SHIFT,     // LEFTSHIFT / RIGHTSHIFT
        58 => mod_index::LOCK,           // CAPSLOCK（另按"锁存"处理）
        29 | 97 => mod_index::CONTROL,   // LEFTCTRL / RIGHTCTRL
        56 | 100 => mod_index::MOD1,     // LEFTALT / RIGHTALT
        125 | 126 => mod_index::MOD4,    // LEFTMETA / RIGHTMETA
        _ => 0,
    }
}

/// evdev 的 `KEY_CAPSLOCK` —— `mods_bit` 之外唯一需要额外动作的键。
pub const KEY_CAPSLOCK: u16 = 58;

#[cfg(test)]
mod tests {
    use super::*;

    /// opcode 是协议常量。**索引即 opcode** 这个约定本身要测 ——
    /// 如果有人在数组中间插了一个方法，后面所有的 opcode 全部偏移，
    /// 客户端会调用到完全不同的方法上（而且没有报错）。
    #[test]
    fn opcodes_are_stable() {
        assert_eq!(WL_DISPLAY.request_of(0), Some("sync"));
        assert_eq!(WL_DISPLAY.request_of(1), Some("get_registry"));
        assert_eq!(WL_DISPLAY.request_of(2), None, "wl_display 只有 2 个请求");

        assert_eq!(WL_SURFACE.request_of(6), Some("commit"), "commit 必须是 opcode 6");
        assert_eq!(WL_SURFACE.request_of(1), Some("attach"));
        assert_eq!(WL_SHM.request_of(0), Some("create_pool"));
        assert_eq!(XDG_SURFACE.request_of(1), Some("get_toplevel"));
        assert_eq!(XDG_TOPLEVEL.request_of(2), Some("set_title"));
    }

    #[test]
    fn signatures_match_official_protocol() {
        // 与 wayland.xml 逐条对照。这里钉住最容易记错的几个：
        assert_eq!(WL_DISPLAY.signature_of(0), Some("n"), "sync 的参数是 new_id");
        assert_eq!(WL_REGISTRY.signature_of(0), Some("usun"), "bind: name/interface/version/new_id");
        // new_id 在签名里占一个位置 —— 初版漏了它（写成 "hi"/"iiiiu"）
        assert_eq!(WL_SHM.signature_of(0), Some("nhi"), "create_pool: new_id + fd + size");
        assert_eq!(
            WL_SHM_POOL.signature_of(0),
            Some("niiiiu"),
            "create_buffer: new_id + offset/w/h/stride/format"
        );
        assert_eq!(XDG_WM_BASE.signature_of(2), Some("no"), "get_xdg_surface: new_id + surface");
        assert_eq!(XDG_SURFACE.signature_of(4), Some("u"), "ack_configure: serial");
        assert_eq!(XDG_TOPLEVEL.signature_of(2), Some("s"), "set_title: string");
    }

    /// 签名里不能有未知类型字符 —— 写错的话 `decode` 会直接拒绝。
    #[test]
    fn all_signatures_use_known_type_chars() {
        let all = [
            &WL_DISPLAY, &WL_REGISTRY, &WL_CALLBACK, &WL_COMPOSITOR, &WL_SURFACE,
            &WL_SHM, &WL_SHM_POOL, &WL_BUFFER, &WL_REGION,
            &XDG_WM_BASE, &XDG_SURFACE, &XDG_TOPLEVEL,
            &WL_SEAT, &WL_POINTER, &WL_KEYBOARD,
            &ZWP_TEXT_INPUT_MANAGER_V3, &ZWP_TEXT_INPUT_V3,
        ];
        for iface in all {
            for (name, sig) in iface.requests.iter().chain(iface.events) {
                for c in sig.chars() {
                    assert!(
                        "iufsonah".contains(c),
                        "{}.{} 的签名 {sig:?} 含未知类型 {c:?}",
                        iface.name,
                        name
                    );
                }
            }
        }
    }

    /// 全局按顺序 advertise；`wl_seat` 排在最后是刻意的 ——
    /// global name 由下标决定，插在中间会让已有 name 全部漂移。
    #[test]
    fn globals_are_the_expected_five() {
        let names: Vec<&str> = GLOBALS.iter().map(|(_, n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "wl_compositor",
                "wl_shm",
                "xdg_wm_base",
                "wl_seat",
                "zwp_text_input_manager_v3"
            ],
            "新全局只能往后加：global name 是下标"
        );
        // 多显示器仍不做：要 wl_output 的客户端拿到"全局不存在"
        assert!(!names.contains(&"wl_output"));
    }

    /// 输入法协议的 opcode 与签名：**逐条对照官方 XML**。
    ///
    /// `set_surrounding_text` 的两个游标是 `uint`（不是 int）——
    /// 写成 `sii` 会在 wire 层被当成 int 解析，负数游标能通过校验，
    /// 之后按字节切片就会 panic。
    #[test]
    fn text_input_v3_matches_the_official_protocol() {
        assert_eq!(ZWP_TEXT_INPUT_MANAGER_V3.request_of(0), Some("destroy"));
        assert_eq!(ZWP_TEXT_INPUT_MANAGER_V3.request_of(1), Some("get_text_input"));
        assert_eq!(ZWP_TEXT_INPUT_MANAGER_V3.signature_of(1), Some("no"), "new_id + seat");

        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(1), Some("enable"));
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(2), Some("disable"));
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(3), Some("set_surrounding_text"));
        assert_eq!(ZWP_TEXT_INPUT_V3.signature_of(3), Some("suu"), "文本 + 两个 uint 游标");
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(4), Some("set_text_change_cause"));
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(5), Some("set_content_type"));
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(6), Some("set_cursor_rectangle"));
        assert_eq!(ZWP_TEXT_INPUT_V3.signature_of(6), Some("iiii"));
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(7), Some("commit"));
        assert_eq!(ZWP_TEXT_INPUT_V3.request_of(8), None, "v3 只有 8 个请求");

        assert_eq!(ZWP_TEXT_INPUT_V3.event_of(0), Some("enter"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_of(1), Some("leave"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_of(2), Some("preedit_string"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_signature_of(2), Some("suu"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_signature_of(3), Some("s"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_signature_of(4), Some("uu"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_of(5), Some("done"));
        assert_eq!(ZWP_TEXT_INPUT_V3.event_of(6), None);
    }

    /// 输入相关的 opcode 同样不能漂。`set_cursor` 必须是 0、
    /// `enter` 必须是 0 —— 客户端按官方表发请求，错位不会报错，只会行为诡异。
    #[test]
    fn seat_and_pointer_opcodes_are_stable() {
        assert_eq!(WL_SEAT.request_of(0), Some("get_pointer"));
        assert_eq!(WL_SEAT.request_of(1), Some("get_keyboard"));
        assert_eq!(WL_SEAT.event_of(0), Some("capabilities"));
        assert_eq!(WL_SEAT.event_of(1), Some("name"));

        assert_eq!(WL_POINTER.request_of(0), Some("set_cursor"));
        assert_eq!(WL_POINTER.request_of(1), None, "v4 的 wl_pointer 只有 set_cursor");
        assert_eq!(WL_POINTER.event_of(0), Some("enter"));
        assert_eq!(WL_POINTER.event_of(1), Some("leave"));
        assert_eq!(WL_POINTER.event_of(2), Some("motion"));
        assert_eq!(WL_POINTER.event_of(3), Some("button"));
        assert_eq!(WL_POINTER.event_of(4), Some("axis"));
        assert_eq!(WL_POINTER.event_of(5), None, "frame 是 v5，v4 不该有");
    }

    /// v4 是刻意的选择：v5 的 pointer 必须发 `frame`，而当前实现没有"帧"概念。
    #[test]
    fn seat_version_stays_below_frame_semantics() {
        assert_eq!(WL_SEAT.version, 4);
        assert_eq!(WL_POINTER.version, 4);
    }

    /// advertise 的版本不能超过接口定义的版本（客户端会按 advertise 的版本 bind）。
    #[test]
    fn global_versions_do_not_exceed_interface_versions() {
        for (iface, _, ver) in GLOBALS {
            assert!(ver <= &iface.version, "{} advertise 了高于定义的版本", iface.name);
        }
    }
}
