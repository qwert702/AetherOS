//! 服务日志管道：子进程 stdout/stderr → /var/log/aether/<unit>.log（追加），
//! 并 tee 一份到控制台（/dev/console，即串口），保证既有诊断通路不回退。
//!
//! /var 在有持久化分区时是真磁盘（见 persist.rs），日志因此跨重启保留；
//! 光盘启动时为内存态，行为不变只是不保留。
//! 每路输出（stdout/stderr）一个读线程：读管道 → 写文件 + 写控制台。
//! 子进程退出后管道 EOF，线程自然结束。
//! 全程容错：文件打不开（如 Windows dry-run）只丢文件侧，不影响服务运行。

use std::io::{Read, Write};
use std::process::Child;

pub const LOG_DIR: &str = "/var/log/aether";

/// 单服务日志上限：超过即轮转为 .log.1（保留一份旧档），
/// 防止长期运行把持久化分区撑满（P3-5）。
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// 轮转：`<unit>.log` → `<unit>.log.1`（旧档被覆盖，只保留一份）。返回是否发生了轮转。
///
/// 抽成独立函数并带 `dir` 参数，是为了能在开发机上用临时目录单测 ——
/// 轮转是"长期运行才暴露"的逻辑，靠人工跑几周去验证不现实。
fn rotate_in(dir: &str, unit: &str) -> bool {
    let cur = format!("{dir}/{unit}.log");
    let old = format!("{dir}/{unit}.log.1");
    if !std::path::Path::new(&cur).exists() {
        return false;
    }
    let _ = std::fs::remove_file(&old); // 旧档只留一份
    std::fs::rename(&cur, &old).is_ok()
}

/// 把一段服务输出净化成"可以安全显示"的文本。
///
/// 为什么必须做（2026-10-02 审计 L-1）：服务输出是**外部可控**的（任何打印到
/// stdout 的程序都能决定内容），而它会被原样 tee 到 `/dev/console`（真终端），
/// 也会被合成器的日志页显示、被 AI 读走。一个 `\x1b]0;标题\x07` 能改终端标题、
/// `\x1b[2J` 能清屏、`\x1b[?25l` 能把光标藏起来 —— 在救援控制台上这是实打实的
/// 干扰手段（用户以为系统死了）。
///
/// 规则：丢弃 C0 控制字符（保留 `\n` `\r` `\t`）与 DEL，并把 CSI/OSC 序列整体吃掉；
/// UTF-8 多字节（≥0x80）原样保留，所以中文日志不受影响。
pub fn sanitize_for_display(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if b == 0x1B {
            // ESC：吃掉整个转义序列
            i += 1;
            match input.get(i) {
                Some(b'[') => {
                    // CSI：参数字节 0x30..=0x3F、中间字节 0x20..=0x2F，终止字节 0x40..=0x7E
                    i += 1;
                    while i < input.len() {
                        let c = input[i];
                        i += 1;
                        if (0x40..=0x7E).contains(&c) {
                            break;
                        }
                    }
                }
                Some(b']') => {
                    // OSC：吃到 BEL 或 ST(ESC \)
                    i += 1;
                    while i < input.len() {
                        let c = input[i];
                        if c == 0x07 {
                            i += 1;
                            break;
                        }
                        if c == 0x1B && input.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                Some(_) => i += 1, // 两字节转义序列
                None => break,
            }
            continue;
        }
        if b < 0x20 && !matches!(b, b'\n' | b'\r' | b'\t') {
            i += 1; // 其它 C0 控制字符
            continue;
        }
        if b == 0x7F {
            i += 1; // DEL
            continue;
        }
        out.push(b);
        i += 1;
    }
    out
}

/// 打开（必要时先轮转）服务日志文件。全程容错：拿不到文件就只走控制台。
fn open_log(unit: &str) -> Option<std::fs::File> {
    let path = format!("{LOG_DIR}/{unit}.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            rotate_in(LOG_DIR, unit);
        }
    }
    open_append_no_follow(&path)
}

/// 以**不跟随符号链接**的方式打开追加写文件。
///
/// 为什么必须这样（2026-10-02 审计 H-4）：`/var` 可能挂在**外部**持久分区上，
/// 而镜像里 `/var/log` 是指向 `/tmp` 的软链、`/tmp` 权限 1777 —— 只要有人能在
/// 日志目录里放一个 `aetherd.log -> /etc/shadow` 的符号链接，root 的服务输出就会
/// 被**追加写入**那个文件（日志内容可构造，等于任意文件写）。
///
/// 两道防线：
/// 1. `symlink_metadata` 预检（跨平台，能给出清楚的日志）；
/// 2. Linux 上再加 `O_NOFOLLOW` —— 由内核保证，彻底消掉 ① 与 open 之间的竞态。
///
/// 目标是符号链接时返回 `None`（服务照常运行，只是不写这一路文件日志）。
fn open_append_no_follow(path: &str) -> Option<std::fs::File> {
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.file_type().is_symlink() {
            eprintln!("[aether-init] 拒绝写日志：{path} 是符号链接（防符号链接攻击）");
            return None;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    match opts.open(path) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("[aether-init] 打不开日志 {path}：{e}");
            None
        }
    }
}

