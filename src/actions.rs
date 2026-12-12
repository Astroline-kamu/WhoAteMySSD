/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:27 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! macOS 原生系统集成动作模块。
//!
//! 提供访达定位（Reveal in Finder）、默认应用打开、终端打开目录、安全移入废纸篓（`trash` / `NSFileManager`），
//! 以及 macOS「完全磁盘访问权限 (Full Disk Access)」快速引导入口。

use std::path::Path;
use std::process::Command;

/// 在 macOS 访达（Finder）中高亮定位目标文件或文件夹。
pub fn reveal_in_finder(path: &Path) -> Result<(), String> {
    Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开访达失败: {e}"))
}

/// 使用 macOS 默认关联应用打开文件或文件夹。
pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    Command::new("open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开项目失败: {e}"))
}

/// 在 macOS 终端（Terminal.app）中打开指定目录（若传入文件则自动打开其父目录）。
pub fn open_in_terminal(path: &Path) -> Result<(), String> {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    Command::new("open")
        .args(["-a", "Terminal"])
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开终端失败: {e}"))
}

/// 安全将文件或目录移入 macOS 废纸篓（支持回滚恢复，绝不做不可逆 `rm -rf`）。
///
/// 底层走 macOS 原生 `NSFileManager.trashItemAtURL:resultingItemURL:error:`，
/// 移入成功后会由 FSEvents 自动触发 Treemap 实时收缩动画（调用方也可立刻同步内存树以零延迟反馈）。
pub fn move_to_trash(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|e| format!("移入废纸篓失败: {e}"))
}

/// 打开 macOS「系统设置 -> 隐私与安全性 -> 完全磁盘访问权限」面板。
///
/// 当扫描根盘 `/` 或 `~/Library` 碰到大量 TCC `EPERM` 拦截时，一键把用户带到授权页。
pub fn open_full_disk_access_settings() -> Result<(), String> {
    Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开系统设置失败: {e}"))
}

/// 打开 macOS 原生目录选择面板（`NSOpenPanel`），让用户挑任意目录开始分析。
pub fn pick_folder_dialog(initial_dir: Option<&Path>) -> Option<std::path::PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title("选择要分析的磁盘目录");
    if let Some(dir) = initial_dir
        && dir.exists()
    {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_folder()
}
