/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:24 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! macOS CoreServices `FSEvents` 原生实时文件监听引擎。
//!
//! 相比基于 `kqueue` 的传统监听（每个目录耗一个文件描述符，上万目录直接爆掉 `EMFILE`），
//! macOS 内核 `FSEvents` 只需**单个事件流**就能以 $O(1)$ 文件描述符监控整棵目录树乃至整块 APFS 卷。
//!
//! 本模块直接通过 FFI 绑定 `CoreServices` + `CoreFoundation` + `libdispatch`：
//! 1. 在独立串行 GCD 队列中接收内核合批事件（120ms 防抖合批，兼顾瞬间响应与抗构建风暴）；
//! 2. 不盲信内核合并后的事件标志，而是在后台 GCD 线程上立即用 `getattrlist(2)` 做
//!    **stat-reconcile**（存在则校准最新物理占用/逻辑大小，不存在则发射删除，新目录/移入目录则
//!    在后台用 `getattrlistbulk` 拍一份局部快照），保证 UI 线程永不因磁盘 I/O 卡帧；
//! 3. 每次收到变更都会回调唤醒 UI 重绘，哪怕鼠标一动不动，磁盘上一有风吹草动方块也会立刻脉冲跳动。

use std::ffi::{CStr, CString, c_char, c_double, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crossbeam_channel::{Receiver, Sender};
use rustc_hash::FxHashMap;

use crate::model::NodeKind;
use crate::scanner::macos_bulk::{SingleEntryMeta, stat_single_path};
use crate::scanner::{SubtreeSnapshot, scan_subtree_snapshot};

// ============================================================================
// CoreFoundation / CoreServices FSEvents / libdispatch 原生 FFI 声明
// ============================================================================

type CFAllocatorRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFIndex = isize;
type CFTimeInterval = c_double;
type CFStringEncoding = u32;

type FSEventStreamRef = *mut c_void;
type ConstFSEventStreamRef = *const c_void;
type FSEventStreamEventId = u64;
type FSEventStreamCreateFlags = u32;
type FSEventStreamEventFlags = u32;
type DispatchQueue = *mut c_void;

const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: FSEventStreamEventId = 0xFFFF_FFFF_FFFF_FFFF;

// FSEventStreamCreateFlags
const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: FSEventStreamCreateFlags = 0x0000_0002;
const K_FS_EVENT_STREAM_CREATE_FLAG_WATCH_ROOT: FSEventStreamCreateFlags = 0x0000_0004;
const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: FSEventStreamCreateFlags = 0x0000_0010;

// FSEventStreamEventFlags
const K_FS_EVENT_FLAG_MUST_SCAN_SUB_DIRS: FSEventStreamEventFlags = 0x0000_0001;
const K_FS_EVENT_FLAG_USER_DROPPED: FSEventStreamEventFlags = 0x0000_0002;
const K_FS_EVENT_FLAG_KERNEL_DROPPED: FSEventStreamEventFlags = 0x0000_0004;
const K_FS_EVENT_FLAG_ROOT_CHANGED: FSEventStreamEventFlags = 0x0000_0020;
const K_FS_EVENT_FLAG_ITEM_CREATED: FSEventStreamEventFlags = 0x0000_0100;
const K_FS_EVENT_FLAG_ITEM_REMOVED: FSEventStreamEventFlags = 0x0000_0200;
const K_FS_EVENT_FLAG_ITEM_RENAMED: FSEventStreamEventFlags = 0x0000_0800;
const K_FS_EVENT_FLAG_ITEM_IS_DIR: FSEventStreamEventFlags = 0x0002_0000;

/// 镜像 Darwin `FSEventStreamContext`。
#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
}

