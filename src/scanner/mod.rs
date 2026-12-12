/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:13 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! 无锁工作窃取多线程磁盘扫描引擎。
//!
//! 架构要点：
//! 1. **工作窃取队列**：每个扫描线程独占一个 Chase-Lev 本地双端队列，空闲时先抢全局队列，
//!    再随机窃取其他忙碌线程的深层子目录，解决单棵巨型目录树（如 `node_modules` 或 `.git`）
//!    导致核心饥饿的问题。
//! 2. **零树锁扫描**：扫描线程不碰内存树锁！每个发现的子目录现场通过原子计数器领一个
//!    `scan_id`，并立刻推给工作窃取队列；扫描结果按目录打包成 `ScanBatch` 经通道发给树所有者
//!    按帧预算增量合并，让 SpaceSniffer 视图从第 1 毫秒就能实时长出方块。
//! 3. **64 分片硬链接去重**：仅在 `link_count > 1` 时查一次分片哈希表，99.9% 的普通文件零锁直通。
//! 4. **macOS APFS 边界护栏**：依托 `getattrlistbulk` 直接返回的 `DIR_MNTSTATUS_MNTPOINT` 与
//!    `SF_FIRMLINK` 标志，扫描 `/` 时自然穿透 `/Users` 等 firmlink，同时准确避开
//!    `/System/Volumes/Data`、`/Volumes/*` 与 `/dev`，彻底杜绝双倍计费与跨卷死循环。

pub mod macos_bulk;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};
use crossbeam_deque::{Injector, Steal, Stealer, Worker};
use rustc_hash::FxHashSet;

use crate::model::NodeKind;
use crate::scanner::macos_bulk::{BULK_BUFFER_SIZE, BulkEntry, read_dir_bulk, stat_single_path};

/// 扫描根节点的固定 `scan_id`。
pub const ROOT_SCAN_ID: u64 = 0;

/// 单条发往内存树的已扫描目录项。
#[derive(Debug, Clone)]
pub struct ScannedEntry {
    /// 目录项名。
    pub name: String,
    /// 节点类型。
    pub kind: NodeKind,
    /// 若本条是目录且需要继续下钻，为其预分配的全局唯一 `scan_id`；文件或跳过项为 0。
    pub child_scan_id: u64,
    /// 物理占用字节数（重复硬链接已归零，避免总占用超算）。
    pub allocated_size: u64,
    /// 逻辑字节数（重复硬链接已归零）。
    pub logical_size: u64,
    /// 最后修改时间戳（Unix 秒）。
    pub mtime_secs: i64,
    /// 节点 inode。
    pub file_id: u64,
    /// 设备号。
    pub dev_id: i32,
    /// 是否为已被统计过的重复硬链接副本。
    pub is_hardlink_dup: bool,
    /// 是否为未下载到本地的云端占位文件（`SF_DATALESS` / `.icloud`）。
    pub is_cloud_only: bool,
    /// 是否隐藏项。
    pub is_hidden: bool,
}

/// 扫描线程发往树合并器的增量消息。
#[derive(Debug)]
pub enum ScanMessage {
    /// 单个目录下的完整一批子项。
    DirBatch {
        /// 所属父目录的 `scan_id`。
        parent_scan_id: u64,
        /// 该目录下的全部有效条目。
        entries: Vec<ScannedEntry>,
    },
    /// 某条路径权限不足或读取失败（仅保留前少量样例供界面排查 TCC 权限）。
    PermissionWarning { path: PathBuf, errno: i32 },
    /// 全盘或指定目录扫描结束（正常结束或用户主动取消）。
    Finished { elapsed_ms: u64, cancelled: bool },
}

/// 扫描器实时原子统计指标，UI 线程可每帧无锁读取。
#[derive(Debug, Default)]
pub struct ScanMetrics {
    pub files_scanned: AtomicU64,
    pub dirs_scanned: AtomicU64,
    pub bytes_allocated: AtomicU64,
    pub bytes_logical: AtomicU64,
    pub error_count: AtomicU64,
    pub skipped_mounts: AtomicU64,
    pub hardlink_dups: AtomicU64,
    pub cloud_only_files: AtomicU64,
    pub cloud_only_bytes: AtomicU64,
    pub active_workers: AtomicUsize,
    pub finished: AtomicBool,
}