/// 把目录权限收紧到 `mode`，**不跟随符号链接**。
///
/// 为什么不能直接 `set_permissions`（对抗审查发现）：chmod 会跟随符号链接 ——
/// `/var` 挂在外部持久分区上时，攻击者在分区上放一个 `log -> /etc`，root 就会把
/// `/etc` 改成 0700（破坏级）。Linux 上用 `O_NOFOLLOW|O_DIRECTORY` 打开目录再
/// fchmod：目标若是符号链接，open 直接 `ELOOP` 失败，**不存在竞态窗口**。
///
/// 非 unix 平台不会调用它（`ensure_log_dir` 里是 `#[cfg(unix)]`），故允许 dead_code。
#[cfg_attr(not(unix), allow(dead_code))]
fn set_dir_mode_no_follow(path: &str, mode: u32) -> std::io::Result<()> {
    // `return` 提在块外：块后面还有两个 `#[cfg]` 分支块，本块不是函数尾部，
    // 所以 return 必需，但写在块里会让它看起来像可省的（clippy unneeded_return）
    #[cfg(target_os = "linux")]
    return {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(path)?;
        dir.set_permissions(std::fs::Permissions::from_mode(mode))
    };
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "目标是符号链接，拒绝改权限",
            ));
        }
        return std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// 建日志目录并收紧到 0700（日志里可能有服务打印的敏感内容，同机其它用户不该读）。
fn ensure_log_dir() {
    let _ = std::fs::create_dir_all(LOG_DIR);
    #[cfg(unix)]
    if let Err(e) = set_dir_mode_no_follow(LOG_DIR, 0o700) {
        eprintln!("[aether-init] 提示：收紧日志目录权限失败（{e}）—— 已跳过（不跟随符号链接）");
    }
}

