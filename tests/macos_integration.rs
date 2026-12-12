/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:52 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! macOS 底层能力真实集成测试。
//!
//! 直接在临时目录中构造中文文件名、符号链接、多硬链接、嵌套子目录以及实时文件增删改，
//! 逐项核对 `getattrlistbulk(2)` 字段解包精度、工作窃取扫描硬链接去重以及 `FSEvents` 实时推送闭环。

use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use who_ate_my_ssd::filter::FilterQuery;
use who_ate_my_ssd::model::{NodeKind, SizeMode};
use who_ate_my_ssd::scanner::macos_bulk::{BULK_BUFFER_SIZE, read_dir_bulk, stat_single_path};
use who_ate_my_ssd::scanner::{ScanMessage, start_scan};
use who_ate_my_ssd::tree::DiskTree;
use who_ate_my_ssd::treemap::TreemapLayoutCache;
use who_ate_my_ssd::volumes::list_mounted_volumes;
use who_ate_my_ssd::watcher::{FsWatcher, WatchUpdate};

/// 构造隔离的测试临时目录，离开作用域自动清理。
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "who_ate_my_ssd_{tag}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("创建临时目录失败");
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        Self(canonical)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_getattrlistbulk_abi_matches_lstat_and_handles_cjk() {
    let tmp = TempDirGuard::new("bulk_abi");
    let root = &tmp.0;

    // 构造普通文件、中文目录/文件、硬链接和符号链接
    let f1 = root.join("alpha.bin");
    let data = vec![0xABu8; 32 * 1024 + 123];
    fs::write(&f1, &data).unwrap();

    let f1_hard = root.join("alpha_hardlink.bin");
    fs::hard_link(&f1, &f1_hard).unwrap();

    let cjk_dir = root.join("中文测试目录");
    fs::create_dir(&cjk_dir).unwrap();
    let cjk_file = cjk_dir.join("龙鳞样本.dat");
    fs::write(&cjk_file, vec![0x5Au8; 8192]).unwrap();

    let sym = root.join("link_to_alpha");
    symlink(&f1, &sym).unwrap();

    // 调用底层 getattrlistbulk 解析根目录
    let mut buf = vec![0u8; BULK_BUFFER_SIZE];
    let mut entries = Vec::new();
    let errs = read_dir_bulk(root, &mut buf, &mut entries).expect("getattrlistbulk 失败");
    assert_eq!(errs, 0);
    assert_eq!(entries.len(), 4);

    // 逐字段核对 alpha.bin 与系统 symlink_metadata（lstat）一致
    let meta = fs::symlink_metadata(&f1).unwrap();
    let e_alpha = entries.iter().find(|e| e.name == "alpha.bin").unwrap();
    assert_eq!(e_alpha.kind, NodeKind::File);
    assert_eq!(e_alpha.logical_size, data.len() as u64);
    assert_eq!(e_alpha.file_id, meta.ino());
    assert_eq!(e_alpha.dev_id, meta.dev() as i32);
    assert_eq!(e_alpha.link_count, 2);
    assert!(e_alpha.allocated_size >= 32 * 1024);

    // 核对单路径 getattrlist 与 getattrlistbulk 完全同口径
    let single = stat_single_path(&f1).unwrap().unwrap();
    assert_eq!(single.allocated_size, e_alpha.allocated_size);
    assert_eq!(single.logical_size, e_alpha.logical_size);
    assert_eq!(single.file_id, e_alpha.file_id);
    assert_eq!(single.link_count, 2);

    // 核对目录与符号链接分类准确
    let e_dir = entries.iter().find(|e| e.name == "中文测试目录").unwrap();
    assert_eq!(e_dir.kind, NodeKind::Dir);
    let e_sym = entries.iter().find(|e| e.name == "link_to_alpha").unwrap();
    assert_eq!(e_sym.kind, NodeKind::Symlink);
    assert_eq!(e_sym.allocated_size, 0);
}

