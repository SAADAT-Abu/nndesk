//! 双栏文件传输窗格状态机与纯格式化辅助函数：维护当前路径、返回历史栈、多选集合与可读尺寸/时间文本。
//!
//! 本模块保持零 GPUI 渲染依赖，便于在 `tests/` 中对导航历史、上级目录解析与勾选集合不变量做全覆盖单元测试。
//!
//! @author kongweiguang

use std::collections::HashSet;

use chrono::{DateTime, Local};

use crate::bridge::{FsDirectoryListing, RemoteFsEntry, RemoteFsEntryKind};

/// 标识双栏文件浏览器的左右窗格角色。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FilePaneSide {
    Local,
    Remote,
}

impl FilePaneSide {
    /// 返回用于构造稳定 `ElementId` 的短前缀，保证左右两栏行 ID 永不冲突。
    pub const fn id_prefix(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// 单个文件浏览器窗格（本机或远端）的完整导航与选中状态。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FilePaneState {
    /// 当前目录绝对路径；空字符串 `""` 约定表示「此电脑」根视图（盘符与快捷目录）。
    pub current_path: String,
    /// 当前目录对应的上级路径（若为 `None` 且当前非空路径，则「上级」返回「此电脑」）。
    pub parent_path: Option<String>,
    /// 浏览器后退历史栈，按进入顺序压栈。
    pub history: Vec<String>,
    /// 当前目录展示条目（已按盘符/目录优先、名称字典序整理）。
    pub entries: Vec<RemoteFsEntry>,
    /// 当前勾选的文件或目录路径集合。
    pub selected_paths: HashSet<String>,
    /// 是否正在后台加载目录。
    pub loading: bool,
    /// 最近一次列目录或新建文件夹失败的可读中文错误。
    pub error: Option<String>,
    /// 是否正展开行内新建文件夹输入条。
    pub creating_folder: bool,
    /// 新建文件夹请求是否正在后台执行中，防止回车或连点「创建」重复提交。
    pub creating_folder_busy: bool,
    /// 单调递增的目录导航代次，用于识别并丢弃晚到的过期异步目录快照。
    pub nav_generation: u64,
}

impl FilePaneState {
    /// 创建初始停留在「此电脑」根视图的空窗格状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 判断当前是否停留在「此电脑」根视图（此时禁止直接向其发送或在其下新建文件夹）。
    pub fn is_at_root(&self) -> bool {
        self.current_path.is_empty()
    }

    /// 判断是否允许点击「后退」返回历史目录。
    pub fn can_go_back(&self) -> bool {
        !self.history.is_empty()
    }

    /// 判断是否允许点击「上级」返回父目录或「此电脑」。
    pub fn can_go_up(&self) -> bool {
        !self.is_at_root()
    }

    /// 递增当前窗格的目录导航代次并置为加载态，返回本次请求代次以拦截过期异步回执。
    pub fn begin_navigation(&mut self) -> u64 {
        self.nav_generation = self.nav_generation.saturating_add(1);
        self.loading = true;
        self.error = None;
        self.nav_generation
    }

    /// 仅当回执代次与当前导航代次匹配时应用目录快照，丢弃晚到的过期响应。
    pub fn apply_listing_for_generation(
        &mut self,
        req_gen: u64,
        listing: FsDirectoryListing,
        push_history: bool,
    ) -> bool {
        if req_gen != self.nav_generation {
            return false;
        }
        self.apply_listing(listing, push_history);
        true
    }

    /// 仅当回执代次与当前导航代次匹配时写入目录加载错误，防止过期失败状态覆盖最新目录。
    pub fn apply_error_for_generation(&mut self, req_gen: u64, err: String) -> bool {
        if req_gen != self.nav_generation {
            return false;
        }
        self.loading = false;
        self.error = Some(err);
        true
    }

    /// 应用最新目录快照；当 `push_history` 为真且路径发生变化时将旧路径压入后退栈并清空勾选。
    pub fn apply_listing(&mut self, listing: FsDirectoryListing, push_history: bool) {
        let path_changed = listing.path != self.current_path;
        if push_history && path_changed {
            self.history.push(self.current_path.clone());
            if self.history.len() > 64 {
                let excess = self.history.len() - 64;
                self.history.drain(..excess);
            }
        }
        self.current_path = listing.path;
        self.parent_path = listing.parent;
        self.entries = listing.entries;
        self.loading = false;
        self.error = None;
        if path_changed {
            self.selected_paths.clear();
            self.creating_folder = false;
            self.creating_folder_busy = false;
        } else {
            let valid: HashSet<&str> = self.entries.iter().map(|e| e.path.as_str()).collect();
            self.selected_paths
                .retain(|path| valid.contains(path.as_str()));
        }
    }

    /// 弹出后退栈顶的目标路径；若历史为空返回 `None`。
    pub fn pop_back_target(&mut self) -> Option<String> {
        self.history.pop()
    }

    /// 计算「上一级」目标路径：有显式父路径时返回父路径，否则当不在根视图时回到 `""`（「此电脑」）。
    pub fn up_target(&self) -> Option<String> {
        if self.is_at_root() {
            return None;
        }
        Some(self.parent_path.clone().unwrap_or_default())
    }