impl ScanMetrics {
    /// 读取当前各项指标的瞬时快照。
    pub fn snapshot(&self) -> ScanMetricsSnapshot {
        ScanMetricsSnapshot {
            files_scanned: self.files_scanned.load(Ordering::Relaxed),
            dirs_scanned: self.dirs_scanned.load(Ordering::Relaxed),
            bytes_allocated: self.bytes_allocated.load(Ordering::Relaxed),
            bytes_logical: self.bytes_logical.load(Ordering::Relaxed),
            error_count: self.error_count.load(Ordering::Relaxed),
            skipped_mounts: self.skipped_mounts.load(Ordering::Relaxed),
            hardlink_dups: self.hardlink_dups.load(Ordering::Relaxed),
            cloud_only_files: self.cloud_only_files.load(Ordering::Relaxed),
            cloud_only_bytes: self.cloud_only_bytes.load(Ordering::Relaxed),
            active_workers: self.active_workers.load(Ordering::Relaxed),
            finished: self.finished.load(Ordering::Acquire),
        }
    }
}

/// 用于界面渲染的无锁指标快照。
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanMetricsSnapshot {
    pub files_scanned: u64,
    pub dirs_scanned: u64,
    pub bytes_allocated: u64,
    pub bytes_logical: u64,
    pub error_count: u64,
    pub skipped_mounts: u64,
    pub hardlink_dups: u64,
    pub cloud_only_files: u64,
    pub cloud_only_bytes: u64,
    pub active_workers: usize,
    pub finished: bool,
}

/// 运行中的扫描会话句柄，用于拉取增量批次、读进度、暂停/取消。
pub struct ScanSession {
    /// 接收目录批次与结束信号的通道。
    pub receiver: Receiver<ScanMessage>,
    /// 实时原子进度指标。
    pub metrics: Arc<ScanMetrics>,
    /// 扫描起始时间。
    pub started_at: Instant,
    /// 规范化后的根扫描路径。
    pub root_path: PathBuf,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    wake_pair: Arc<(Mutex<()>, Condvar)>,
}

impl ScanSession {
    /// 请求中止当前扫描，工作线程会在完成手头单次系统调用后立即收工。
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Release);
        self.pause_flag.store(false, Ordering::Release);
        let (_guard, cvar) = &*self.wake_pair;
        cvar.notify_all();
    }

    /// 切换暂停/继续状态。
    pub fn set_paused(&self, paused: bool) {
        self.pause_flag.store(paused, Ordering::Release);
        if !paused {
            let (_guard, cvar) = &*self.wake_pair;
            cvar.notify_all();
        }
    }

    /// 查询当前是否处于暂停状态。
    pub fn is_paused(&self) -> bool {
        self.pause_flag.load(Ordering::Acquire)
    }

    /// 查询是否已被请求取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::Acquire)
    }
}

impl Drop for ScanSession {
    fn drop(&mut self) {
        // 会话句柄丢弃时自动通知后台线程收尾，防止切换目录后旧线程白耗磁盘 I/O
        self.cancel();
    }
}

/// 单个分片的 `(dev_id, file_id)` 互斥集合别名。
type InodeShard = Mutex<FxHashSet<(i32, u64)>>;

/// 64 分片 `(dev_id, file_id)` 并发去重集合。
///
/// 用于硬链接去重与已访问目录防环。每个分片独立加锁，碰撞概率压到 1/64；
/// 硬链接路径只有在 `link_count > 1` 时才进来，绝大多数普通文件压根不碰它。
struct ShardedInodeSet {
    shards: Box<[InodeShard]>,
}

impl ShardedInodeSet {
    fn new() -> Self {
        let shards = (0..64)
            .map(|_| Mutex::new(FxHashSet::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { shards }
    }

    /// 插入 `(dev_id, file_id)`；若之前不存在返回 `true`，已存在返回 `false`。
    #[inline]
    fn insert(&self, dev_id: i32, file_id: u64) -> bool {
        let hash = (dev_id as u64) ^ file_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let idx = (hash as usize) & 63;
        let mut guard = self.shards[idx].lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((dev_id, file_id))
    }
}

/// 工作窃取队列中的单个目录任务。
struct DirTask {
    scan_id: u64,
    path: PathBuf,
}

/// 跨线程共享的扫描上下文。
struct SharedScanState {
    injector: Injector<DirTask>,
    pending_dirs: AtomicUsize,
    next_scan_id: AtomicU64,
    cancel_flag: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    metrics: Arc<ScanMetrics>,
    hardlinks: ShardedInodeSet,
    visited_dirs: ShardedInodeSet,
    wake_pair: Arc<(Mutex<()>, Condvar)>,
    warnings_sent: AtomicUsize,
    stay_on_volume: bool,
    root_is_slash: bool,
}

/// 进程启动时抬高 `RLIMIT_NOFILE`，避免在大型磁盘或系统默认 256 限制下出现 `EMFILE`。
pub fn raise_nofile_limit() {
    unsafe {
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) == 0 {
            let target = 8192u64.min(rlim.rlim_max);
            if rlim.rlim_cur < target {
                rlim.rlim_cur = target;
                let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &rlim);
            }
        }
    }
}

