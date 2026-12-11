//! 下发给 Wayland 客户端的 xkb 键位表（`wl_keyboard.keymap`）。
//!
//! ## 为什么必须有它
//!
//! `wl_keyboard.keymap` 有两种格式：
//! - `no_keymap(0)`：让客户端**用自己的** xkb 数据编译键位表；
//! - `XKB_V1(1)`：合成器把一份**自包含**的键位表文本经 fd 送过去。
//!
//! 前者在别的桌面上凑合能用（系统里一定有 `/usr/share/X11/xkb`），
//! 在我们这套系统上不行：客户端是个静态链接的小工具、或者跑在只有 AetherOS
//! 装机目录的环境里时，它手上根本没有 xkb 数据 —— 收到 no_keymap 就等于
//! "按键码没法翻成字符"，打出来的全是默认 pivot。
//!
//! `keymap.xkb` 是 `xkbcomp` 展开后、再用 libxkbcommon 解析并**重新序列化**
//! 得到的结果：展开意味着**文件里不含任何 `include`**（客户端不必去读
//! `/usr/share/X11/xkb`），重新序列化意味着它是 libxkbcommon 亲自吐出来的
//! 文本（能被它自己再解析回去），布局是 `us + pc105 + inet(evdev)`。
//!
//! 生成步骤见 `scripts/gen-wayland-keymap.md`（要在有 xkb-data 与
//! libxkbcommon 的机器上跑；Windows 开发机没有这些工具）。

/// 键位表文本（XKB v1，自包含，约 49 KB）。
///
/// 改动它之前先想清楚：客户端拿到的是**这一段文本**，里面出现 `include`
/// 就等于把解析责任推给了对面。`tests.rs::embedded_keymap_is_self_contained`
/// 会挡住这种改动。
pub const KEYMAP_US: &str = include_str!("keymap.xkb");

/// 把一个只读的键位表送进 memfd，返回可随 `SCM_RIGHTS` 发出去的 fd。
///
/// 为什么是 memfd 而不是临时文件：memfd 没有路径、不计入磁盘配额、
/// 进程退出即释放；临时文件要处理"写完删掉但 fd 还开着"的时序，
/// 而且在只读根分区上根本没有可写目录。
///
/// **写完必须 seek 回 0**：`SCM_RIGHTS` 传的是**同一个打开文件描述**的引用，
/// 偏移是共享的。写完停在末尾再发过去，客户端 `read` 直接读到 EOF，
/// 拿到 0 字节键位表 —— 而且它只会报"keymap 解析失败"，不会说"你把偏移写错了"。
#[cfg(target_os = "linux")]
pub fn memfd(name: &str, bytes: &[u8]) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::fd::{FromRawFd, OwnedFd};

    let cname = std::ffi::CString::new(name).unwrap_or_else(|_| {
        // 名字里带 NUL 是不可能的（调用方给的是常量字面量），
        // 兜一个合法名总比 panic 好：这条路一 panic，整条 Wayland 连接就没了。
        std::ffi::CString::new("aether").unwrap()
    });
    // 用 syscall 而不是 `libc::memfd_create`：后者在 musl / 老 glibc 上不一定有符号，
    // 而 SYS_memfd_create 在两种 Linux 目标上都有。flags=0 = 不带 CLOEXEC，
    // 但本进程不 exec 别的程序，语义上无差别。
    let fd = unsafe { libc::syscall(libc::SYS_memfd_create, cname.as_ptr(), 0u32) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd as i32) };
    file.write_all(bytes)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(OwnedFd::from(file))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 内嵌键位表必须是**自包含**的：出现 `include` 就意味着客户端还得去读
    /// `/usr/share/X11/xkb`，那正是这一版要摆脱的依赖。
    #[test]
    fn embedded_keymap_is_self_contained() {
        assert!(
            KEYMAP_US.starts_with("xkb_keymap"),
            "必须以 xkb_keymap 开头（XKB v1 文本）：{:?}",
            &KEYMAP_US[..KEYMAP_US.len().min(40)]
        );
        assert!(!KEYMAP_US.contains("include \""), "键位表里不该有 include");
        assert!(KEYMAP_US.contains("xkb_symbols"), "至少要有键位段");
        assert!(KEYMAP_US.len() > 10_000, "太小了，八成是把 include 版存进来了");
        assert!(KEYMAP_US.is_ascii(), "XKB v1 文本是 ASCII，混进 UTF-8 说明拼错了");
        assert!(
            KEYMAP_US.ends_with("};\n"),
            "结尾不是 `}};\\n`：要么被截断，要么被换行转换过（CRLF —— 见 .gitattributes）"
        );
        // 字节数就是 `wl_keyboard.keymap` 的 `size`：CRLF 会让它变长，
        // 而客户端拿到的是"变了长"的文件，问题却只会显示成解析失败。
        assert!(
            !KEYMAP_US.contains('\r'),
            "键位表里出现了 CR：检查 Git 的 autocrlf 是否把 LF 换成了 CRLF"
        );
    }

    /// memfd 里必须能**从头**读到完整键位表（Linux-only）。
    ///
    /// 守的是"写完 seek 回 0"那一步：`SCM_RIGHTS` 传的是同一个打开文件描述的
    /// 引用，偏移是共享的，忘了 seek 客户端就只读到 EOF（0 字节）。
    #[cfg(target_os = "linux")]
    #[test]
    fn memfd_rewinds_to_zero_before_handoff() {
        use std::io::Read as _;
        let fd = super::memfd("aether-keymap-test", KEYMAP_US.as_bytes()).unwrap();
        let mut file = std::fs::File::from(fd);
        let mut got = String::new();
        file.read_to_string(&mut got).unwrap();
        assert_eq!(got.len(), KEYMAP_US.len(), "读到的长度必须与内嵌文本一致");
        assert!(got.starts_with("xkb_keymap"));
    }
}