type FSEventStreamCallback = extern "C" fn(
    stream_ref: ConstFSEventStreamRef,
    client_callback_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const FSEventStreamEventFlags,
    event_ids: *const FSEventStreamEventId,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: CFStringEncoding,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        callbacks: *const c_void,
    ) -> CFArrayRef;
    fn CFRelease(cf: CFTypeRef);
    static kCFTypeArrayCallBacks: c_void;
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *mut FSEventStreamContext,
        paths_to_watch: CFArrayRef,
        since_when: FSEventStreamEventId,
        latency: CFTimeInterval,
        flags: FSEventStreamCreateFlags,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, q: DispatchQueue);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueue;
    fn dispatch_release(object: *mut c_void);
}

// ============================================================================
// 对外暴露的增量同步消息与监听器句柄
// ============================================================================

/// 后台 `stat-reconcile` 完毕后送往内存树的增量指令。
#[derive(Debug)]
pub enum WatchUpdate {
    /// 单个文件/符号链接的新建或体积变化。
    UpsertFile {
        path: PathBuf,
        meta: SingleEntryMeta,
    },
    /// 文件或目录已从磁盘移除。
    Removed { path: PathBuf },
    /// 某棵子目录发生了新建、整目录移入或事件溢出，携带后台拍好的最新子树快照。
    ReplaceDir {
        path: PathBuf,
        snapshot: Vec<SubtreeSnapshot>,
    },
    /// 监控根路径本身被移动或删除，提示界面重新检查。
    RootChanged,
}

/// 实时监听器的原子统计计数。
#[derive(Debug, Default)]
pub struct WatchMetrics {
    pub raw_events_received: AtomicU64,
    pub reconciled_updates: AtomicU64,
    pub active: AtomicBool,
}

