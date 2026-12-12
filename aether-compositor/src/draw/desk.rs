//! 桌面与帧的状态快照：窗口、桌面、UI 瞬态、设置上下文等纯数据结构。
use super::*;

/// 文件管理器的视图数据。
///
/// 从 `Desktop` 摘出来单独传，否则 `draw_window` 的参数会膨胀成
/// `(entries, selected, dir_error, cwd)` 一串，且每个都只为文件窗口服务。
pub struct FileView<'a> {
    pub cwd: &'a str,
    pub entries: &'a [FsEntry],
    pub sel: &'a crate::sel::Selection,
    /// 读目录失败的原因；有值时状态栏优先显示它
    pub error: Option<&'a str>,
    /// 首个可见条目索引（滚动位置）。0 = 从头开始。
    pub scroll: usize,
    /// 侧栏"位置"列表（(显示名, 路径)）
    pub sidebar: &'a [(String, String)],
    /// 正在编辑的名字（F2 改名 / Ctrl+Shift+N 新建）。有值时工具栏显示它。
    pub edit: Option<&'a FileEdit>,
}

/// 文件管理器的"复制/剪切登记"（A5）。
///
/// **装的是 N 项**：多选之后 Ctrl+C 圈 5 个、Ctrl+V 粘贴，必须是一次确认的
/// 一次操作。按项拆成 5 次粘贴 = 5 张确认卡，用户会开始不看内容直接点"允许"。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileClip {
    /// 被登记的项目（路径 + 名字）。顺序跟选择集（升序），审计才追得回来。
    pub items: Vec<FileClipItem>,
    /// true = 剪切（粘贴 = 移动，源消失）；false = 复制（源保留）
    pub cut: bool,
}

/// 登记里的一项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileClipItem {
    /// 完整源路径（粘贴时按它算目标、按它发请求）
    pub path: String,
    /// 源文件名（用于算目标名与 toast 文案，避免每次重新切路径）
    pub name: String,
}

/// 文件管理器的编辑态（A5 收尾，2026-12-05）：F2 改名 / Ctrl+Shift+N 新建。
///
/// **为什么不复用 AI 指令条的输入**：那条输入按回车是发给 AI 的。如果在文件
/// 窗口里让用户往同一条里打字，回车会把"foo.txt"发给模型 —— 用户以为在改名。
/// 所以编辑态是独立的一份文本，回车走"提交文件操作"。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEdit {
    pub mode: FileEditMode,
    /// 正在编辑的名字（不含目录）
    pub text: String,
    /// 光标（**字符**索引，与 `textview` 同一套）
    pub caret: crate::textview::TextCursor,
    /// 改名时被改的原名（用于算目标路径、以及"没改就不发请求"）
    pub original: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum FileEditMode {
    /// F2：重命名选中的条目
    Rename,
    /// Ctrl+Shift+N：在当前目录新建文件夹
    NewFolder,
}

