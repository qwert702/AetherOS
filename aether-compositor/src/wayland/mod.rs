//! Wayland 协议实现（3.1 spike）。
//!
//! **路线：自研 `wl_display` 子集，而不是 smithay。**
//!
//! 理由（详见 `docs/报告/第三阶段决策（PHASE3-DECISION）-2026-09-28.md` §1.2）：
//! - **避开 Mesa 交叉编译到 musl 静态**这个最大的坑（smithay 通常要 EGL/GBM）
//! - 可直接复用现有的 **evdev 输入层**（`input.rs`）—— 不需要 libinput/seatd
//!
//! **范围刻意划小**（否则会变无底洞）：
//!
//! | 做 | 不做 |
//! |---|---|
//! | `wl_display` / `wl_registry` / `wl_callback` | `wl_output`（多显示器）、`wl_touch` |
//! | `wl_compositor` / `wl_surface` / `wl_region` | `wl_output`（多显示器） |
//! | `wl_shm` / `wl_shm_pool` / `wl_buffer` | `wl_subsurface`、多缓冲协议扩展 |
//! | `xdg_wm_base` / `xdg_surface` / `xdg_toplevel` | 装饰、popup、layer-shell |
//! | `wl_seat` / `wl_pointer`（2026-12-04：进/离开/移动/按键/滚轮） | `zwp_input_method_v2`（外部输入法进程） |
//! | `wl_keyboard`（2026-12-05：keymap/enter/leave/key/modifiers；2026-12-11：真键位表） | 输入法候选框跟随光标（只上屏与拼音，不管摆位） |
//! | `zwp_text_input_manager_v3` / `zwp_text_input_v3`（2026-12-12：拼音串/上屏/删字/密码框） | `zwp_text_input_v1/v2`（老 toolkit 才用） |
//!
//! spike 的验收只有一条：**一个 `wl_shm` 客户端能画出一块矩形并 map 成顶层窗口。**
//! 输入分两步补：2026-12-04 指针（`wl_seat` 声明 `POINTER`，客户端收到
//! enter/leave/motion/button/axis，「能看到」变成「能点」）；2026-12-05 键盘
//! （声明 `POINTER | KEYBOARD`，之后 enter/leave/key/modifiers —— 「能点」变成「能打字」）；
//! 2026-12-11 `keymap` 从 `format=0` 换成 `format=1 + memfd`（内嵌自包含键位表，
//! 见 [`keymap`]）—— 客户端不必自带 xkb 数据也能把键码翻成字符。
//! 2026-12-12 `zwp_text_input_v3`：中文可以打进第三方客户端（拼音串走
//! `preedit_string`、上屏走 `commit_string`，密码框按 `content_type` 不回显拼音）。
//!
//! 分层：
//!
//! ```text
//! wire     ← 消息编解码（纯逻辑，可单测）
//! object   ← 对象表（纯逻辑，可单测）
//! protocol ← 接口与签名定义（纯数据）
//! keymap   ← 内嵌 xkb 键位表 + memfd（Linux）
//! server   ← socket 与生命周期（Linux-only）
//! ```

//! spike 阶段：接口先落地，接线在 W2–W4（所以现在整体是 dead_code）。
//! 用 `allow(dead_code)` 而不是删掉未用的项 —— 它们是**协议实现的一部分**，
//! 删了还得照着协议再写一遍。
#![allow(dead_code)]

pub mod fd;
pub mod keymap;
pub mod object;
pub mod protocol;
pub mod server;
pub mod session;
pub mod shm;
pub mod wire;
