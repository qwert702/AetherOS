//! 文件列表的多选（2026-12-11 §5.12）。
//!
//! **光标与标记分开存**。光标（`cursor`）是键盘导航的落点：按 ↓ 之后要有一个
//! "下一项"可去，Esc 清空选择之后方向键也不能无处可落。标记（`marks`）是用户
//! 显式圈出来的那一堆（Ctrl+点击 / Shift+点击 / Ctrl+A）。把两者并成一个
//! `BTreeSet` 看似更"纯"，实际会把"当前项"和"选中项"两件事锁死在一起 ——
//! 而大多数文件管理器里这两者并不重合（圈了 5 个，光标只在其中一个上）。
//!
//! `marks` 是 `Option<BTreeSet>`，不是裸集合：**`None` = 单选模式，
//! `Some(空)` = 多选模式下把最后一项也取消了**。两者都"没有标记"，但行为不同 ——
//! 前者选择集是光标那一项，后者选择集是空的。用一个裸集合根本表达不了这个差别，
//! 而"Ctrl+点击取消最后一项"是最常见的一步操作。
//!
//! 边界：
//! - 所有 `len` 参数都是**当前条目数**，`prune` 必须在新目录/刷新之后调用，
//!   否则越界的下标会在下一次 Delete 时指向一个不存在的项（按下没反应）。
//! - `shift_click` / `extend_key` 的区间来自**锚点**（上一次落点），不是光标：
//!   连按两次 Shift+点击时，区间起点不能跟着上一次的终点漂。

use std::collections::BTreeSet;

/// 文件列表的选择状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// 键盘导航落点，也是"再点一次就打开"的那一项。
    cursor: Option<usize>,
    /// Shift 区间的起点（上一次**落点**，不是上一次区间的另一端）。
    anchor: Option<usize>,
    /// 显式圈出的项。`None` = 单选模式（选择集 = 光标）。
    marks: Option<BTreeSet<usize>>,
}

impl Selection {
    /// 只有一项被选中（= 旧版的 `Option<usize>` 语义）。测试与夹具用。
    #[cfg(test)]
    pub fn single(i: usize) -> Self {
        Self {
            cursor: Some(i),
            anchor: Some(i),
            marks: None,
        }
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    /// 该项是否在**选择集**里（不是"是否被标记"）。
    pub fn is_selected(&self, i: usize) -> bool {
        match &self.marks {
            None => self.cursor == Some(i),
            Some(s) => s.contains(&i),
        }
    }

    /// 选择集的大小。
    pub fn count(&self) -> usize {
        match &self.marks {
            None => usize::from(self.cursor.is_some()),
            Some(s) => s.len(),
        }
    }

    /// 升序、去重、**已夹取**的选择下标。删除按这个顺序发请求，
    /// 顺序固定才能让回执与审计里的条目对得上界面。
    pub fn indices(&self, len: usize) -> Vec<usize> {
        match &self.marks {
            None => self.cursor.filter(|i| *i < len).into_iter().collect(),
            Some(s) => s.iter().copied().filter(|i| *i < len).collect(),
        }
    }

    /// 普通点击：单选、落点、锚点。清掉标记 —— 不按 Ctrl 就是"重新开始"。
    pub fn click(&mut self, i: usize) {
        self.cursor = Some(i);
        self.anchor = Some(i);
        self.marks = None;
    }

    /// Ctrl+点击：把 `i` 从选择集里加进去或拿出来，并把光标移到它上面。
    ///
    /// 从"单选"状态开始也要先展开：用户按了 Ctrl 就是想多选，
    /// 此时**原来的光标项留在选择集里**（否则点第二个就把第一个弄丢了）。
    pub fn ctrl_click(&mut self, i: usize) {
        let mut set = self.set();
        if !set.remove(&i) {
            set.insert(i);
        }
        self.cursor = Some(i);
        self.anchor = Some(i);
        // 只剩它自己时退回单选：`Some({i})` 与 `None` + cursor=i 等价，
        // 留着只会让"究竟进没进过多选"多一条永远察觉不到的分支。
        self.marks = if set.len() == 1 && set.contains(&i) {
            None
        } else {
            Some(set)
        };
    }

    /// Shift+点击：锚点到 `i` 的闭区间。锚点缺失时以光标为锚。
    pub fn shift_click(&mut self, i: usize) {
        let a = self.anchor.or(self.cursor).unwrap_or(i);
        self.extend_to(i, a);
    }

    /// 键盘移动（方向键/翻页/Home/End）：清标记、移动落点。
    pub fn move_to(&mut self, i: usize) {
        self.cursor = Some(i);
        self.anchor = Some(i);
        self.marks = None;
    }

    /// Shift+方向键：从锚点扩到 `i`（不动锚点）。
    pub fn extend_key(&mut self, i: usize) {
        let a = self.anchor.or(self.cursor).unwrap_or(i);
        self.extend_to(i, a);
        self.cursor = Some(i);
    }

    fn extend_to(&mut self, i: usize, anchor: usize) {
        let (lo, hi) = if anchor <= i { (anchor, i) } else { (i, anchor) };
        self.marks = Some((lo..=hi).collect());
        self.cursor = Some(i);
    }

    /// Ctrl+A：全选。空的列表上按 Ctrl+A 什么都不该发生
    /// （留一个"0 项全选"的状态会让状态栏显示「已选 0 项」）。
    // 调用点在 fbdev 事件循环（`cfg(target_os = "linux")`），Windows 构建看不到它。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn select_all(&mut self, len: usize) {
        if len == 0 {
            self.clear();
            return;
        }
        self.marks = Some((0..len).collect());
        self.cursor = Some(0);
        self.anchor = Some(0);
    }