/// 桌面状态：窗口列表（含 z 序）与当前布局。
pub struct Desktop {
    pub wins: Vec<Win>,
    pub active: usize,
    pub layout: crate::layout::Layout,
    /// 文件管理器当前目录
    pub cwd: String,
    /// 当前目录的条目（`refresh_dir` 之后有效）
    pub entries: Vec<FsEntry>,
    /// 文件列表的选择（光标 + 标记）。见 `sel.rs`：光标与标记**分开存**，
    /// 否则 Esc 清空之后方向键无处可落。
    pub sel: crate::sel::Selection,
    /// 文件网格的滚动位置（首个可见条目索引）
    pub scroll: usize,
    /// 侧栏"位置"：（显示名, 真实路径）。只含真实存在的目录。
    pub sidebar: Vec<(String, String)>,
    /// 剪贴板 v1：进程内一段全局文本（终端/文件路径/AI 指令条共用）。
    ///
    /// 跨进程剪贴板要另加 IPC 消息（计划 §2.2）——当前所有"应用"都在合成器进程内，
    /// 一段文本就够用，先把交互跑通。
    pub clipboard: String,
    /// 读取 cwd 时的错误；有值时状态栏显示它而不是条目数
    pub dir_error: Option<String>,
    /// 文件管理器里"复制/剪切"的那一项（A5，2026-12-05）。
    ///
    /// **为什么不复用 `clipboard`**：那是一个字符串剪贴板，装的是路径文本，
    /// 粘到别处是"粘贴文本"。文件操作需要知道**是复制还是剪切** ——
    /// 剪切的粘贴成功后源要被移走，复制不。混成一个字符串就只能靠猜。
    pub file_clip: Option<FileClip>,
    /// 文件管理器的编辑态（F2 改名 / Ctrl+Shift+N 新建）。
    ///
    /// 有值时**键盘归它**：字符进 `text`，回车提交、Esc 取消。
    pub files_edit: Option<FileEdit>,
    /// 当前绘制目标的像素尺寸。窗口按它做**可用区域夹取**：
    /// 设置中心在 100% 下是 720×552，但 150% 下会变成 1080×828，
    /// 不夹就会伸出屏幕右下角（侧栏最后一页与正文都被切掉）。
    pub screen: (i32, i32),
}

/// 窗口内容类型。
///
/// 此前 `draw_window` 靠比较 `title` 字符串来区分"这是终端还是音乐"。
/// 一旦标题要显示动态内容（文件管理器显示当前路径），这个做法立刻失效 ——
/// 所以显式化成一个枚举。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WinKind {
    /// 文件管理器
    Files,
    /// 音乐播放器
    Music,
    /// 终端
    Terminal,
    /// 文本文件预览
    Preview,
    /// Wayland 客户端窗口（3.1 spike）：内容由客户端经 wl_shm 提供
    #[allow(dead_code)] // 生产路径未接；由 sync_wayland 的测试构造。
    Wayland,
    /// **设置中心**（2026-09-29 P3）：左侧分组导航 + 右侧页面内容。
    /// 在此之前点 Dock 的"设置"打开的是文件管理器（标题写着"设置"的假窗口）。
    Settings,
}

/// 窗口对应的稳定应用身份。
///
/// 标题会随文件管理器当前目录变化，也会随语言切换；如果用标题反查 Dock
/// 上的同类窗口，就会在进入目录或切换英文后**找不到已有窗口**，从而重复开窗。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppId {
    /// Dock 内建应用，参数是 `APP_TITLES` 的下标。
    Builtin(usize),
    /// 已安装应用，参数是 `app.json` 里的 id。
    Installed(String),
}

pub struct Win {
    /// 稳定窗口身份：数组下标会被抬前/关窗/切桌面重排，标题会被目录/语言改掉，
    /// 撤销“刚开的窗口”“刚关的窗口”不能再靠这两样。进程内单调递增，不复用。
    pub id: u64,
    pub rect: Rect,
    /// 动画目标；每帧向它缓动，到达后清除
    pub target: Option<Rect>,
    /// 标题栏文字。文件管理器会显示当前路径，故为 `String` 而非 `&'static str`。
    pub title: String,
    /// 内容类型（决定画什么、以及点击怎么处理）
    pub kind: WinKind,
    /// 稳定的应用身份（仅由 Dock 启动的内建/已安装应用有值）。
    /// Dock 用它判断“是否有同类窗口”，不能依赖会变的 `title`。
    pub app: Option<AppId>,
    pub floating: bool,
    /// 最大化前的矩形；`Some` = 当前处于最大化态（再点一次红绿灯恢复）
    pub restore: Option<Rect>,
    /// 最大化前的布局归属（平铺窗口恢复后必须回到布局，浮动窗口保持浮动）
    pub restore_floating: bool,
    /// 最小化前的矩形；`Some` = 当前被最小化。与 `restore` 分开保存，
    /// 否则“最大化 → 最小化 → 从 Dock 恢复”会覆盖掉最大化的原始矩形，
    /// 恢复后绿灯再也回不到原尺寸。
    pub minimized_rect: Option<Rect>,
    /// 预览窗口的内容（仅 `WinKind::Preview` 有值）
    pub preview: Option<PreviewData>,
    /// 浏览器状态（仅网页窗口有值：`app == Builtin(BROWSER_ICON)`）。
    ///
    /// 网页窗口仍然用 `WinKind::Preview` 来画正文（那套行号/滚动已经够用），
    /// 但地址栏、前进后退栈、加载态是浏览器独有的，不能塞进 `PreviewData`：
    /// 那个结构同时服务文件预览与通知中心，加地址栏会让它们凭空多出三个字段。
    pub browser: Option<crate::app_browser::BrowserState>,
    /// 终端会话（仅 `WinKind::Terminal` 有值）。
    /// 内容由 `term::Terminal` 持有：Linux 上是真实 PTY，开发机预览是喂进同一解析器的演示脚本。
    pub term: Option<crate::term::Terminal>,
    /// Wayland 客户端窗口的内容（仅 `WinKind::Wayland` 有值）
    pub wayland: Option<WaylandSurface>,
}

