/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:10 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! macOS 挂载卷枚举模块。
//!
//! 直接调用 Darwin `getfsstat(2)` 与 `statfs(2)` 系统调用获取当前已挂载的真实磁盘卷
//! 及其 APFS 容量信息，自动剔除 `devfs`、`autofs` 以及 macOS 内部不可直接分析的
//! 系统辅助卷（Preboot/VM/Update/Hardware），为顶部卷选择栏与磁盘利用率条提供实时数据。

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// 单个 macOS 挂载卷的摘要信息。
#[derive(Debug, Clone)]
pub struct VolumeInfo {
    /// 展示给用户的卷名（例如 `"Macintosh HD"`、`"ExternalSSD"`）。
    pub display_name: String,
    /// 挂载点路径（例如 `"/"`、`"/Volumes/SamsungT7"`）。
    pub mount_point: PathBuf,
    /// 文件系统类型名（例如 `"apfs"`、`"exfat"`、`"smbfs"`）。
    pub fs_type: String,
    /// 卷总容量（字节）。
    pub total_bytes: u64,
    /// 用户可用剩余空间（字节，对应 `f_bavail * f_bsize`）。
    pub available_bytes: u64,
    /// 已用空间估算（字节，`total_bytes - available_bytes`）。
    pub used_bytes: u64,
    /// 是否为只读挂载卷。
    pub read_only: bool,
}

impl VolumeInfo {
    /// 返回已用比例（0.0 ~ 1.0）。
    pub fn used_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
    }
}

/// 枚举当前 macOS 上可供扫描分析的挂载卷列表。
///
/// 使用 `MNT_NOWAIT` 避免因断开的远程 SMB/NFS 挂载导致 UI 卡死；
/// 对于 macOS Catalina+ 拆分的只读系统卷 `/` 与数据卷 `/System/Volumes/Data`，
/// 自动合并为一条指向 `/` 的主卷并读取数据卷的真实容量，防止用户重复困惑。
pub fn list_mounted_volumes() -> Vec<VolumeInfo> {
    // 第一段：先传空指针探测挂载卷总数，再一次性拉回全部 statfs 结构体
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return fallback_volumes();
    }

    let capacity = (count as usize) + 8;
    let mut entries: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; capacity];
    let buf_bytes = (entries.len() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
    let actual = unsafe { libc::getfsstat(entries.as_mut_ptr(), buf_bytes, libc::MNT_NOWAIT) };
    if actual <= 0 {
        return fallback_volumes();
    }
    entries.truncate(actual as usize);

    // 第二段：筛选有效用户卷，跳过虚拟伪文件系统和系统内部隐藏分区
    let mut data_vol_stats: Option<(u64, u64)> = None;
    let mut result = Vec::new();

    for st in &entries {
        let fs_type = c_array_to_string(&st.f_fstypename);
        let mount_str = c_array_to_string(&st.f_mntonname);

        // 过滤内核伪文件系统与自动挂载触发器
        if matches!(
            fs_type.as_str(),
            "devfs" | "autofs" | "nullfs" | "volfs" | "fdesc"
        ) {
            continue;
        }

        let block_size = st.f_bsize as u64;
        let total = st.f_blocks.saturating_mul(block_size);
        let avail = st.f_bavail.saturating_mul(block_size);

        // 记录 /System/Volumes/Data 的真实容量，用来修正主根卷 `/` 的展示容量
        if mount_str == "/System/Volumes/Data" {
            data_vol_stats = Some((total, avail));
            continue;
        }

        // 跳过 macOS 内部固件/恢复/快照等只读系统辅助挂载点
        if mount_str.starts_with("/System/Volumes/")
            || mount_str.starts_with("/private/var/vm")
            || mount_str.starts_with("/Library/Developer/CoreSimulator")
            || mount_str.contains("/TimeMachine.localsnapshots")
        {
            continue;
        }

        // 只保留根目录 `/` 以及 `/Volumes/*` 下的外置/磁盘镜像卷
        let is_root = mount_str == "/";
        let is_external = mount_str.starts_with("/Volumes/");
        if !is_root && !is_external {
            continue;
        }

        let display_name = if is_root {
            "Macintosh HD (/)".to_string()
        } else {
            Path::new(&mount_str)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&mount_str)
                .to_string()
        };

        let read_only = (st.f_flags & (libc::MNT_RDONLY as u32)) != 0;
        let used = total.saturating_sub(avail);

        result.push(VolumeInfo {
            display_name,
            mount_point: PathBuf::from(mount_str),
            fs_type,
            total_bytes: total,
            available_bytes: avail,
            used_bytes: used,
            read_only,
        });
    }

    // 用 /System/Volumes/Data 的真实可写空间覆写 `/` 的容量读数
    if let Some((total, avail)) = data_vol_stats
        && let Some(root_vol) = result.iter_mut().find(|v| v.mount_point == Path::new("/"))
    {
        root_vol.total_bytes = total;
        root_vol.available_bytes = avail;
        root_vol.used_bytes = total.saturating_sub(avail);
        root_vol.read_only = false;
    }

    // 排序：根卷排最前，其余按卷名字母序排列
    result.sort_by(|a, b| {
        let a_root = a.mount_point == Path::new("/");
        let b_root = b.mount_point == Path::new("/");
        b_root
            .cmp(&a_root)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    if result.is_empty() {
        fallback_volumes()
    } else {
        result
    }
}

/// 查询任意路径所在磁盘卷的实时容量信息。
///
/// - `path`: 任意已存在的文件或目录路径
/// - 返回 `Some(VolumeInfo)`，失败时返回 `None`。
pub fn query_volume_for_path(path: &Path) -> Option<VolumeInfo> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let fs_type = c_array_to_string(&st.f_fstypename);
    let mount_str = c_array_to_string(&st.f_mntonname);
    let block_size = st.f_bsize as u64;
    let total = st.f_blocks.saturating_mul(block_size);
    let avail = st.f_bavail.saturating_mul(block_size);
    let used = total.saturating_sub(avail);
    let read_only = (st.f_flags & (libc::MNT_RDONLY as u32)) != 0;

    let display_name = if mount_str == "/" || mount_str == "/System/Volumes/Data" {
        "Macintosh HD".to_string()
    } else {
        Path::new(&mount_str)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&mount_str)
            .to_string()
    };

    Some(VolumeInfo {
        display_name,
        mount_point: PathBuf::from(mount_str),
        fs_type,
        total_bytes: total,
        available_bytes: avail,
        used_bytes: used,
        read_only,
    })
}

/// 将 `statfs` 中的定长 C 字符数组安全转为 UTF-8 字符串。
fn c_array_to_string(buf: &[libc::c_char]) -> String {
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len()) };
    let nul_pos = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if nul_pos < bytes.len() {
        CStr::from_bytes_with_nul(&bytes[..=nul_pos])
            .ok()
            .and_then(|s| s.to_str().ok())
            .unwrap_or("")
            .to_string()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// 当 `getfsstat` 意外不可用时，退化为仅提供根路径 `/` 的兜底项。
fn fallback_volumes() -> Vec<VolumeInfo> {
    if let Some(v) = query_volume_for_path(Path::new("/")) {
        return vec![v];
    }
    vec![VolumeInfo {
        display_name: "Macintosh HD (/)".to_string(),
        mount_point: PathBuf::from("/"),
        fs_type: "apfs".to_string(),
        total_bytes: 0,
        available_bytes: 0,
        used_bytes: 0,
        read_only: false,
    }]
}