#[test]
fn test_multithreaded_scan_hardlink_dedup_and_filter() {
    let tmp = TempDirGuard::new("scan_dedup");
    let root = &tmp.0;

    let sub = root.join("nested").join("deep");
    fs::create_dir_all(&sub).unwrap();

    let payload = vec![0x42u8; 64 * 1024];
    let orig = root.join("payload.dmg");
    fs::write(&orig, &payload).unwrap();
    // 跨子目录创建硬链接，验证不会双倍计费
    let dup = sub.join("payload_link.dmg");
    fs::hard_link(&orig, &dup).unwrap();

    let small = sub.join("notes.txt");
    fs::write(&small, b"hello who-ate-my-ssd").unwrap();

    let session = start_scan(root, Some(4), true);
    let mut tree = DiskTree::new(root.clone());

    while let Ok(msg) = session.receiver.recv() {
        match msg {
            ScanMessage::DirBatch {
                parent_scan_id,
                entries,
            } => {
                tree.ingest_scan_batch(parent_scan_id, entries, None, SizeMode::Logical, false);
            }
            ScanMessage::Finished { .. } => break,
            ScanMessage::PermissionWarning { .. } => {}
        }
    }
    tree.finalize_scan();

    let snap = session.metrics.snapshot();
    assert_eq!(snap.hardlink_dups, 1, "应准确识别并去重 1 个重复硬链接");

    let root_node = tree.get(tree.root()).unwrap();
    let expected_logical = (payload.len() + b"hello who-ate-my-ssd".len()) as u64;
    assert_eq!(root_node.logical_size, expected_logical);
    assert_eq!(root_node.file_count, 3);
    assert_eq!(root_node.dir_count, 2);

    // 验证 SpaceSniffer 过滤器实时重算
    let filter = FilterQuery::parse("*.dmg >10kb");
    tree.recompute_filter(&filter, SizeMode::Logical, false);
    let root_after = tree.get(tree.root()).unwrap();
    assert_eq!(root_after.filtered_size, payload.len() as u64);
}

#[test]
fn test_cloud_placeholder_plist_size_and_dashed_treemap_overlay() {
    let tmp = TempDirGuard::new("cloud_stub");
    let root = &tmp.0;

    // 构造 16 KiB 本地文件 + 真实的 iCloud XML plist 占位存根（记录 4 GiB 云端大小）
    fs::write(root.join("local.bin"), vec![1u8; 16 * 1024]).unwrap();
    let icloud_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>NSURLNameKey</key>
    <string>big_movie.mp4</string>
    <key>NSURLFileSizeKey</key>
    <integer>4294967296</integer>
</dict>
</plist>"#;
    fs::write(root.join(".big_movie.mp4.icloud"), icloud_plist).unwrap();

    let session = start_scan(root, Some(2), true);
    let mut tree = DiskTree::new(root.clone());

    while let Ok(msg) = session.receiver.recv() {
        match msg {
            ScanMessage::DirBatch {
                parent_scan_id,
                entries,
            } => {
                tree.ingest_scan_batch(parent_scan_id, entries, None, SizeMode::Allocated, true);
            }
            ScanMessage::Finished { .. } => break,
            ScanMessage::PermissionWarning { .. } => {}
        }
    }
    tree.finalize_scan();

    let snap = session.metrics.snapshot();
    assert_eq!(snap.cloud_only_files, 1, "应识别出 1 个云端占位文件");

    let root_node = tree.get(tree.root()).unwrap();
    // 本地逻辑口径绝不混入云端占位文件
    assert_eq!(root_node.logical_size, 16 * 1024);
    // CoreFoundation 应准确提取出 plist 中的 4 GiB 云端真实大小
    assert_eq!(root_node.cloud_size, 4_294_967_296);

    // 验证开启「☁ 虚线云端」叠加时，Treemap 在本地物理模式下也会画出该云端虚线占位块
    let mut cache = TreemapLayoutCache::default();
    let canvas = eframe::egui::Rect::from_min_max(
        eframe::egui::pos2(0.0, 0.0),
        eframe::egui::pos2(1000.0, 600.0),
    );
    cache.ensure_layout(
        &tree,
        tree.root(),
        canvas,
        SizeMode::Allocated,
        false,
        true,
        3,
    );
    assert!(
        cache
            .rects
            .iter()
            .any(|r| r.is_cloud_only && r.cloud_size == 4_294_967_296),
        "开启虚线叠加后应渲染 4 GiB 云端虚线块"
    );

    // 关闭「☁ 虚线云端」后，仅保留本地实心块
    cache.ensure_layout(
        &tree,
        tree.root(),
        canvas,
        SizeMode::Allocated,
        false,
        false,
        3,
    );
    assert!(
        cache.rects.iter().all(|r| !r.is_cloud_only),
        "关闭虚线叠加后不应出现云端虚线块"
    );

    // 验证 @cloud 过滤精准命中 4 GiB 云端文件（同时验证按原名 *.mp4 也能搜到 .big_movie.mp4.icloud）
    let cloud_filter = FilterQuery::parse("@cloud *.mp4");
    tree.recompute_filter(&cloud_filter, SizeMode::CloudOnly, true);
    assert_eq!(tree.get(tree.root()).unwrap().filtered_size, 4_294_967_296);
}