/// Wayland 客户端窗口的内容快照（3.1 spike）。
///
/// 每次 commit 时从 `Session` **拷贝**一份 —— 渲染循环是同步的，
/// 不与客户端共享内存指针，避免"客户端改一半、合成器读一半"的撕裂。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WaylandSurface {
    /// 连接号（服务端分配、**不复用**）。
    ///
    /// `surface_id` 只在**一个连接内**唯一：两个客户端的 surface 都从 1 开始编号，
    /// 所以 (conn, surface_id) 才是全局身份。2026-12-04 接生产路径时补的 ——
    /// 只用 surface_id 会让第二个客户端的窗口把第一个的顶掉。
    pub conn: u32,
    /// 来源 surface 的对象 id（同步时的身份）
    pub surface_id: u32,
    pub app_id: String,
    pub width: u32,
    pub height: u32,
    /// RGBA8888（shm.rs::read_pixels 的输出）
    pub pixels: Vec<u8>,
}

/// AI 回复气泡的类别（用户/AI/工具调用三类样式，语义一眼可分）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BubbleKind {
    /// 用户发出的指令（中性底、偏右）
    User,
    /// AI 的自然语言回复（青紫焦点环）
    Ai,
    /// 工具调用结果（带工具名与成败标记）
    Tool,
}

/// AI 通路状态（§4 三态：本地青 / 云端紫 / 离线灰）。
///
/// 三态均已接线：`Cloud` 由 aetherd 在 ChatChunk.channel=="cloud" 时驱动
/// （协议扩展见 ui-design-handover §8.1）；`Offline` 由连接失败驱动。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AiStatus {
    Local,
    Cloud,
    Offline,
}

impl AiStatus {
    pub fn label(self) -> &'static str {
        match self {
            AiStatus::Local => "本地模型在线",
            AiStatus::Cloud => "云端模型",
            AiStatus::Offline => "AI 离线",
        }
    }
    /// English label（§3.5 i18n）。
    pub fn label_en(self) -> &'static str {
        match self {
            AiStatus::Local => "Local",
            AiStatus::Cloud => "Cloud",
            AiStatus::Offline => "Offline",
        }
    }

    /// 状态色：青 / 紫 / 灰
    pub fn color(self) -> [u8; 3] {
        match self {
            AiStatus::Local => color::accent(),
            AiStatus::Cloud => color::accent(),
            AiStatus::Offline => color::text_faint(),
        }
    }
}

/// L2+ 权限确认弹窗的一帧快照。
pub struct ConfirmUi<'a> {
    pub tool: &'a str,
    /// 2 = L2 敏感写，3 = L3 危险
    pub level: u8,
    /// 参数明文（逐项原样展示，不做美化）
    pub arguments: &'a [(String, String)],
    /// 一句话后果说明
    pub consequence: &'a str,
    /// L3 需回显确认的目标文本；None = 只需点确认
    pub echo_required: Option<&'a str>,
    /// 用户已输入的回显文本
    pub echo_input: &'a str,
}