/// 启动一次多线程无锁工作窃取磁盘扫描。
///
/// - `root`: 目标目录或卷挂载点（会自动 canonicalize，保证与 macOS FSEvents 路径完全对齐）
/// - `num_threads`: 可选工作线程数；为 `None` 时自动按 Apple Silicon 核心数调优（上限 12 线程）
/// - `stay_on_volume`: 是否自动跳过其他挂载点（默认 `true`，避免扫描 `/` 时误入外接盘与 `/System/Volumes/Data`）
/// - 返回 `ScanSession`，调用方立即即可消费实时 `DirBatch`。
pub fn start_scan(root: &Path, num_threads: Option<usize>, stay_on_volume: bool) -> ScanSession {
    // 规范化根路径，消除 `/tmp -> /private/tmp` 之类符号链接前缀偏差
    let root_path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let root_is_slash = root_path == Path::new("/");

    let cpu_count = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8);
    // APFS NVMe 队列在 8~12 并发 getattrlistbulk 时吞吐趋于饱和，再高反而增加内核 VFS 锁争用
    let worker_count = num_threads.unwrap_or_else(|| cpu_count.clamp(4, 12));

    // 有界通道防止扫描速度远超 UI 渲染时内存无限制堆积，4096 个目录批次足以提供充足背压缓冲
    let (tx, rx) = crossbeam_channel::bounded::<ScanMessage>(4096);
    let metrics = Arc::new(ScanMetrics::default());
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let pause_flag = Arc::new(AtomicBool::new(false));
    let wake_pair = Arc::new((Mutex::new(()), Condvar::new()));

    let visited_dirs = ShardedInodeSet::new();
    // 把根目录本身的 (dev, ino) 先登记进已访问集合，杜绝任何环路回到根
    if let Ok(Some(root_meta)) = stat_single_path(&root_path) {
        visited_dirs.insert(root_meta.dev_id, root_meta.file_id);
    }

    let state = Arc::new(SharedScanState {
        injector: Injector::new(),
        pending_dirs: AtomicUsize::new(1),
        next_scan_id: AtomicU64::new(ROOT_SCAN_ID + 1),
        cancel_flag: Arc::clone(&cancel_flag),
        pause_flag: Arc::clone(&pause_flag),
        metrics: Arc::clone(&metrics),
        hardlinks: ShardedInodeSet::new(),
        visited_dirs,
        wake_pair: Arc::clone(&wake_pair),
        warnings_sent: AtomicUsize::new(0),
        stay_on_volume,
        root_is_slash,
    });

    state.injector.push(DirTask {
        scan_id: ROOT_SCAN_ID,
        path: root_path.clone(),
    });

    let started_at = Instant::now();

    // 为所有工作线程预创建本地队列并分发各自可见的 Stealer 句柄
    let mut workers = Vec::with_capacity(worker_count);
    let mut stealers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let w = Worker::<DirTask>::new_lifo();
        stealers.push(w.stealer());
        workers.push(w);
    }
    let stealers = Arc::new(stealers);

    // 单独起一个轻量的协调线程等待全体 worker 完工并发送 Finished 信号
    let coord_state = Arc::clone(&state);
    let coord_tx = tx.clone();
    thread::Builder::new()
        .name("who-ate-my-ssd-scan-coord".to_string())
        .spawn(move || {
            let mut handles = Vec::with_capacity(worker_count);
            for (worker_idx, local_worker) in workers.into_iter().enumerate() {
                let st = Arc::clone(&coord_state);
                let all_stealers = Arc::clone(&stealers);
                let batch_tx = tx.clone();
                let h = thread::Builder::new()
                    .name(format!("who-ate-my-ssd-worker-{worker_idx}"))
                    .spawn(move || {
                        worker_loop(worker_idx, local_worker, &all_stealers, &st, &batch_tx);
                    });
                if let Ok(handle) = h {
                    handles.push(handle);
                }
            }
            // 扔掉协调者手里的发送端副本，确保收尾干净
            drop(tx);

            for h in handles {
                let _ = h.join();
            }

            let elapsed_ms = started_at.elapsed().as_millis() as u64;
            let cancelled = coord_state.cancel_flag.load(Ordering::Acquire);
            coord_state.metrics.finished.store(true, Ordering::Release);
            let _ = coord_tx.send(ScanMessage::Finished {
                elapsed_ms,
                cancelled,
            });
        })
        .expect("创建扫描协调线程失败");

    ScanSession {
        receiver: rx,
        metrics,
        started_at,
        root_path,
        cancel_flag,
        pause_flag,
        wake_pair,
    }
}

