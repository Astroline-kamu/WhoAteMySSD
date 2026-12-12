/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:09 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! 核心数据模型、枚举与格式化工具。
//!
//! 集中定义节点标识、节点类型、文件分类着色、体积口径、界面主题以及
//! 面向中文界面的字节数/时间间隔/吞吐率格式化函数，供扫描器、内存树、
//! 布局引擎与 GUI 共享。

use std::time::{SystemTime, UNIX_EPOCH};

/// 扁平 Arena 内存树中的节点索引。
///
/// 采用 32 位索引替代 64 位指针，单索引仅占 4 字节，最高可容纳 40 亿个节点，
/// 同时彻底消除自引用指针与堆碎片问题。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NodeId(pub u32);

impl NodeId {
    /// 空节点哨兵值，等价于链表中的 null。
    pub const NONE: Self = Self(u32::MAX);

    /// 判断当前索引是否指向有效槽位。
    #[inline]
    pub const fn is_valid(self) -> bool {
        self.0 != u32::MAX
    }

    /// 转为数组下标。
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// 文件系统节点类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NodeKind {
    /// 普通文件（对应 Darwin `VREG`）。
    File = 0,
    /// 目录（对应 Darwin `VDIR`）。
    Dir = 1,
    /// 符号链接（对应 Darwin `VLNK`）。
    Symlink = 2,
    /// 其他特殊节点（块设备、字符设备、FIFO、Socket 等）。
    Other = 3,
}

/// 按扩展名归类的文件大类，用于 SpaceSniffer 视图中的「文件类型」着色模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FileCategory {
    /// 目录容器。
    Directory = 0,
    /// 视频与音频媒体文件。
    Media = 1,
    /// 图片与矢量设计稿。
    Image = 2,
    /// 压缩包与归档文件。
    Archive = 3,
    /// 磁盘镜像、虚拟机磁盘与安装包（macOS 空间大户，如 `.dmg` / `.iso` / `.vmdk` / `.pkg`）。
    DiskImage = 4,
    /// 源码、配置与脚本文件。
    Code = 5,
    /// 文档、PDF 与表格。
    Document = 6,
    /// 二进制可执行文件、动态库、模型权重与构建产物。
    Binary = 7,
    /// 其他未归类文件。
    Other = 8,
}

impl FileCategory {
    /// 根据文件名后缀零分配推断文件分类。
    ///
    /// - `name`: 文件名（不含路径）
    /// - 返回对应 `FileCategory`，大小写不敏感。
    pub fn from_filename(name: &str) -> Self {
        let Some(dot) = name.rfind('.') else {
            return Self::Other;
        };
        if dot == 0 || dot + 1 >= name.len() {
            return Self::Other;
        }
        let ext = &name[dot + 1..];

        // 采用栈上小缓冲区做 ASCII 小写折叠，避免扫描百万文件时反复分配临时 String
        let mut lower_buf = [0u8; 16];
        let bytes = ext.as_bytes();
        if bytes.len() > lower_buf.len() {
            return Self::Other;
        }
        for (dst, &b) in lower_buf.iter_mut().zip(bytes.iter()) {
            *dst = b.to_ascii_lowercase();
        }
        let ext_lower = std::str::from_utf8(&lower_buf[..bytes.len()]).unwrap_or("");

        match ext_lower {
            "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "m4v" | "m2ts" | "mp3" | "flac"
            | "wav" | "aac" | "m4a" | "ogg" | "opus" | "aiff" => Self::Media,

            "png" | "jpg" | "jpeg" | "webp" | "gif" | "heic" | "heif" | "bmp" | "tiff" | "tif"
            | "svg" | "psd" | "ai" | "raw" | "cr2" | "nef" | "dng" | "ico" | "icns" => Self::Image,

            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "lz4" | "jar"
            | "war" | "whl" => Self::Archive,

            "dmg" | "iso" | "img" | "pkg" | "mpkg" | "sparseimage" | "sparsebundle" | "vmdk"
            | "vdi" | "qcow2" | "vhd" | "vhdx" | "ova" | "ipsw" => Self::DiskImage,

            "rs" | "c" | "cc" | "cpp" | "h" | "hpp" | "m" | "mm" | "swift" | "py" | "js"
            | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "java" | "kt" | "go" | "rb" | "php" | "sh"
            | "zsh" | "bash" | "sql" | "json" | "yaml" | "yml" | "toml" | "xml" | "html"
            | "css" | "scss" | "vue" | "svelte" | "proto" | "gradle" | "cmake" => Self::Code,

            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "md" | "txt" | "rtf"
            | "csv" | "epub" | "pages" | "numbers" | "key" | "log" => Self::Document,

            "dylib" | "so" | "a" | "o" | "rlib" | "rmeta" | "d" | "wasm" | "exe" | "dll"
            | "bin" | "gguf" | "safetensors" | "pt" | "pth" | "onnx" | "ckpt" | "sqlite" | "db"
            | "pack" | "idx" => Self::Binary,

            _ => Self::Other,
        }
    }

    /// 返回分类的中文名称，用于界面图例与详情浮卡。
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Directory => "文件夹",
            Self::Media => "音视频",
            Self::Image => "图片",
            Self::Archive => "压缩包",
            Self::DiskImage => "镜像/安装包",
            Self::Code => "代码/配置",
            Self::Document => "文档/日志",
            Self::Binary => "二进制/模型/库",
            Self::Other => "其他文件",
        }
    }
}