impl ConfirmUi<'_> {
    /// 回显是否已匹配（L2 恒为 true，L3 需原样输入目标）
    pub fn echo_ok(&self) -> bool {
        match self.echo_required {
            Some(target) => self.echo_input.trim() == target,
            None => true,
        }
    }

    /// 风险等级徽章配色：L2 黄 / L3 红
    pub fn badge_color(&self) -> [u8; 3] {
        if self.level >= 3 { color::danger() } else { color::warning() }
    }

    /// 徽章**文字**色。
    ///
    /// 淡色底上必须用更高对比的变体：直接用 `badge_color()` 当文字色时，
    /// 深色模式 L3 只有 2.6:1（亮红字压在亮红淡底上）——徽章存在的意义就是
    /// "一眼看出等级"，读不清就白做了。
    pub fn badge_text_color(&self) -> [u8; 3] {
        if self.level >= 3 { color::danger_text() } else { color::warning_text() }
    }
}

/// 每帧的 UI 瞬态（由 main.rs 组装）。
pub struct UiState<'a> {
    pub snap: Option<Rect>,
    pub toast: Option<(&'a str, f32)>,
    pub ai_input: &'a str,
    /// 输入光标位置（第几个**字符**之前）。2.4：支持在中间编辑，不再只能追加。
    pub ai_cursor: usize,
    /// 中文输入法状态（2.3）：候选框据此渲染
    pub ime: &'a crate::ime::Ime,
    /// 谁在吃键盘（只有它画候选框）。同一时刻只允许一处，否则同一串拼音
    /// 会在屏幕上方和下方各画一个候选框。
    pub text_focus: crate::app_input::TextField,
    /// 键盘焦点在第三方客户端窗口里、且那边开着 `zwp_text_input_v3`。
    ///
    /// 此时拼音串由**客户端自己**画在它的输入框里（我们发的是 `preedit_string`），
    /// 合成器再画一条候选条就是同一个拼音在屏幕上出现两次 —— 而且那条还贴在
    /// 指令条上方，离用户正在打字的地方一整个屏幕。
    pub ime_owned_by_client: bool,
    /// 指令条是否处于焦点（画青紫渐变环）
    pub ai_focused: bool,
    /// 是否在等待 AI 回复（呼吸动效）
    pub ai_thinking: bool,
    pub ai_status: AiStatus,
    /// 回复气泡：(文本, 类别, 已显示时长)
    pub ai_reply: Option<(&'a str, BubbleKind, f32)>,
    pub mouse: (f32, f32),
    /// 左键是否按下（组件的按下态用）
    pub mouse_down: bool,
    /// 音频状态文案（批次 K-2）：**如实**显示"无音频设备/未检测"，不画假滑块
    pub audio_label: &'a str,
    /// 当前音量（0..=100）。仅在 `audio_enabled` 为真时有意义
    pub audio_volume: u8,
    /// 音频控件是否可用（= `AudioState::Ready`）。false 时**不登记命中区**（点不动）
    pub audio_enabled: bool,
    pub open_menu: Option<usize>,
    /// 是否显示"安装"Dock 图标（仅 Live ISO 会话）
    pub show_installer: bool,
    /// 安装向导窗口（None = 关闭）
    pub installer: Option<InstallerUi<'a>>,
    /// L2+ 权限确认弹窗（None = 无待确认操作）
    pub confirm: Option<ConfirmUi<'a>>,
}

/// 安装向导的阶段（渲染用；状态机在 main.rs）。
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerPhase {
    Idle,
    Running,
    Done,
    Failed,
}

/// 安装向导窗口的一帧快照。
pub struct InstallerUi<'a> {
    /// (设备, 容量MB) 候选列表
    pub disks: &'a [(String, u64)],
    pub selected: usize,
    pub phase: InstallerPhase,
    /// Done/Failed 时附带的结果说明
    pub message: Option<&'a str>,
}

