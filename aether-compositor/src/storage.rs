//! 存储页的数据侧：根分区容量 + 主目录一级子目录的占用排行。
//!
//! **为什么单独一个模块**：这是本仓库里唯一会大量 `read_dir` 的地方。放这儿
//! 才有地方写清楚三条约束，而不是散在绘制代码里：
//!
//! 1. **有界的**：`MAX_ENTRIES` 条目录项、`MAX_DEPTH` 层、`MAX_ITEMS` 行。
//!    用户的主目录可能是 60 万文件；扫不设上限，界面会卡成"点一下没反应"。
//! 2. **不跟软链接**：`symlink_metadata` 判类型，链接本身直接跳过 ——
//!    跟进去就是环，`~/a -> ~` 这种一条链接能把扫描变成死循环。
//! 3. **不递归**：显式栈走目录，函数自己不调自己。深层目录（`a/b/c/...` 几百层）
//!    在递归写法下就是栈溢出 —— 本项目在 `cp -r a a/b` 上已经踩过一次。
//!
//! 只读：本模块不删除、不移动任何东西。清理入口**故意不做** —— 删除必须走
//! `aetherd` 的权限闸门与审计（见缺口清单 A5/F2），不该在合成器里开一条后门。
//!
//! 代码只依赖 `std`：Windows 开发机也能跑单测（读不到 `statvfs` 的容量由调用方处理）。

// 生产调用点是 Linux 的 fbdev 事件循环（那里才派扫描线程）；非 Linux 构建里
// 只有单测在用它。**如实标注而不是为了让警告消失去造一个假调用点** ——
// 与 `app_support` 里那几个 `#[cfg_attr(not(target_os = "linux"), allow(dead_code))]` 同一理由。
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::{Path, PathBuf};

/// 排行显示几行（超过的不画，也不在界面上"滚动"——这是概览，不是文件管理器）。
pub const MAX_ITEMS: usize = 6;

/// 一次扫描最多看多少条目录项。60k 条在机械盘上也是亚秒级；
/// 超过就停并如实标 `truncated`（数字偏小但界面不撒谎）。
pub const MAX_ENTRIES: u64 = 60_000;

/// 最多向下走几层。
///
/// 8 层足够覆盖日常（`~/项目/src/...`），再深的多半是构建产物或依赖树 ——
/// 那些正是"占地方"的元凶，但它们的一级目录已经能反映出来。
pub const MAX_DEPTH: usize = 8;

/// 排行里的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// 目录名（只有一级，不带路径）。
    pub name: String,
    /// 递归大小（字节）。
    pub bytes: u64,
}

/// 一次扫描的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// 扫的是哪个目录（显示用；`~` 会被替换成真实路径，因为"主目录"对
    /// root 与普通用户不是同一个地方）。
    pub root: String,
    /// 已排序、已截断的排行。
    pub items: Vec<Item>,
    /// 因为条数上限提前停下：数字偏小，界面必须说出来。
    pub truncated: bool,
}

/// 扫描预算：条数用尽就停。
#[derive(Debug, Clone)]
pub struct Budget {
    left: u64,
    /// 是否因为预算用尽而提前停下。
    pub truncated: bool,
}

impl Budget {
    pub fn new(entries: u64) -> Self {
        Budget {
            left: entries,
            truncated: false,
        }
    }

    /// 取一条配额；用尽返回 `false` 并记下"被截断"。
    fn take(&mut self) -> bool {
        if self.left == 0 {
            self.truncated = true;
            false
        } else {
            self.left -= 1;
            true
        }
    }
}

/// 按大小降序排，同样大按名字升序（**顺序稳定**：同样的目录两次扫描
/// 必须给出同样的顺序，否则界面每次刷新都在跳）。
pub fn rank(mut items: Vec<Item>, limit: usize) -> Vec<Item> {
    items.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    items.truncate(limit);
    items
}

/// `part` 占 `whole` 的百分比（0–100，向下取整）。
///
/// 用 `u128` 中间量：`part * 100` 在 2 TiB 上就会溢出 `u32`，
/// 在 180 PiB 上溢出 `u64` —— 硬盘还没那么大，但乘法的类型不该由容量决定。
pub fn share_pct(part: u64, whole: u64) -> u32 {
    if whole == 0 || part == 0 {
        return 0;
    }
    let pct = (part as u128 * 100) / whole as u128;
    pct.min(100) as u32
}