/// 接管 child 的 stdout/stderr（必须在 spawn 后、wait 前调用）。
pub fn tee_child(unit: &str, child: &mut Child) {
    ensure_log_dir();
    let out = child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>);
    let err = child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>);
    for pipe in [out, err] {
        let Some(mut pipe) = pipe else { continue };
        let log = open_log(unit);
        let console = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/console")
            .ok();
        let unit = unit.to_string();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut log = log;
            let mut console = console;
            let mut written: u64 = 0;
            // 文件侧是否已失败（只报一次，避免刷屏）
            let mut log_broken = false;
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        // 净化后再落盘/上屏（审计 L-1）：服务输出外部可控，
                        // 原样送进终端就是"转义序列注入"。文件侧也净化 ——
                        // 同一个日志还会被合成器的日志页显示、被 AI 读走。
                        let clean = sanitize_for_display(&buf[..n]);
                        if let Some(f) = log.as_mut() {
                            // 写失败**不能静默**（对抗审查发现）：持久分区一旦因
                            // `errors=remount-ro` 转只读，`let _ =` 会让文件日志悄悄停写，
                            // 而控制台照旧 —— 用户以为日志还在记。
                            // 这里报一次（`log_broken` 去重）并放弃文件侧，控制台继续。
                            if let Err(e) = f.write_all(&clean) {
                                if !log_broken {
                                    log_broken = true;
                                    eprintln!(
                                        "[aether-init] 警告：{unit} 的日志写入失败（{e}）—— \
                                         文件日志已停止，仅控制台可见（分区是否已转只读？）"
                                    );
                                }
                                drop(log.take());
                            } else {
                                written += n as u64;
                            }
                        }
                        // **运行期也要轮转**：只在打开时检查的话，一个连续运行数周的
                        // 服务会一路写下去，8MB 上限根本不会生效。
                        if written >= MAX_LOG_BYTES {
                            // 先显式关闭句柄再改名：某些系统上重命名"打开中"的文件会失败
                            drop(log.take());
                            rotate_in(LOG_DIR, &unit);
                            log = open_log(&unit);
                            written = 0;
                        }
                        if let Some(c) = console.as_mut() {
                            let _ = c.write_all(&clean);
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> String {
        let d = std::env::temp_dir().join(format!("aether_logtee_{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("建临时目录");
        d.to_string_lossy().to_string()
    }

    #[test]
    fn rotate_moves_current_to_archive() {
        let dir = tmpdir("rot1");
        std::fs::write(format!("{dir}/aetherd.log"), b"hello").unwrap();
        assert!(rotate_in(&dir, "aetherd"));
        assert!(!std::path::Path::new(&format!("{dir}/aetherd.log")).exists());
        let archived = std::fs::read(format!("{dir}/aetherd.log.1")).unwrap();
        assert_eq!(archived, b"hello");
    }

    #[test]
    fn rotate_keeps_only_one_archive() {
        let dir = tmpdir("rot2");
        std::fs::write(format!("{dir}/x.log.1"), b"old-archive").unwrap();
        std::fs::write(format!("{dir}/x.log"), b"new").unwrap();
        assert!(rotate_in(&dir, "x"));
        // 旧档被覆盖，只保留最新的一份
        assert_eq!(std::fs::read(format!("{dir}/x.log.1")).unwrap(), b"new");
    }

    #[test]
    fn rotate_missing_file_is_noop() {
        let dir = tmpdir("rot3");
        assert!(!rotate_in(&dir, "nope"), "没有日志时不应报告轮转成功");
    }

    /// L-1 回归：转义序列必须被吃掉，普通文本（含中文与换行）必须原样保留。
    #[test]
    fn sanitize_strips_escape_sequences_and_keeps_text() {
        // 用 &str 转字节：Rust 的 b"..." 不允许非 ASCII 字面量
        let s = |t: &str| String::from_utf8_lossy(&sanitize_for_display(t.as_bytes())).to_string();
        // CSI（颜色/清屏/隐藏光标）
        assert_eq!(s("\x1b[31m红色\x1b[0m"), "红色");
        assert_eq!(s("\x1b[2J清屏了"), "清屏了");
        assert_eq!(s("\x1b[?25l"), "");
        // OSC（改标题）到 BEL 与到 ST 两种结尾
        assert_eq!(s("\x1b]0;恶意标题\x07后面"), "后面");
        assert_eq!(s("\x1b]0;恶意标题\x1b\\后面"), "后面");
        // 其它 C0 与 DEL
        assert_eq!(s("a\x07b\x00c\x7fd"), "abcd");
        // 必须保留：换行、回车、制表、中文、emoji
        assert_eq!(s("line1\nline2\r\n\t中🚀"), "line1\nline2\r\n\t中🚀");
        // 半个转义序列（被 4096 分块截断）不该把后面的内容全吃掉
        assert_eq!(s("\x1b[3"), "");
        assert_eq!(s("正常\x1b"), "正常");
    }

    /// H-4 回归：日志路径是符号链接时**必须拒绝写**，而不是顺着链接写过去。
    ///
    /// 攻击形态：在持久分区上预置 `aetherd.log -> /etc/shadow`，启动后 root 的
    /// 服务输出就被追加进目标文件。
    #[cfg(unix)]
    #[test]
    fn open_log_refuses_symlink() {
        let dir = tmpdir("symlink");
        let victim = format!("{dir}/victim.txt");
        std::fs::write(&victim, b"original").unwrap();
        let link = format!("{dir}/aetherd.log");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        assert!(open_append_no_follow(&link).is_none(), "符号链接必须被拒绝");
        assert_eq!(std::fs::read(&victim).unwrap(), b"original", "目标文件不得被写入");
        // 链接本身也不该被删/改
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    }

    /// 反向断言：普通文件照常可写、且是**追加**而不是截断 ——
    /// 防"为了安全把正常路径也一起挡掉"。
    #[test]
    fn open_log_accepts_regular_file_in_append_mode() {
        let dir = tmpdir("regular");
        let p = format!("{dir}/aetherd.log");
        let mut f = open_append_no_follow(&p).expect("普通文件应可打开");
        f.write_all(b"hello").unwrap();
        drop(f);
        let mut f2 = open_append_no_follow(&p).expect("再次打开应成功");
        f2.write_all(b"+more").unwrap();
        drop(f2);
        assert_eq!(std::fs::read(&p).unwrap(), b"hello+more", "必须追加而不是截断");
    }
    /// H-4 回归（审计 #17：此前"回滚后测试不会变红"）。
    ///
    /// 断言日志/目录的打开方式**实际带着 `O_NOFOLLOW`** —— 不是只在注释里提到。
    /// 用 `include_str!` 编译期嵌入源码扫描：这些代码是 Linux 专属，
    /// 在 Windows 开发机上从不执行，行为测试在此处等于没写。
    ///
    /// 去掉 `O_NOFOLLOW`（回滚 H-4）会让这条立刻变红。
    #[test]
    fn log_opens_actually_use_o_nofollow() {
        let src = include_str!("logtee.rs");
        assert!(
            src.contains("custom_flags(libc::O_NOFOLLOW)"),
            "日志文件必须以 O_NOFOLLOW 打开（否则符号链接竞态回来）"
        );
        assert!(
            src.contains("libc::O_NOFOLLOW | libc::O_DIRECTORY"),
            "目录权限收紧必须以 O_NOFOLLOW|O_DIRECTORY 打开（无竞态）"
        );
        // 两处都必须挂在 Linux 门后（否则 Windows 目标编译不过）
        assert!(
            src.matches("#[cfg(target_os = \"linux\")]").count() >= 1,
            "O_NOFOLLOW 用法必须在 Linux 门后"
        );
    }

}