/// 存入 `FSEventStreamContext::info` 的回调状态体，由 `release_context` 在流彻底销毁后回收。
struct WatcherCallbackCtx {
    tx: Sender<WatchUpdate>,
    root_path: PathBuf,
    metrics: Arc<WatchMetrics>,
    stopped: Arc<AtomicBool>,
    wake_ui: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// macOS `FSEvents` 实时目录监听器。
///
/// 离开作用域时自动停止流、解绑 GCD 队列并释放全部 CoreServices 资源。
pub struct FsWatcher {
    stream: FSEventStreamRef,
    queue: DispatchQueue,
    stopped: Arc<AtomicBool>,
    /// 接收后台已完成对账的增量树更新指令。
    pub receiver: Receiver<WatchUpdate>,
    /// 实时事件计数。
    pub metrics: Arc<WatchMetrics>,
}

// FSEventStreamRef 与串行 DispatchQueue 仅在构造和 Drop 时于主控制面操作，跨线程转移安全
unsafe impl Send for FsWatcher {}

impl FsWatcher {
    /// 为指定根目录启动原生 macOS `FSEvents` 实时监控流。
    ///
    /// - `root`: 已规范化的监控根路径
    /// - `wake_ui`: 可选的 UI 唤醒回调（例如 `egui::Context::request_repaint`）
    /// - 成功返回 `Some(FsWatcher)`；若系统拒绝创建流（极少见），返回 `None`。
    pub fn start(root: &Path, wake_ui: Option<Arc<dyn Fn() + Send + Sync>>) -> Option<Self> {
        let root_path = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let root_bytes = root_path.to_string_lossy().into_owned().into_bytes();

        let (tx, rx) = crossbeam_channel::bounded::<WatchUpdate>(2048);
        let metrics = Arc::new(WatchMetrics::default());
        let stopped = Arc::new(AtomicBool::new(false));

        let cb_ctx = Box::new(WatcherCallbackCtx {
            tx,
            root_path,
            metrics: Arc::clone(&metrics),
            stopped: Arc::clone(&stopped),
            wake_ui,
        });
        let info_ptr = Box::into_raw(cb_ctx).cast::<c_void>();

        let mut context = FSEventStreamContext {
            version: 0,
            info: info_ptr,
            retain: None,
            release: Some(release_callback_ctx),
            copy_description: None,
        };

        unsafe {
            // 第一段：将监控根路径包装为 CoreFoundation 单元素数组
            let cf_path = CFStringCreateWithBytes(
                ptr::null(),
                root_bytes.as_ptr(),
                root_bytes.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            if cf_path.is_null() {
                release_callback_ctx(info_ptr);
                return None;
            }

            let values = [cf_path];
            let cf_array = CFArrayCreate(
                ptr::null(),
                values.as_ptr(),
                1,
                &kCFTypeArrayCallBacks as *const c_void,
            );
            CFRelease(cf_path);
            if cf_array.is_null() {
                release_callback_ctx(info_ptr);
                return None;
            }

            // 第二段：创建文件级 FSEventStream（120ms 内核合批窗口 + NoDefer 极速首包响应）
            let flags = K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS
                | K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER
                | K_FS_EVENT_STREAM_CREATE_FLAG_WATCH_ROOT;

            let stream = FSEventStreamCreate(
                ptr::null(),
                fsevents_callback,
                &mut context,
                cf_array,
                K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
                0.12,
                flags,
            );
            CFRelease(cf_array);

            if stream.is_null() {
                // FSEventStreamCreate 失败时未接管 context，必须手动释放避免泄漏
                release_callback_ctx(info_ptr);
                return None;
            }

            // 第三段：挂载到独立串行 GCD 队列并启动内核推送
            let q_label = CString::new("com.niyredra.who-ate-my-ssd.fsevents").unwrap();
            let queue = dispatch_queue_create(q_label.as_ptr(), ptr::null());
            if queue.is_null() {
                FSEventStreamRelease(stream);
                return None;
            }

            FSEventStreamSetDispatchQueue(stream, queue);
            if FSEventStreamStart(stream) == 0 {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
                return None;
            }

            metrics.active.store(true, Ordering::Release);

            Some(Self {
                stream,
                queue,
                stopped,
                receiver: rx,
                metrics,
            })
        }
    }
}

impl Drop for FsWatcher {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.metrics.active.store(false, Ordering::Release);
        unsafe {
            // 严格按 Apple CoreServices 文档四步停流，确保不会有回调在释构后重入
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
    }
}

/// CoreServices 流彻底销毁时调用，安全回收堆上的 Rust 上下文对象。
extern "C" fn release_callback_ctx(info: *const c_void) {
    if !info.is_null() {
        unsafe {
            drop(Box::from_raw(info as *mut WatcherCallbackCtx));
        }
    }
}

/// macOS `FSEvents` 内核推送回调（运行在独立串行 GCD 队列中）。
///
/// 窗台外头的风每吹过一次，落叶和尘土就挪一次位。它不急着凭半截响动乱猜谁走了谁来了，
/// 而是等这阵风过去那零点一秒，亲自推门瞄一眼原地还在不在、胖了还是瘦了，再把准信递回屋里。
extern "C" fn fsevents_callback(
    _stream_ref: ConstFSEventStreamRef,
    client_callback_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const FSEventStreamEventFlags,
    _event_ids: *const FSEventStreamEventId,
) {
    if client_callback_info.is_null() || num_events == 0 || event_paths.is_null() {
        return;
    }

    let ctx = unsafe { &*(client_callback_info as *const WatcherCallbackCtx) };
    if ctx.stopped.load(Ordering::Acquire) {
        return;
    }

    ctx.metrics
        .raw_events_received
        .fetch_add(num_events as u64, Ordering::Relaxed);

    let paths_ptr = event_paths as *const *const c_char;
    let flags_slice = unsafe { std::slice::from_raw_parts(event_flags, num_events) };

    // 第一段：同一回调批次内按路径去重合并标志位（例如高频写入同一日志文件）
    let mut coalesced: FxHashMap<PathBuf, FSEventStreamEventFlags> = FxHashMap::default();
    let mut root_changed = false;

    for (i, &flag) in flags_slice.iter().enumerate() {
        let c_str_ptr = unsafe { *paths_ptr.add(i) };
        if c_str_ptr.is_null() {
            continue;
        }
        let path_str = unsafe { CStr::from_ptr(c_str_ptr) }.to_string_lossy();

        if (flag & K_FS_EVENT_FLAG_ROOT_CHANGED) != 0 {
            root_changed = true;
            continue;
        }

        let pb = PathBuf::from(path_str.as_ref());
        // 仅处理位于监控根目录范围内的路径
        if !pb.starts_with(&ctx.root_path) {
            continue;
        }

        coalesced
            .entry(pb)
            .and_modify(|existing| *existing |= flag)
            .or_insert(flag);
    }

    let mut emitted_any = false;

    if root_changed {
        let _ = ctx.tx.try_send(WatchUpdate::RootChanged);
        emitted_any = true;
    }

    // 第二段：在后台线程逐条执行 stat-reconcile，彻底屏蔽 FSEvents 标志位合并带来的歧义
    for (path, flag) in coalesced {
        if ctx.stopped.load(Ordering::Acquire) {
            break;
        }

        let must_rescan = (flag
            & (K_FS_EVENT_FLAG_MUST_SCAN_SUB_DIRS
                | K_FS_EVENT_FLAG_USER_DROPPED
                | K_FS_EVENT_FLAG_KERNEL_DROPPED))
            != 0;

        if must_rescan {
            if let Some(snapshot) = scan_subtree_snapshot(&path, 50_000)
                && ctx
                    .tx
                    .try_send(WatchUpdate::ReplaceDir { path, snapshot })
                    .is_ok()
            {
                ctx.metrics
                    .reconciled_updates
                    .fetch_add(1, Ordering::Relaxed);
                emitted_any = true;
            }
            continue;
        }

        match stat_single_path(&path) {
            Ok(None) => {
                // 磁盘上已不存在该路径 -> 明确移除（无论内核传的是 Removed 还是 Renamed-Out）
                if ctx.tx.try_send(WatchUpdate::Removed { path }).is_ok() {
                    ctx.metrics
                        .reconciled_updates
                        .fetch_add(1, Ordering::Relaxed);
                    emitted_any = true;
                }
            }
            Ok(Some(meta)) => {
                if meta.kind == NodeKind::Dir {
                    // 目录新建、重命名移入，或者同时携带了目录删除+重建标记时，拉取一次局部快照
                    let dir_structure_changed = (flag
                        & (K_FS_EVENT_FLAG_ITEM_CREATED
                            | K_FS_EVENT_FLAG_ITEM_RENAMED
                            | K_FS_EVENT_FLAG_ITEM_REMOVED))
                        != 0
                        || (flag & K_FS_EVENT_FLAG_ITEM_IS_DIR) == 0;

                    if dir_structure_changed
                        && path != ctx.root_path
                        && let Some(snapshot) = scan_subtree_snapshot(&path, 40_000)
                        && ctx
                            .tx
                            .try_send(WatchUpdate::ReplaceDir { path, snapshot })
                            .is_ok()
                    {
                        ctx.metrics
                            .reconciled_updates
                            .fetch_add(1, Ordering::Relaxed);
                        emitted_any = true;
                    }
                } else if ctx
                    .tx
                    .try_send(WatchUpdate::UpsertFile { path, meta })
                    .is_ok()
                {
                    ctx.metrics
                        .reconciled_updates
                        .fetch_add(1, Ordering::Relaxed);
                    emitted_any = true;
                }
            }
            Err(_) => {
                // 临时权限不足或并发竞态失败，忽略等待后续事件
            }
        }
    }

    // 第三段：通知 GUI 立刻唤醒一帧，让脉冲动画与体积变化无延迟呈现
    if emitted_any && let Some(wake) = &ctx.wake_ui {
        wake();
    }
}