/// 单个工作线程主循环：本地 LIFO 弹任务 -> 窃取 -> `getattrlistbulk` -> 投递子目录与批次。
///
/// 退潮后的泠镜河滩上，鱼群全缩在深浅不一的水洼里。谁手边那洼摸空了，不必站在原地等号令，
/// 直接迈步去邻近水洼兜走半网——大家各管各的一兜活，直到最后一道洼底露出来，各自收爪走人。
fn worker_loop(
    worker_idx: usize,
    local: Worker<DirTask>,
    stealers: &[Stealer<DirTask>],
    state: &SharedScanState,
    tx: &Sender<ScanMessage>,
) {
    // 每线程独占一次 64 KiB 缓冲区与解析向量，整趟扫描期间零重复分配
    let mut bulk_buf = vec![0u8; BULK_BUFFER_SIZE];
    let mut raw_entries: Vec<BulkEntry> = Vec::with_capacity(256);
    let mut spin_misses: u32 = 0;

    loop {
        if state.cancel_flag.load(Ordering::Acquire) {
            break;
        }

        // 支持用户一键暂停：挂起在条件变量上零 CPU 空转
        if state.pause_flag.load(Ordering::Acquire) {
            let (lock, cvar) = &*state.wake_pair;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while state.pause_flag.load(Ordering::Acquire)
                && !state.cancel_flag.load(Ordering::Acquire)
            {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            continue;
        }

        // 第一段：优先弹本地 LIFO 队列（热缓存局部性最好），空了再抢全局/窃取兄弟队列
        let maybe_task = pop_or_steal(worker_idx, &local, &state.injector, stealers);

        let Some(task) = maybe_task else {
            if state.pending_dirs.load(Ordering::Acquire) == 0 {
                break;
            }
            spin_misses += 1;
            if spin_misses < 24 {
                thread::yield_now();
            } else {
                // 连续多次抢不到任务后短时挂起，等待新子目录入队或全体收工唤醒
                let (lock, cvar) = &*state.wake_pair;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if state.pending_dirs.load(Ordering::Acquire) > 0
                    && !state.cancel_flag.load(Ordering::Acquire)
                {
                    let _ = cvar.wait_timeout(guard, std::time::Duration::from_millis(2));
                }
                spin_misses = 0;
            }
            continue;
        };

        spin_misses = 0;
        state.metrics.active_workers.fetch_add(1, Ordering::Relaxed);
        process_directory(task, &local, state, tx, &mut bulk_buf, &mut raw_entries);
        state.metrics.active_workers.fetch_sub(1, Ordering::Relaxed);

        // 本目录彻底扫描并入队完毕后扣减 pending_dirs；归零时唤醒全部待命线程收工
        let remaining = state.pending_dirs.fetch_sub(1, Ordering::AcqRel) - 1;
        if remaining == 0 {
            let (_lock, cvar) = &*state.wake_pair;
            cvar.notify_all();
        }
    }
}

/// 从本地队列、全局注入器或同僚工作线程窃取一个待扫描目录任务。
#[inline]
fn pop_or_steal(
    self_idx: usize,
    local: &Worker<DirTask>,
    injector: &Injector<DirTask>,
    stealers: &[Stealer<DirTask>],
) -> Option<DirTask> {
    if let Some(task) = local.pop() {
        return Some(task);
    }

    loop {
        match injector.steal_batch_and_pop(local) {
            Steal::Success(task) => return Some(task),
            Steal::Retry => continue,
            Steal::Empty => break,
        }
    }

    let len = stealers.len();
    if len <= 1 {
        return None;
    }

    // 从不同偏移起手轮询窃取，避免所有空闲线程扎堆撞向 0 号线程
    for offset in 1..len {
        let victim = (self_idx + offset) % len;
        loop {
            match stealers[victim].steal_batch_and_pop(local) {
                Steal::Success(task) => return Some(task),
                Steal::Retry => continue,
                Steal::Empty => break,
            }
        }
    }

    None
}

/// 扫描单个目录：批量拉取属性 -> 过滤挂载边界/硬链接 -> 派发子目录 -> 发送结果批次。
fn process_directory(
    task: DirTask,
    local: &Worker<DirTask>,
    state: &SharedScanState,
    tx: &Sender<ScanMessage>,
    bulk_buf: &mut [u8],
    raw_entries: &mut Vec<BulkEntry>,
) {
    state.metrics.dirs_scanned.fetch_add(1, Ordering::Relaxed);

    let read_res = read_dir_bulk(&task.path, bulk_buf, raw_entries);
    let entry_errors = match read_res {
        Ok(errs) => errs,
        Err(err) => {
            state.metrics.error_count.fetch_add(1, Ordering::Relaxed);
            let errno = err.raw_os_error().unwrap_or(0);
            if (errno == libc::EACCES || errno == libc::EPERM)
                && state.warnings_sent.fetch_add(1, Ordering::Relaxed) < 32
            {
                let _ = tx.send(ScanMessage::PermissionWarning {
                    path: task.path,
                    errno,
                });
            }
            return;
        }
    };

    if entry_errors > 0 {
        state
            .metrics
            .error_count
            .fetch_add(entry_errors, Ordering::Relaxed);
    }

    if raw_entries.is_empty() {
        return;
    }

    let mut batch = Vec::with_capacity(raw_entries.len());
    let mut local_files: u64 = 0;
    let mut local_alloc: u64 = 0;
    let mut local_logical: u64 = 0;
    let mut local_dups: u64 = 0;
    let mut local_cloud_files: u64 = 0;
    let mut local_cloud_bytes: u64 = 0;
    let mut local_skipped_mounts: u64 = 0;
    let mut pushed_subdirs: usize = 0;

    for entry in raw_entries.drain(..) {
        match entry.kind {
            NodeKind::Dir => {
                // 纯云端未物化的 dataless 目录绝不下钻，避免 open() 触发 FileProvider 枚举或拉取云端目录树
                if entry.is_cloud_only {
                    continue;
                }
                let child_path = join_raw_path(&task.path, &entry.raw_name);

                // macOS 边界防护：跳过其他挂载点、autofs 触发器，以及扫描 `/` 时的重复数据卷/虚拟目录
                if should_skip_directory(&child_path, &entry, state) {
                    local_skipped_mounts += 1;
                    continue;
                }

                // Firmlink 在 getattrlistbulk 中返回的是源端 inode，下钻前若非 firmlink 则先登记防环
                if !entry.is_firmlink && !state.visited_dirs.insert(entry.dev_id, entry.file_id) {
                    continue;
                }

                let child_scan_id = state.next_scan_id.fetch_add(1, Ordering::Relaxed);

                // 先增 pending_dirs 再推入队列，绝不能颠倒顺序，否则其他线程可能误判已完工
                state.pending_dirs.fetch_add(1, Ordering::AcqRel);
                if pushed_subdirs < 2 {
                    // 把前几个子目录丢进全局注入器，让扫描初期的空闲核心迅速吃饱
                    state.injector.push(DirTask {
                        scan_id: child_scan_id,
                        path: child_path,
                    });
                } else {
                    local.push(DirTask {
                        scan_id: child_scan_id,
                        path: child_path,
                    });
                }
                pushed_subdirs += 1;

                batch.push(ScannedEntry {
                    name: entry.name,
                    kind: NodeKind::Dir,
                    child_scan_id,
                    allocated_size: 0,
                    logical_size: 0,
                    mtime_secs: entry.mtime_secs,
                    file_id: entry.file_id,
                    dev_id: entry.dev_id,
                    is_hardlink_dup: false,
                    is_cloud_only: false,
                    is_hidden: entry.is_hidden,
                });
            }
            NodeKind::File => {
                local_files += 1;
                let mut alloc = entry.allocated_size;
                let mut logical = entry.logical_size;
                let mut is_dup = false;

                if entry.is_cloud_only {
                    // 纯云端占位文件不计入本地物理/逻辑汇总，独立记入云端统计
                    alloc = 0;
                    local_cloud_files += 1;
                    local_cloud_bytes = local_cloud_bytes.saturating_add(logical);
                } else {
                    // 仅多硬链接文件进入分片去重表，保证物理空间绝不重复计费
                    if entry.link_count > 1 && !state.hardlinks.insert(entry.dev_id, entry.file_id)
                    {
                        alloc = 0;
                        logical = 0;
                        is_dup = true;
                        local_dups += 1;
                    }
                    local_alloc = local_alloc.saturating_add(alloc);
                    local_logical = local_logical.saturating_add(logical);
                }

                batch.push(ScannedEntry {
                    name: entry.name,
                    kind: NodeKind::File,
                    child_scan_id: 0,
                    allocated_size: alloc,
                    logical_size: logical,
                    mtime_secs: entry.mtime_secs,
                    file_id: entry.file_id,
                    dev_id: entry.dev_id,
                    is_hardlink_dup: is_dup,
                    is_cloud_only: entry.is_cloud_only,
                    is_hidden: entry.is_hidden,
                });
            }
            NodeKind::Symlink | NodeKind::Other => {
                local_files += 1;
                batch.push(ScannedEntry {
                    name: entry.name,
                    kind: entry.kind,
                    child_scan_id: 0,
                    allocated_size: 0,
                    logical_size: 0,
                    mtime_secs: entry.mtime_secs,
                    file_id: entry.file_id,
                    dev_id: entry.dev_id,
                    is_hardlink_dup: false,
                    is_cloud_only: false,
                    is_hidden: entry.is_hidden,
                });
            }
        }
    }

    // 批量回写原子统计指标，避免每个文件都打一次原子指令造成缓存行抖动
    if local_files > 0 {
        state
            .metrics
            .files_scanned
            .fetch_add(local_files, Ordering::Relaxed);
    }
    if local_alloc > 0 {
        state
            .metrics
            .bytes_allocated
            .fetch_add(local_alloc, Ordering::Relaxed);
    }
    if local_logical > 0 {
        state
            .metrics
            .bytes_logical
            .fetch_add(local_logical, Ordering::Relaxed);
    }
    if local_dups > 0 {
        state
            .metrics
            .hardlink_dups
            .fetch_add(local_dups, Ordering::Relaxed);
    }
    if local_cloud_files > 0 {
        state
            .metrics
            .cloud_only_files
            .fetch_add(local_cloud_files, Ordering::Relaxed);
        state
            .metrics
            .cloud_only_bytes
            .fetch_add(local_cloud_bytes, Ordering::Relaxed);
    }
    if local_skipped_mounts > 0 {
        state
            .metrics
            .skipped_mounts
            .fetch_add(local_skipped_mounts, Ordering::Relaxed);
    }

    if pushed_subdirs > 0 {
        let (_lock, cvar) = &*state.wake_pair;
        cvar.notify_all();
    }

    if !batch.is_empty() && !state.cancel_flag.load(Ordering::Acquire) {
        let _ = tx.send(ScanMessage::DirBatch {
            parent_scan_id: task.scan_id,
            entries: batch,
        });
    }
}

/// 判断目录是否属于应跳过的挂载点或 macOS 虚拟/重复卷路径。
#[inline]
fn should_skip_directory(child_path: &Path, entry: &BulkEntry, state: &SharedScanState) -> bool {
    // APFS Firmlink（如 `/Users`）虽跨到数据卷但属于本机主盘内容，不应按普通挂载点拦截
    if entry.is_firmlink {
        return false;
    }
    if state.stay_on_volume && entry.is_mount_point {
        return true;
    }
    if state.root_is_slash {
        let bytes = child_path.as_os_str().as_bytes();
        if bytes == b"/dev"
            || bytes == b"/System/Volumes/Data"
            || bytes == b"/Volumes"
            || bytes == b"/net"
            || bytes == b"/home"
        {
            return true;
        }
    }
    false
}

/// 零 UTF-8 损耗拼接父路径与子项原始字节名。
#[inline]
fn join_raw_path(parent: &Path, child_raw: &[u8]) -> PathBuf {
    let mut p = parent.to_path_buf();
    p.push(OsStr::from_bytes(child_raw));
    p
}

/// 同步扫描单棵局部子树，供 FSEvents 遇到目录新建/整目录移入/`MustScanSubDirs` 时快速对齐。
///
/// 采用单线程深度优先栈 + `getattrlistbulk`，通常几毫秒内即可完成一个新增目录的完整重扫。
#[derive(Debug, Clone)]
pub struct SubtreeSnapshot {
    pub name: String,
    pub kind: NodeKind,
    pub allocated_size: u64,
    pub logical_size: u64,
    pub mtime_secs: i64,
    pub file_id: u64,
    pub dev_id: i32,
    pub is_cloud_only: bool,
    pub is_hidden: bool,
    pub children: Vec<SubtreeSnapshot>,
}

/// 递归抓拍指定目录的实时子树快照（用于 FSEvents 局部同步与手动重扫单个目录）。
///
/// - `dir_path`: 目标目录路径
/// - `max_nodes`: 单次局部重扫的节点上限保护，防止误扫超大卷阻塞实时监听线程
/// - 返回该目录当前所有的直接与间接子项树。
pub fn scan_subtree_snapshot(dir_path: &Path, max_nodes: usize) -> Option<Vec<SubtreeSnapshot>> {
    let mut bulk_buf = vec![0u8; BULK_BUFFER_SIZE];
    let mut visited = FxHashSet::default();
    let mut hardlinks = FxHashSet::default();
    let mut remaining_budget = max_nodes;

    if let Ok(Some(meta)) = stat_single_path(dir_path) {
        visited.insert((meta.dev_id, meta.file_id));
    }

    scan_subtree_recursive(
        dir_path,
        &mut bulk_buf,
        &mut visited,
        &mut hardlinks,
        &mut remaining_budget,
    )
}

fn scan_subtree_recursive(
    dir_path: &Path,
    bulk_buf: &mut [u8],
    visited: &mut FxHashSet<(i32, u64)>,
    hardlinks: &mut FxHashSet<(i32, u64)>,
    remaining_budget: &mut usize,
) -> Option<Vec<SubtreeSnapshot>> {
    if *remaining_budget == 0 {
        return Some(Vec::new());
    }

    let mut entries = Vec::with_capacity(64);
    if read_dir_bulk(dir_path, bulk_buf, &mut entries).is_err() {
        return None;
    }

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if *remaining_budget == 0 {
            break;
        }
        *remaining_budget -= 1;

        match entry.kind {
            NodeKind::Dir => {
                if entry.is_cloud_only || (entry.is_mount_point && !entry.is_firmlink) {
                    continue;
                }
                if !entry.is_firmlink && !visited.insert((entry.dev_id, entry.file_id)) {
                    continue;
                }
                let child_path = join_raw_path(dir_path, &entry.raw_name);
                let children = scan_subtree_recursive(
                    &child_path,
                    bulk_buf,
                    visited,
                    hardlinks,
                    remaining_budget,
                )
                .unwrap_or_default();

                out.push(SubtreeSnapshot {
                    name: entry.name,
                    kind: NodeKind::Dir,
                    allocated_size: 0,
                    logical_size: 0,
                    mtime_secs: entry.mtime_secs,
                    file_id: entry.file_id,
                    dev_id: entry.dev_id,
                    is_cloud_only: false,
                    is_hidden: entry.is_hidden,
                    children,
                });
            }
            NodeKind::File => {
                let (alloc, logical) = if entry.is_cloud_only {
                    (0, entry.logical_size)
                } else if entry.link_count > 1 && !hardlinks.insert((entry.dev_id, entry.file_id)) {
                    (0, 0)
                } else {
                    (entry.allocated_size, entry.logical_size)
                };
                out.push(SubtreeSnapshot {
                    name: entry.name,
                    kind: NodeKind::File,
                    allocated_size: alloc,
                    logical_size: logical,
                    mtime_secs: entry.mtime_secs,
                    file_id: entry.file_id,
                    dev_id: entry.dev_id,
                    is_cloud_only: entry.is_cloud_only,
                    is_hidden: entry.is_hidden,
                    children: Vec::new(),
                });
            }
            NodeKind::Symlink | NodeKind::Other => {
                out.push(SubtreeSnapshot {
                    name: entry.name,
                    kind: entry.kind,
                    allocated_size: 0,
                    logical_size: 0,
                    mtime_secs: entry.mtime_secs,
                    file_id: entry.file_id,
                    dev_id: entry.dev_id,
                    is_cloud_only: false,
                    is_hidden: entry.is_hidden,
                    children: Vec::new(),
                });
            }
        }
    }

    Some(out)
}
