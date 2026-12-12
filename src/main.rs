/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:49 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! `WhoAteMySSD` (`who-ate-my-ssd`) 程序入口。
//!
//! 支持两种启动形态：
//! 1. **桌面 GUI 模式（默认）**：`who-ate-my-ssd [目录路径]`，启动基于 Apple Metal (`wgpu`) 的
//!    SpaceSniffer 风格实时磁盘分析窗口；未传路径时默认分析当前用户主目录 `~`。
//! 2. **无头基准压测模式**：`who-ate-my-ssd --bench <目录路径>`，直接跑一遍完整的
//!    `getattrlistbulk` 多线程扫描 + Arena 建树流程，并在终端输出真实吞吐率、耗时、内存占用与 Top 10 大项。

use std::path::PathBuf;
use std::time::Instant;

use who_ate_my_ssd::model::{SizeMode, format_bytes, format_count};
use who_ate_my_ssd::scanner::{ScanMessage, raise_nofile_limit, start_scan};
use who_ate_my_ssd::tree::DiskTree;
use who_ate_my_ssd::ui::DiskSnifferApp;

fn main() {
    // 率先把进程最大文件描述符上限抬高，预防极端深层嵌套目录撞到默认 256 限制
    raise_nofile_limit();

    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.first().map(String::as_str) == Some("--bench") {
        let target = args
            .get(1)
            .map(PathBuf::from)
            .unwrap_or_else(default_target_dir);
        run_headless_benchmark(target);
        return;
    }

    if args.first().map(String::as_str) == Some("--help")
        || args.first().map(String::as_str) == Some("-h")
    {
        println!("WhoAteMySSD — macOS 原生底层多线程实时磁盘分析工具 (SpaceSniffer 视图)");
        println!("用法:");
        println!("  who-ate-my-ssd [目录路径]          启动实时可视化窗口（默认扫描 ~）");
        println!("  who-ate-my-ssd --bench <目录路径>  运行无头多线程扫描 + 建树吞吐压测");
        return;
    }

    let initial_path = args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(default_target_dir);

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("WhoAteMySSD — macOS 实时磁盘空间分析")
            .with_inner_size([1360.0, 860.0])
            .with_min_inner_size([860.0, 560.0]),
        ..Default::default()
    };

    if let Err(err) = eframe::run_native(
        "WhoAteMySSD",
        options,
        Box::new(move |cc| Ok(Box::new(DiskSnifferApp::new(cc, initial_path)))),
    ) {
        eprintln!("启动图形界面失败: {err}");
        std::process::exit(1);
    }
}

/// 未传入路径时默认定位当前用户的 Home 目录，打开即可见实效。
fn default_target_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// 运行无头全链路基准测试：验证真实 APFS 目录扫描速度、Arena 内存效率与去重统计。
fn run_headless_benchmark(target: PathBuf) {
    let canonical = std::fs::canonicalize(&target).unwrap_or(target);
    println!("==> 开始压测扫描: {}", canonical.display());

    let start = Instant::now();
    let session = start_scan(&canonical, None, true);
    let mut tree = DiskTree::new(canonical.clone());
    let mut perm_warnings = 0usize;

    while let Ok(msg) = session.receiver.recv() {
        match msg {
            ScanMessage::DirBatch {
                parent_scan_id,
                entries,
            } => {
                tree.ingest_scan_batch(parent_scan_id, entries, None, SizeMode::Allocated, false);
            }
            ScanMessage::PermissionWarning { .. } => {
                perm_warnings += 1;
            }
            ScanMessage::Finished { .. } => break,
        }
    }
    tree.finalize_scan();

    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64().max(0.0001);
    let m = session.metrics.snapshot();
    let root = tree.get(tree.root()).unwrap();

    println!("------------------------------------------------------------");
    println!("扫描总耗时   : {:.3} s", secs);
    println!(
        "扫描吞吐率   : {} 文件/秒 · {} 目录/秒",
        format_count((m.files_scanned as f64 / secs) as u64),
        format_count((m.dirs_scanned as f64 / secs) as u64)
    );
    println!(
        "总条目统计   : {} 文件 · {} 目录 · 内存树存活 {} 节点",
        format_count(root.file_count as u64),
        format_count(root.dir_count as u64),
        format_count(tree.alive_nodes as u64)
    );
    println!(
        "磁盘体积汇总 : 物理占用 {} | 本地逻辑 {} | 云端未下载 {}",
        format_bytes(root.allocated_size),
        format_bytes(root.logical_size),
        format_bytes(root.cloud_size)
    );
    println!(
        "去重与跳过   : 硬链接去重 {} · 云端占位 {} · 跨卷挂载跳过 {} · 权限跳过 {}",
        format_count(m.hardlink_dups),
        format_count(m.cloud_only_files),
        format_count(m.skipped_mounts),
        format_count(perm_warnings as u64)
    );
    println!(
        "Arena 内存   : {}",
        format_bytes(tree.estimated_memory_bytes() as u64)
    );
    println!("------------------------------------------------------------");
    println!("Top 10 最大文件:");
    for (idx, (id, sz)) in tree
        .top_largest(tree.root(), SizeMode::Allocated, false, false, true, 10)
        .into_iter()
        .enumerate()
    {
        let p = tree.full_path(id);
        let rel = p.strip_prefix(&canonical).unwrap_or(&p);
        println!(
            "  {:>2}. {:>10}  {}",
            idx + 1,
            format_bytes(sz),
            rel.display()
        );
    }
}