/// 递归算一个目录的大小（字节），只数**普通文件**。
///
/// 显式栈 + 深度上限 + 预算，三条都在文件头说明了理由。
/// 读不了的子目录（权限）跳过 —— 拿不到就说拿不到，不猜一个数。
pub fn dir_size(root: &Path, budget: &mut Budget) -> u64 {
    let mut total: u64 = 0;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            continue;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue, // 权限不足/中途消失：跳过，不中断整次扫描
        };
        for entry in rd {
            if !budget.take() {
                return total;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            // `symlink_metadata` 不跟链接：链接本身既不算大小也不入栈（防环）
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let ft = meta.file_type();
            if ft.is_dir() {
                stack.push((entry.path(), depth + 1));
            } else if ft.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// 扫一个目录的一级子目录，给出占用排行。
///
/// 只列**目录**：一级的散装文件（下载的一个 ISO 之类）不在这里，
/// 它们由文件管理器按大小排序去看 —— 那才是"哪个文件大"的正确工具。
pub fn scan_root(root: &Path, limit: usize) -> Scan {
    let mut budget = Budget::new(MAX_ENTRIES);
    let mut items: Vec<Item> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd {
            if !budget.take() {
                break;
            }
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if !is_dir {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let bytes = dir_size(&entry.path(), &mut budget);
            items.push(Item { name, bytes });
        }
    }
    Scan {
        root: root.to_string_lossy().to_string(),
        items: rank(items, limit),
        truncated: budget.truncated,
    }
}

/// 用户主目录：`HOME`，Windows 开发机上退回 `USERPROFILE`。
///
/// 两者都没有就返回 `None`（不猜 `/root` —— 猜错会给出**别人**目录的占用，
/// 那比"读不到"更坏）。
pub fn home_dir() -> Option<PathBuf> {
    for key in ["HOME", "USERPROFILE"] {
        if let Some(v) = std::env::var_os(key) {
            if !v.is_empty() {
                return Some(PathBuf::from(v));
            }
        }
    }
    None
}

/// 扫主目录；没有主目录返回 `None`。
pub fn scan_home(limit: usize) -> Option<Scan> {
    home_dir().map(|h| scan_root(&h, limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn item(name: &str, bytes: u64) -> Item {
        Item {
            name: name.into(),
            bytes,
        }
    }

    #[test]
    fn rank_sorts_desc_and_breaks_ties_by_name() {
        let got = rank(
            vec![item("b", 10), item("a", 10), item("big", 99), item("c", 1)],
            4,
        );
        let names: Vec<&str> = got.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["big", "a", "b", "c"], "降序 + 同名按名字升序");
    }

    #[test]
    fn rank_truncates_to_limit() {
        let got = rank((0..10).map(|i| item(&format!("d{i}"), i)).collect(), 3);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].bytes, 9, "留下的必须是最大的那几个");
    }

    #[test]
    fn share_pct_does_not_overflow_on_large_disks() {
        // 20 TiB 盘的已用量：`bytes * 100` 在 u64 上不溢出，但换成 u32 会；
        // 这条守着"用 u128 算中间量"这个决定。
        let total = 20u64 * 1024 * 1024 * 1024 * 1024;
        assert_eq!(share_pct(total / 2, total), 50);
        assert_eq!(share_pct(0, total), 0);
        assert_eq!(share_pct(1, 0), 0, "总量为 0 不该除以 0");
        assert_eq!(share_pct(total, total), 100);
        // 取整向下：1/3 是 33 而不是 34
        assert_eq!(share_pct(1, 3), 33);
    }

    /// 临时测试目录：进程号 + 名字，避免并行测试互相踩。
    fn tmp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("aether-storage-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).expect("应能创建测试目录");
        p
    }

    fn write_file(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("应能创建父目录");
        }
        let mut f = fs::File::create(path).expect("应能创建文件");
        f.write_all(&vec![b'x'; bytes]).expect("应能写入");
    }

    #[test]
    fn dir_size_sums_nested_files_and_skips_non_files() {
        let root = tmp_root("nested");
        write_file(&root.join("a.bin"), 100);
        write_file(&root.join("sub/b.bin"), 200);
        write_file(&root.join("sub/deep/c.bin"), 300);
        let mut budget = Budget::new(MAX_ENTRIES);
        assert_eq!(dir_size(&root, &mut budget), 600);
        assert!(!budget.truncated);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_size_stops_at_budget_and_says_so() {
        let root = tmp_root("budget");
        for i in 0..20 {
            write_file(&root.join(format!("f{i}.bin")), 10);
        }
        let mut budget = Budget::new(5);
        let got = dir_size(&root, &mut budget);
        assert!(budget.truncated, "预算用尽必须标记，界面要显示「数字偏小」");
        assert!(got <= 200, "最多数 5 个文件：拿到 {got}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_size_does_not_overflow_on_deep_trees() {
        // 深目录：递归写法在这个深度上会栈溢出；显式栈 + 深度上限不会。
        let root = tmp_root("deep");
        let mut p = root.clone();
        for i in 0..80 {
            p = p.join(format!("d{i}"));
        }
        fs::create_dir_all(&p).expect("应能创建深层目录");
        write_file(&p.join("leaf.bin"), 42);
        let mut budget = Budget::new(MAX_ENTRIES);
        // 不 panic 就是通过；深度上限之内能数到就更好（80 层 > MAX_DEPTH，故为 0）
        let got = dir_size(&root, &mut budget);
        assert_eq!(got, 0, "超过 MAX_DEPTH 的部分不数（有界优先）");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_root_lists_only_directories_and_ranks_them() {
        let root = tmp_root("scan");
        write_file(&root.join("big/x.bin"), 500);
        write_file(&root.join("small/y.bin"), 10);
        write_file(&root.join("just-a-file.bin"), 9999); // 一级散文件不该进排行
        let scan = scan_root(&root, MAX_ITEMS);
        let names: Vec<&str> = scan.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["big", "small"]);
        assert_eq!(scan.items[0].bytes, 500);
        assert!(!scan.truncated);
        assert!(scan.root.contains("aether-storage-scan"));
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_does_not_follow_symlink_loops() {
        // `~/loop -> ~`：跟进去就是无限循环。这里要求"链接本身被跳过"。
        let root = tmp_root("symlink");
        write_file(&root.join("real/a.bin"), 64);
        std::os::unix::fs::symlink(&root, root.join("loop")).expect("应能建软链接");
        let mut budget = Budget::new(MAX_ENTRIES);
        let got = dir_size(&root, &mut budget);
        assert_eq!(got, 64, "只数真实文件，不跟链接");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_root_on_missing_dir_returns_empty_not_panic() {
        let scan = scan_root(Path::new("__aether_absent_storage_root__"), MAX_ITEMS);
        assert!(scan.items.is_empty());
        assert!(!scan.truncated, "读不到 ≠ 被截断，两个概念不能混");
    }
}