/// 权限确认弹窗的按钮语义。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConfirmButton {
    /// 允许一次（无"永久允许"：安全决策，不做）
    Allow,
    Deny,
}

/// Dock 里**内建**图标的数量（文件/终端/浏览器/音乐/设置）。
///
/// 已装应用排在这之后、安装向导之前。命中测试要靠它算区间，所以必须是常量而不是
/// 各处写字面量 —— `main.rs` 里有一条断言把 `APP_TITLES.len()` 钉在这个值上。
pub const DOCK_BUILTINS: usize = 5;

/// 控制中心里可交互项的标识（绘制期登记、事件循环消费）。
///
/// 与 `settings::SettingsHit` 同一思路：绘制不修改状态，判定只有一份。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ControlHit {
    /// 切换中文输入法（真实动作：`ime.toggle()`，由主循环执行）
    ToggleIme,
    /// 切换 24 小时制（写 `settings` 并落盘）
    ToggleClock24h,
    /// 打开设置中心
    OpenSettings,
    /// 打开终端
    OpenTerminal,
    /// 深色模式开关（默认关 = 白色；最常用的一项，所以在面板里排第一）
    ToggleDark,
    /// **动作类**：关机（L3，需确认卡片 + 回显 `poweroff`）
    PowerOff,
    /// **动作类**：重启（L3，需确认卡片 + 回显 `reboot`）
    Reboot,
    /// **动作类**：注销（= 重启合成器，由 aether-init 拉起；不需要确认）
    Logout,
    /// **动作类**：音量轨道（批次 K-2）。点击位置决定音量 ——
    /// 命中区是**整条轨道**，具体百分比由点击 x 与轨道宽度算出（见 `main.rs`）。
    VolumeTrack,
    /// **动作类**：打开通知中心（§3.2）
    Notifications,
    /// **动作类**：新增一个虚拟桌面（§5.4）
    AddSpace,
    /// **动作类**：移除当前虚拟桌面（§5.4）。**里面有窗口时会拒绝**并说明原因。
    RemoveSpace,
}

/// 绘制设置页所需的"外部世界"。
///
/// **为什么要有它**：这些参数一路从 `Renderer` 传到页面分支，散着传已经到 13 个 ——
/// 每加一个页面就要改签名 + 全部调用点（含 6 处测试）。收成一个结构后，
/// 加一个页面只改结构的字段与页面分支，不动任何签名。
///
/// 全是 `Copy`（引用 + `Settings`），所以按值传没有代价。
#[derive(Clone, Copy)]
pub struct PageCtx<'a> {
    pub mouse: (f32, f32),
    /// 壁纸层（含窗口投影、不含桌面图标/窗口内容）。侧栏玻璃只采样它：
    /// 采样整屏 `buf` 会把下层窗口的标题透出来，像贴纸而不是材料。
    pub backdrop: Option<&'a [u32]>,
    /// 设置页纵向滚动偏移（Apple 设置正文可滚动；左栏固定）
    pub settings_scroll: i32,
    pub tr: Option<&'a TextRenderer>,
    /// §2.3 输入法状态：文件名框与审计搜索框要在自己**正下方**画候选框，
    /// 所以窗口绘制这一层就得看得到它（以前只有指令条拿得到）
    pub ime: &'a crate::ime::Ime,
    /// 谁在吃键盘：候选框只在该输入框那里画一次
    pub text_focus: crate::app_input::TextField,
    pub settings: crate::settings::Settings,
    pub dns: &'a crate::settings::DnsField,
    /// §2.3 改口令表单（绘制只读；编辑态由事件循环维护）
    pub pass: &'a crate::settings::PassForm,
    /// §2.3 账户列表（只读）
    pub users: &'a [aether_ipc::UserInfo],
    pub users_loaded: bool,
    /// §3.7 外设（只读）
    pub peripherals: &'a [aether_ipc::PeripheralWire],
    pub peripherals_loaded: bool,
    /// §5.2 时间线的搜索词（由事件循环维护，绘制只读）
    pub audit_query: &'a str,
    pub policy: &'a crate::policyview::PolicyView,
    pub store: &'a crate::store::StoreView,
    pub time: &'a crate::timeview::TimeView,
    pub snapshots: &'a crate::snapview::SnapView,
    pub update: &'a crate::updateview::UpdateView,
    pub displays: &'a [aether_ipc::DisplayWire],
    pub driven_index: u32,
    /// 是否已经读过一次（区分「正在读取」与「确实没有输出」）
    pub displays_loaded: bool,
    /// 可移动设备（§3.7，只读列表 + 一行状态）
    pub removables: &'a [aether_ipc::RemovableWire],
    pub removables_loaded: bool,
    /// 正在对哪个设备做操作（期间挡点击）
    pub removable_pending: Option<&'a str>,
    /// 上一次操作的结果（保留到下一次操作）
    pub removable_message: Option<&'a str>,
    /// §3.9 存储页：主目录一级子目录占用排行（已排序、已截断）
    pub storage_items: &'a [(String, u64)],
    pub storage_root: &'a str,
    pub storage_loaded: bool,
    /// 扫描被条数上限截断：数字偏小，界面必须说出来
    pub storage_truncated: bool,
    pub storage_error: Option<&'a str>,
    /// 后台正在统计（按钮变"统计中…"并挡重复点击）
    pub storage_scanning: bool,
}