    pub fn clear(&mut self) {
        self.cursor = None;
        self.anchor = None;
        self.marks = None;
    }

    /// 条目数变了（换目录 / 刷新 / 删除之后）：越界的标记与光标必须处理。
    ///
    /// 规则写全，因为这是这一层唯一"必须被记得调用"的地方：
    /// - 越界的标记直接丢掉；
    /// - 光标越界时**退到还存在的最大标记上**（而不是清成 `None`）——
    ///   删掉最后一项之后，用户接着按 Delete 应该作用在"新的最后一项"上，
    ///   而不是一片死寂；连一个标记都不剩时才清空。
    pub fn prune(&mut self, len: usize) {
        if let Some(s) = self.marks.as_mut() {
            s.retain(|i| *i < len);
            if s.len() == 1 && self.cursor.is_some_and(|c| s.contains(&c)) {
                self.marks = None;
            }
        }
        if self.cursor.is_some_and(|i| i >= len) {
            self.cursor = self.last_mark();
        }
        if self.anchor.is_some_and(|i| i >= len) {
            self.anchor = self.cursor;
        }
    }

    fn last_mark(&self) -> Option<usize> {
        self.marks.as_ref().and_then(|s| s.iter().next_back().copied())
    }

    /// 当前选择集（升序集合形式）。`ctrl_click` 用它做增删的基础。
    fn set(&self) -> BTreeSet<usize> {
        match &self.marks {
            None => self.cursor.into_iter().collect(),
            Some(s) => s.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_click_is_single_selection() {
        let mut s = Selection::default();
        s.click(3);
        assert_eq!(s.cursor(), Some(3));
        assert_eq!(s.count(), 1);
        assert_eq!(s.indices(10), vec![3]);
        assert!(s.is_selected(3) && !s.is_selected(2));
    }

    #[test]
    fn ctrl_click_keeps_the_previous_item() {
        // 这条是"多选"的核心：点第二个时第一个不能丢
        let mut s = Selection::default();
        s.click(1);
        s.ctrl_click(4);
        assert_eq!(s.indices(10), vec![1, 4], "原光标项要留在选择集里");
        assert_eq!(s.count(), 2);
        assert_eq!(s.cursor(), Some(4), "光标跟着最后点的那一下");
    }

    #[test]
    fn ctrl_click_toggles_off() {
        let mut s = Selection::default();
        s.click(1);
        s.ctrl_click(4);
        s.ctrl_click(1); // 取消第一个
        assert_eq!(s.indices(10), vec![4]);
        s.ctrl_click(4); // 再取消最后一项：选择集空了
        assert_eq!(s.count(), 0, "取消最后一项之后不该还剩光标那一项");
        assert!(s.indices(10).is_empty());
        assert!(!s.is_selected(4));
    }

    #[test]
    fn shift_click_covers_the_range_and_keeps_the_anchor() {
        let mut s = Selection::default();
        s.click(2);
        s.shift_click(5);
        assert_eq!(s.indices(10), vec![2, 3, 4, 5]);
        // 反向：锚点仍是 2，区间回到 2..=1
        s.shift_click(1);
        assert_eq!(s.indices(10), vec![1, 2], "锚点不能被上一次的终点带跑");
    }

    #[test]
    fn keyboard_move_clears_marks_but_shift_extends() {
        let mut s = Selection::default();
        s.click(0);
        s.extend_key(3);
        assert_eq!(s.indices(10), vec![0, 1, 2, 3]);
        s.move_to(5);
        assert_eq!(s.indices(10), vec![5], "普通移动应清掉多选");
        s.extend_key(7);
        assert_eq!(s.indices(10), vec![5, 6, 7], "锚点应跟着 move_to 走");
    }

    #[test]
    fn select_all_and_empty_list() {
        let mut s = Selection::default();
        s.select_all(4);
        assert_eq!(s.count(), 4);
        s.select_all(0);
        assert_eq!(s.count(), 0, "空列表全选不该留下一个空选择态");
    }

    #[test]
    fn prune_drops_out_of_range_and_moves_cursor_onto_a_survivor() {
        let mut s = Selection::default();
        s.click(3);
        s.shift_click(5);
        // 目录变短：只剩 4 项
        s.prune(4);
        assert_eq!(s.indices(10), vec![3], "越界标记要被裁掉");
        assert_eq!(s.cursor(), Some(3), "光标退到还存在的项上，不能凭空消失");

        // 光标越界且没有标记 → 清掉，避免下一次 Delete 指向不存在的项
        let mut s2 = Selection::single(9);
        s2.prune(3);
        assert_eq!(s2.cursor(), None);
        assert_eq!(s2.count(), 0);
    }

    #[test]
    fn indices_are_sorted_unique_and_clamped() {
        let mut s = Selection::default();
        s.click(5);
        s.ctrl_click(1);
        s.ctrl_click(5); // 再点一次 → 从集合里去掉
        assert_eq!(s.indices(10), vec![1]);
        // 越界下标不该出现在列表里（调用方按它索引 `entries`）
        let mut s = Selection::single(7);
        assert!(s.indices(3).is_empty());
        s.clear();
        assert!(s.indices(3).is_empty());
    }
}