    /// 切换单条路径的勾选状态。
    pub fn toggle_select(&mut self, path: &str) {
        if !self.selected_paths.remove(path) {
            self.selected_paths.insert(path.to_owned());
        }
    }

    /// 将当前选中集替换为单一路径（供单击行选中与双击打开前保持一致视觉高亮）。
    pub fn select_only(&mut self, path: &str) {
        self.selected_paths.clear();
        self.selected_paths.insert(path.to_owned());
    }

    /// 返回当前是否已全选所有可发送条目（在「此电脑」视图下仅允许勾选非盘符或所有条目，保持直观）。
    pub fn all_selected(&self) -> bool {
        let selectable = self.selectable_count();
        selectable > 0 && self.selected_paths.len() == selectable
    }

    /// 全选或取消全选当前列表中的可发送条目（盘符不可直接整盘发送，因此排除 `Drive`）。
    pub fn toggle_select_all(&mut self) {
        if self.all_selected() {
            self.selected_paths.clear();
        } else {
            self.selected_paths = self
                .entries
                .iter()
                .filter(|entry| entry.kind != RemoteFsEntryKind::Drive)
                .map(|entry| entry.path.clone())
                .collect();
        }
    }

    /// 返回当前目录中允许被勾选发送的条目数（排除盘符）。
    pub fn selectable_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.kind != RemoteFsEntryKind::Drive)
            .count()
    }

    /// 按当前列表顺序返回已勾选路径列表，保证批量上传/下载顺序稳定可预测。
    pub fn selected_list(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|entry| self.selected_paths.contains(&entry.path))
            .map(|entry| entry.path.clone())
            .collect()
    }

    /// 判断当前窗格是否满足向对端窗格发起发送的前置条件（本侧至少选中一项且目标侧不在「此电脑」根）。
    pub fn can_send_to(&self, target_pane: &FilePaneState) -> bool {
        !self.selected_paths.is_empty() && !target_pane.is_at_root()
    }
}

/// 将文件字节数格式化为紧凑人类可读字符串（目录与盘符显示 `--`）。
pub fn format_entry_size(entry: &RemoteFsEntry) -> String {
    match entry.kind {
        RemoteFsEntryKind::Drive | RemoteFsEntryKind::Directory => "--".to_owned(),
        RemoteFsEntryKind::File => format_bytes(entry.size_bytes),
    }
}

/// 将字节大小格式化为 B / KB / MB / GB 字符串。
pub fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let val = bytes as f64;
    if val >= GIB {
        format!("{:.2} GB", val / GIB)
    } else if val >= MIB {
        format!("{:.1} MB", val / MIB)
    } else if val >= KIB {
        format!("{:.0} KB", val / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 将字节每秒吞吐率格式化为紧凑速度字符串。
pub fn format_throughput(bytes_per_sec: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let bps = bytes_per_sec as f64;
    if bps >= MIB {
        format!("{:.1} MB/s", bps / MIB)
    } else if bps >= KIB {
        format!("{:.0} KB/s", bps / KIB)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}

/// 将 Unix 秒时间戳格式化为紧凑本地日期时间（`YYYY-MM-DD HH:MM`），无效或 `0` 返回 `--`。
pub fn format_modified_time(unix_secs: i64) -> String {
    if unix_secs <= 0 {
        return "--".to_owned();
    }
    DateTime::from_timestamp(unix_secs, 0)
        .map(|dt| {
            dt.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "--".to_owned())
}

/// 返回文件浏览器「类型」列的中文语义描述（盘符 / 文件夹 / 按扩展名展示文件类型）。
pub fn format_entry_kind(entry: &RemoteFsEntry) -> String {
    match entry.kind {
        RemoteFsEntryKind::Drive => "Local disk".to_owned(),
        RemoteFsEntryKind::Directory => "Folder".to_owned(),
        RemoteFsEntryKind::File => entry
            .name
            .rsplit_once('.')
            .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 8)
            .map(|(_, ext)| format!("{} file", ext.to_ascii_uppercase()))
            .unwrap_or_else(|| "File".to_owned()),
    }
}

/// 生成路径栏可读标题：根视图显示「此电脑」，目录视图展示当前完整路径。
pub fn display_path_label(current_path: &str) -> String {
    if current_path.is_empty() {
        "This PC".to_owned()
    } else {
        current_path.to_owned()
    }
}

/// 根据剩余未传字节数与实时字节吞吐率估算剩余传输时间文本（如 `剩余 14s` / `剩余 2m 08s`）。
pub fn format_transfer_eta(remaining_bytes: u64, throughput_bytes_per_sec: u64) -> Option<String> {
    if remaining_bytes == 0 || throughput_bytes_per_sec == 0 {
        return None;
    }
    let secs = remaining_bytes.div_ceil(throughput_bytes_per_sec);
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        Some(format!("{h}h {m:02}m left"))
    } else if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        Some(format!("{m}m {s:02}s left"))
    } else {
        Some(format!("{secs}s left"))
    }
}