/// 体积统计口径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeMode {
    /// 磁盘实际物理分配大小（APFS `ATTR_FILE_DATAALLOCSIZE + ATTR_FILE_RSRCALLOCSIZE`），
    /// 自动剔除 `SF_DATALESS` 云端占位文件，准确反映本地 SSD 真实空间消耗。
    Allocated,
    /// 本地已下载文件的逻辑字节大小（不含 `SF_DATALESS` / `.icloud` 纯云端占位文件）。
    Logical,
    /// 仅统计未下载到本地的云端占位文件逻辑体积（iCloud Drive / OneDrive / Dropbox 等 `SF_DATALESS` 对象），
    /// 全程只读元数据、不触发任何云端下载。
    CloudOnly,
}

impl SizeMode {
    /// 中文标签。
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Allocated => "物理占用",
            Self::Logical => "逻辑大小",
            Self::CloudOnly => "☁ 云端未下载",
        }
    }
}

/// Treemap 方块着色模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    /// 经典 SpaceSniffer 风格：目录为暖棕/深褐套框，文件为冷蓝/灰青色块，一眼区分层级。
    Classic,
    /// 按文件扩展名大类着色，方便迅速辨认视频、压缩包、镜像与构建产物。
    ByCategory,
    /// 按文件最后修改时间着色（越新越暖亮，越久越冷暗），一眼揪出陈年僵尸大文件。
    ByAge,
}

impl ColorMode {
    /// 中文标签。
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Classic => "经典层级",
            Self::ByCategory => "文件类型",
            Self::ByAge => "修改热度",
        }
    }
}

/// 界面视觉主题。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppTheme {
    /// 深色高对比专业主题（适合长时间盯盘）。
    Dark,
    /// 致敬 SpaceSniffer 原版的暖浅色经典主题。
    ClassicLight,
}

impl AppTheme {
    /// 中文标签。
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Dark => "暗夜",
            Self::ClassicLight => "经典浅色",
        }
    }
}

/// 实时变动类型，用于 Treemap 脉冲高亮动画与右侧实时活动流。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashKind {
    /// 文件或目录新增 / 体积增长。
    Grow,
    /// 文件修改 / 体积缩小。
    Shrink,
    /// 文件或目录被删除。
    Remove,
}

/// 获取用于界面展示的友好名称。
///
/// 旧版 iCloud 存根在磁盘上的真实文件名形如 `.Movie.mkv.icloud`；界面展示时剥离前导点与 `.icloud`
/// 后缀以便一眼辨认原文件名，而底层路径与访达/废纸篓操作仍严格保留真实磁盘文件名。
#[inline]
pub fn display_node_name(raw_name: &str, is_cloud_only: bool) -> &str {
    if is_cloud_only
        && let Some(without_dot) = raw_name.strip_prefix('.')
        && let Some(clean) = without_dot.strip_suffix(".icloud")
        && !clean.is_empty()
    {
        return clean;
    }
    raw_name
}

/// 获取当前 Unix 时间戳（秒）。
#[inline]
pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 将字节数格式化为易读的人类单位（采用 1024 进制 IEC 常见写法，保留合适小数位）。
///
/// - `bytes`: 字节数
/// - 返回如 `"0 B"`、`"842 KB"`、`"1.42 GB"` 的字符串。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut unit_idx = 0usize;
    while val >= 1024.0 && unit_idx + 1 < UNITS.len() {
        val /= 1024.0;
        unit_idx += 1;
    }
    if val >= 100.0 {
        format!("{val:.0} {}", UNITS[unit_idx])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[unit_idx])
    } else {
        format!("{val:.2} {}", UNITS[unit_idx])
    }
}

/// 将带符号的字节差值格式化为带正负号的变化量（如 `"+12.4 MB"`、`"-320 KB"`）。
pub fn format_signed_bytes(delta: i64) -> String {
    if delta == 0 {
        return "0 B".to_string();
    }
    let sign = if delta > 0 { "+" } else { "-" };
    format!("{sign}{}", format_bytes(delta.unsigned_abs()))
}

/// 将数量格式化为千分位可读字符串（如 `"142,850"`）。
pub fn format_count(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 3 {
        return s;
    }
    let mut out = String::with_capacity(len + len / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// 将 Unix 时间戳（秒）格式化为相对距今的中文时间描述（如 `"刚刚"`、`"3 小时前"`、`"28 天前"`）。
pub fn format_relative_age(mtime_secs: i64, now_secs: i64) -> String {
    if mtime_secs <= 0 {
        return "未知时间".to_string();
    }
    let diff = now_secs.saturating_sub(mtime_secs);
    if diff < 0 {
        return "未来时间".to_string();
    }
    if diff < 60 {
        return "刚刚".to_string();
    }
    if diff < 3600 {
        return format!("{} 分钟前", diff / 60);
    }
    if diff < 86_400 {
        return format!("{} 小时前", diff / 3600);
    }
    if diff < 86_400 * 30 {
        return format!("{} 天前", diff / 86_400);
    }
    if diff < 86_400 * 365 {
        return format!("{} 个月前", diff / (86_400 * 30));
    }
    let years = diff as f64 / (86_400.0 * 365.0);
    format!("{years:.1} 年前")
}