/// 测试用：与 `test_ctx` 相同，但可以注入一个**非空**的商店视图
/// （验证"已安装/可安装"两种行各自登记了正确的命中）。
#[cfg(test)]
pub fn test_ctx_with_store<'a>(
    tr: Option<&'a TextRenderer>,
    store: &'a crate::store::StoreView,
) -> PageCtx<'a> {
    let mut ctx = test_ctx(tr);
    ctx.store = store;
    ctx
}

/// 测试用的上下文：四个视图对象借用**静态默认值**（测试不关心它们，但必须活得够久）。
#[cfg(test)]
pub fn test_ctx(tr: Option<&TextRenderer>) -> PageCtx<'_> {
    use std::sync::OnceLock;
    static DNS: OnceLock<crate::settings::DnsField> = OnceLock::new();
    static PASS: OnceLock<crate::settings::PassForm> = OnceLock::new();
    static POLICY: OnceLock<crate::policyview::PolicyView> = OnceLock::new();
    static STORE: OnceLock<crate::store::StoreView> = OnceLock::new();
    static TIME: OnceLock<crate::timeview::TimeView> = OnceLock::new();
    static SNAPS: OnceLock<crate::snapview::SnapView> = OnceLock::new();
    static UPD: OnceLock<crate::updateview::UpdateView> = OnceLock::new();
    static IME: OnceLock<crate::ime::Ime> = OnceLock::new();
    PageCtx {
        mouse: (0.0, 0.0),
        backdrop: None,
        settings_scroll: 0,
        tr,
        ime: IME.get_or_init(Default::default),
        text_focus: crate::app_input::TextField::Ai,
        settings: crate::settings::Settings::default(),
        audit_query: "",
            dns: DNS.get_or_init(Default::default),
    pass: PASS.get_or_init(Default::default),
    users: &[],
    users_loaded: false,
    peripherals: &[],
    peripherals_loaded: false,
        policy: POLICY.get_or_init(Default::default),
        store: STORE.get_or_init(Default::default),
        time: TIME.get_or_init(Default::default),
        snapshots: SNAPS.get_or_init(Default::default),
        update: UPD.get_or_init(Default::default),
        displays: &[],
        driven_index: 0,
        displays_loaded: false,
        removables: &[],
        removables_loaded: false,
        removable_pending: None,
        removable_message: None,
        storage_items: &[],
        storage_root: "",
        storage_loaded: false,
        storage_truncated: false,
        storage_error: None,
        storage_scanning: false,
    }
}