#[test]
fn test_macos_volumes_enumeration() {
    let vols = list_mounted_volumes();
    assert!(!vols.is_empty(), "应至少枚举出根卷 /");
    assert!(
        vols.iter()
            .any(|v| v.mount_point == std::path::Path::new("/")),
        "卷列表中应包含根目录 /"
    );
}

#[test]
fn test_fsevents_realtime_create_grow_delete_reconcile() {
    let tmp = TempDirGuard::new("fsevents_live");
    let root = &tmp.0;

    let mut tree = DiskTree::new(root.clone());
    let watcher = FsWatcher::start(root, None).expect("启动 macOS FSEvents 监听失败");

    // 留少许时间让 FSEventStream 注册就绪
    std::thread::sleep(Duration::from_millis(200));

    let live_file = root.join("live_growth.bin");
    {
        let mut f = File::create(&live_file).unwrap();
        f.write_all(&vec![7u8; 16 * 1024]).unwrap();
        f.sync_all().unwrap();
    }

    // 等待 FSEvents 推送新建文件事件并同步到内存树
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_create = false;
    while Instant::now() < deadline {
        if let Ok(upd) = watcher.receiver.recv_timeout(Duration::from_millis(150)) {
            apply_watch_update(&mut tree, upd);
            if tree.get(tree.root()).unwrap().logical_size == 16 * 1024 {
                saw_create = true;
                break;
            }
        }
    }
    assert!(saw_create, "FSEvents 未在超时前捕获到新建文件的精确体积");

    // 删除该文件并验证内存树体积实时归零
    fs::remove_file(&live_file).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut saw_delete = false;
    while Instant::now() < deadline {
        if let Ok(upd) = watcher.receiver.recv_timeout(Duration::from_millis(150)) {
            apply_watch_update(&mut tree, upd);
            if tree.get(tree.root()).unwrap().logical_size == 0 {
                saw_delete = true;
                break;
            }
        }
    }
    assert!(saw_delete, "FSEvents 未在超时前捕获到文件删除并归零内存树");
}

fn apply_watch_update(tree: &mut DiskTree, upd: WatchUpdate) {
    let now = Instant::now();
    match upd {
        WatchUpdate::UpsertFile { path, meta } => {
            tree.upsert_file_by_path(&path, &meta, None, SizeMode::Logical, false, now);
        }
        WatchUpdate::Removed { path } => {
            tree.remove_by_path(&path, now);
        }
        WatchUpdate::ReplaceDir { path, snapshot } => {
            tree.replace_dir_subtree(&path, snapshot, None, SizeMode::Logical, false, now);
        }
        WatchUpdate::RootChanged => {}
    }
}
