/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:45 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! 主界面应用状态机与事件循环。
//!
//! 将多线程 `getattrlistbulk` 扫描器、原生 `FSEvents` 实时监听器、Arena 内存树、
//! Squarified Treemap 布局缓存以及 macOS 原生文件集成串成一套低延迟单写者状态机：
//! - `App::logic` 负责按帧时间预算（<= 8ms）增量吸收扫描批次与全部 FSEvents 对账更新；
//! - `App::ui` 负责渲染顶部工具栏、SpaceSniffer 嵌套画布、右侧大文件/实时变动抽屉和底部状态栏；
//! - 静止无动画时零重绘，有扫描进展或脉冲动画时自动切回 60fps 流畅过渡。

pub mod canvas;
pub mod sidebar;
pub mod toolbar;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{self, FontData, FontDefinitions, FontFamily, Key};

use crate::actions;
use crate::filter::FilterQuery;
use crate::model::{AppTheme, ColorMode, NodeId, NodeKind, SizeMode};
use crate::scanner::{
    ScanMessage, ScanMetricsSnapshot, ScanSession, SubtreeSnapshot, scan_subtree_snapshot,
    start_scan,
};
use crate::tree::DiskTree;
use crate::treemap::TreemapLayoutCache;
use crate::ui::canvas::{CanvasAction, FLASH_DURATION, render_treemap_canvas};
use crate::ui::sidebar::{SidebarAction, SidebarTab, TopListCache, render_sidebar};
use crate::ui::toolbar::{ToolbarAction, render_status_bar, render_top_toolbar};
use crate::volumes::{VolumeInfo, list_mounted_volumes, query_volume_for_path};
use crate::watcher::{FsWatcher, WatchUpdate};

/// 后台手动子树重扫的回传结果。
struct ManualRescanResult {
    path: PathBuf,
    snapshot: Vec<SubtreeSnapshot>,
}

/// SpaceSniffer 风格 macOS 实时磁盘空间分析主应用。
pub struct DiskSnifferApp {
    egui_ctx: egui::Context,
    tree: DiskTree,
    zoom_root: NodeId,
    selected: Option<NodeId>,
    context_target: Option<NodeId>,

    // 扫描与实时监听子系统
    scan_session: Option<ScanSession>,
    last_metrics: ScanMetricsSnapshot,
    scan_elapsed_secs: f64,
    permission_warnings: usize,
    watcher: Option<FsWatcher>,

    // 后台手动重扫子树通道
    rescan_tx: Sender<ManualRescanResult>,
    rescan_rx: Receiver<ManualRescanResult>,

    // 挂载卷缓存
    volumes: Vec<VolumeInfo>,
    current_volume: Option<VolumeInfo>,

    // SpaceSniffer 视图与过滤状态
    filter_input: String,
    filter_query: FilterQuery,
    focus_filter_next: bool,
    detail_level: u8,
    size_mode: SizeMode,
    show_cloud_overlay: bool,
    color_mode: ColorMode,
    theme: AppTheme,
    applied_theme: Option<AppTheme>,
    show_sidebar: bool,
    sidebar_tab: SidebarTab,

    // 布局与 Top 榜缓存
    layout_cache: TreemapLayoutCache,
    top_cache: TopListCache,

    // 底部轻量操作反馈提示
    toast: Option<(String, Instant)>,
}

impl DiskSnifferApp {
    /// 初始化主界面、挂载 macOS 中文字体并立即启动对目标路径的扫描与实时监听。
    pub fn new(cc: &eframe::CreationContext<'_>, initial_path: PathBuf) -> Self {
        configure_macos_cjk_fonts(&cc.egui_ctx);

        let canonical = std::fs::canonicalize(&initial_path).unwrap_or(initial_path);
        let volumes = list_mounted_volumes();
        let current_volume = query_volume_for_path(&canonical);
        let (rescan_tx, rescan_rx) = crossbeam_channel::unbounded();

        let mut app = Self {
            egui_ctx: cc.egui_ctx.clone(),
            tree: DiskTree::new(canonical.clone()),
            zoom_root: NodeId(0),
            selected: None,
            context_target: None,
            scan_session: None,
            last_metrics: ScanMetricsSnapshot::default(),
            scan_elapsed_secs: 0.0,
            permission_warnings: 0,
            watcher: None,
            rescan_tx,
            rescan_rx,
            volumes,
            current_volume,
            filter_input: String::new(),
            filter_query: FilterQuery::default(),
            focus_filter_next: false,
            detail_level: 3,
            size_mode: SizeMode::Allocated,
            show_cloud_overlay: true,
            color_mode: ColorMode::Classic,
            theme: AppTheme::Dark,
            applied_theme: None,
            show_sidebar: true,
            sidebar_tab: SidebarTab::TopFiles,
            layout_cache: TreemapLayoutCache::default(),
            top_cache: TopListCache::default(),
            toast: None,
        };

        app.start_new_scan(canonical);
        app
    }

    /// 切换根目录：安全停掉旧扫描与旧 FSEvents 流，重置内存树并开启新扫描 + 实时监控。
    fn start_new_scan(&mut self, target: PathBuf) {
        let canonical = std::fs::canonicalize(&target).unwrap_or(target);

        // 先停止旧会话，释放后台 I/O 与 FSEvents 流
        if let Some(old) = self.scan_session.take() {
            old.cancel();
        }
        self.watcher = None;

        self.tree = DiskTree::new(canonical.clone());
        self.zoom_root = self.tree.root();
        self.selected = None;
        self.context_target = None;
        self.permission_warnings = 0;
        self.scan_elapsed_secs = 0.0;
        self.last_metrics = ScanMetricsSnapshot::default();
        self.current_volume = query_volume_for_path(&canonical);
        self.layout_cache.invalidate();
        self.top_cache.invalidate();

        // 在扫描启动的同时挂载 FSEvents，杜绝「扫描刚结束前的窗口期漏掉变动」
        let wake_ctx = self.egui_ctx.clone();
        let wake_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wake_ctx.request_repaint();
        });
        self.watcher = FsWatcher::start(&canonical, Some(wake_cb));

        let session = start_scan(&canonical, None, true);
        self.scan_session = Some(session);
        self.egui_ctx.request_repaint();
    }

    /// 按帧时间预算（最多 8ms）吸收多线程扫描器发回的目录批次，保证边扫边画稳跑 60fps。
    fn drain_scan_batches(&mut self) {
        let Some(session) = &self.scan_session else {
            return;
        };

        self.last_metrics = session.metrics.snapshot();
        if !session.is_paused() {
            self.scan_elapsed_secs = session.started_at.elapsed().as_secs_f64();
        }

        let budget_start = Instant::now();
        let filter_ref = self.filter_query.is_active().then_some(&self.filter_query);
        let mut scan_finished = false;
        let mut batches_absorbed = 0usize;

        while batches_absorbed < 512 && budget_start.elapsed() < Duration::from_millis(8) {
            match session.receiver.try_recv() {
                Ok(ScanMessage::DirBatch {
                    parent_scan_id,
                    entries,
                }) => {
                    self.tree.ingest_scan_batch(
                        parent_scan_id,
                        entries,
                        filter_ref,
                        self.size_mode,
                        self.show_cloud_overlay,
                    );
                    batches_absorbed += 1;
                }
                Ok(ScanMessage::PermissionWarning { .. }) => {
                    self.permission_warnings += 1;
                }
                Ok(ScanMessage::Finished {
                    elapsed_ms,
                    cancelled,
                }) => {
                    self.scan_elapsed_secs = elapsed_ms as f64 / 1000.0;
                    self.last_metrics = session.metrics.snapshot();
                    self.tree.finalize_scan();
                    if cancelled {
                        self.set_toast("扫描已中止（已保留当前已扫视图）");
                    }
                    scan_finished = true;
                    break;
                }
                Err(_) => break,
            }
        }

        if scan_finished {
            self.scan_session = None;
            // 扫描刚完成时顺手刷新一次当前卷剩余空间
            self.current_volume = query_volume_for_path(&self.tree.root_path);
        }
    }

    /// 吸收来自 macOS FSEvents 后台队列和手动局部重扫的实时树变更。
    fn drain_live_updates(&mut self, now: Instant) {
        let mut volume_dirty = false;
        let mut pending_toast: Option<String> = None;

        {
            let filter_ref = self.filter_query.is_active().then_some(&self.filter_query);

            if let Some(watcher) = &self.watcher {
                for _ in 0..256 {
                    match watcher.receiver.try_recv() {
                        Ok(WatchUpdate::UpsertFile { path, meta }) => {
                            if self.tree.upsert_file_by_path(
                                &path,
                                &meta,
                                filter_ref,
                                self.size_mode,
                                self.show_cloud_overlay,
                                now,
                            ) {
                                volume_dirty = true;
                            }
                        }
                        Ok(WatchUpdate::Removed { path }) => {
                            if self.tree.remove_by_path(&path, now) {
                                volume_dirty = true;
                            }
                        }
                        Ok(WatchUpdate::ReplaceDir { path, snapshot }) => {
                            if self.tree.replace_dir_subtree(
                                &path,
                                snapshot,
                                filter_ref,
                                self.size_mode,
                                self.show_cloud_overlay,
                                now,
                            ) {
                                volume_dirty = true;
                            }
                        }
                        Ok(WatchUpdate::RootChanged) => {
                            pending_toast =
                                Some("检测到当前扫描根目录发生变动，建议重新扫描".to_string());
                        }
                        Err(_) => break,
                    }
                }
            }

            while let Ok(res) = self.rescan_rx.try_recv() {
                self.tree.replace_dir_subtree(
                    &res.path,
                    res.snapshot,
                    filter_ref,
                    self.size_mode,
                    self.show_cloud_overlay,
                    now,
                );
                pending_toast = Some(format!("子目录已重扫：{}", res.path.display()));
                volume_dirty = true;
            }
        }

        if let Some(msg) = pending_toast {
            self.set_toast(msg);
        }

        // 若当前 zoom_root 或选中项在实时变动中被删掉，安全回退到存活的最近祖先或根
        if self.tree.get(self.zoom_root).is_none() {
            self.zoom_root = self.tree.root();
        }
        if let Some(sel) = self.selected
            && self.tree.get(sel).is_none()
        {
            self.selected = None;
        }

        if volume_dirty {
            self.current_volume = query_volume_for_path(&self.tree.root_path);
        }
    }

    /// 触发后台单子树重扫，不阻塞渲染线程。
    fn spawn_subtree_rescan(&self, dir_path: PathBuf) {
        let tx = self.rescan_tx.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::Builder::new()
            .name("who-ate-my-ssd-subtree-rescan".to_string())
            .spawn(move || {
                if let Some(snapshot) = scan_subtree_snapshot(&dir_path, 150_000) {
                    let _ = tx.send(ManualRescanResult {
                        path: dir_path,
                        snapshot,
                    });
                    ctx.request_repaint();
                }
            })
            .ok();
    }

    /// 跳转到指定节点并高亮（如果是普通文件，则将画布缩放到其所在父目录）。
    fn locate_node(&mut self, id: NodeId) {
        let Some(node) = self.tree.get(id) else {
            return;
        };
        self.selected = Some(id);
        if node.kind == NodeKind::Dir {
            self.zoom_root = id;
        } else if node.parent.is_valid() {
            self.zoom_root = node.parent;
        }
    }

    /// 返回上一级目录。
    fn zoom_up(&mut self) {
        if self.zoom_root == self.tree.root() {
            return;
        }
        if let Some(node) = self.tree.get(self.zoom_root)
            && node.parent.is_valid()
        {
            self.zoom_root = node.parent;
        }
    }

    /// 重新解析并应用 SpaceSniffer 过滤表达式。
    fn apply_filter(&mut self, expr: String) {
        self.filter_input = expr.clone();
        self.filter_query = FilterQuery::parse(&expr);
        if self.filter_query.is_active() {
            self.tree
                .recompute_filter(&self.filter_query, self.size_mode, self.show_cloud_overlay);
        } else {
            self.tree.generation = self.tree.generation.wrapping_add(1);
        }
        self.layout_cache.invalidate();
        self.top_cache.invalidate();
    }

    /// 同步界面主题（暗夜 / 经典 SpaceSniffer 浅色）。
    fn sync_theme(&mut self, ctx: &egui::Context) {
        if self.applied_theme == Some(self.theme) {
            return;
        }
        match self.theme {
            AppTheme::Dark => {
                let mut visuals = egui::Visuals::dark();
                visuals.panel_fill = egui::Color32::from_rgb(24, 27, 34);
                visuals.window_fill = egui::Color32::from_rgb(28, 32, 40);
                ctx.set_visuals(visuals);
            }
            AppTheme::ClassicLight => {
                let mut visuals = egui::Visuals::light();
                visuals.panel_fill = egui::Color32::from_rgb(242, 238, 229);
                visuals.window_fill = egui::Color32::from_rgb(248, 245, 238);
                ctx.set_visuals(visuals);
            }
        }
        self.applied_theme = Some(self.theme);
    }

    /// 处理全局快捷键（缩放返回、细节增减、刷新、聚焦过滤框、暂停）。
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let wants_kb = ctx.egui_wants_keyboard_input();

        let (cmd_r, cmd_f, esc, backspace, plus, minus, space) = ctx.input(|i| {
            let cmd = i.modifiers.command || i.modifiers.ctrl;
            (
                (cmd && i.key_pressed(Key::R)) || i.key_pressed(Key::F5),
                cmd && i.key_pressed(Key::F),
                i.key_pressed(Key::Escape),
                !wants_kb
                    && (i.key_pressed(Key::Backspace)
                        || (i.modifiers.alt && i.key_pressed(Key::ArrowUp))
                        || (i.modifiers.command && i.key_pressed(Key::ArrowUp))),
                !wants_kb && (i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals)),
                !wants_kb && i.key_pressed(Key::Minus),
                !wants_kb && i.key_pressed(Key::Space),
            )
        });

        if cmd_r {
            let root = self.tree.root_path.clone();
            self.start_new_scan(root);
        }
        if cmd_f {
            self.focus_filter_next = true;
        }
        if esc {
            if !self.filter_input.is_empty() {
                self.apply_filter(String::new());
            } else {
                self.selected = None;
            }
        }
        if backspace {
            self.zoom_up();
        }
        if plus {
            self.detail_level = (self.detail_level + 1).min(6);
        }
        if minus {
            self.detail_level = self.detail_level.saturating_sub(1).max(1);
        }
        if space && let Some(session) = &self.scan_session {
            let next = !session.is_paused();
            session.set_paused(next);
        }
    }

    /// 设置底部临时提示条（4 秒后自动消失）。
    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }
}

impl eframe::App for DiskSnifferApp {
    /// 每帧渲染前吸收后台线程消息（即便窗口被遮挡也能持续消化扫描批次与 FSEvents）。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        self.drain_scan_batches();
        self.drain_live_updates(now);

        let has_active_flashes = self.tree.prune_flashes(now, FLASH_DURATION);
        let is_scanning = self.scan_session.is_some();

        // 自动清理过期提示
        if let Some((_, t)) = &self.toast
            && now.saturating_duration_since(*t) > Duration::from_secs(4)
        {
            self.toast = None;
        }

        // 有脉冲动效时保持 60fps 丝滑淡出；扫描中按 ~30fps 节流刷新，静止时零 CPU 消耗
        if has_active_flashes {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if is_scanning {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    /// 绘制完整应用界面。
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.sync_theme(&ctx);
        self.handle_shortcuts(&ctx);

        let now = Instant::now();
        let is_scanning = self.scan_session.is_some();
        let is_paused = self.scan_session.as_ref().is_some_and(|s| s.is_paused());
        let prev_size_mode = self.size_mode;
        let prev_cloud_overlay = self.show_cloud_overlay;

        // 1. 顶部工具栏与面包屑栏
        let mut toolbar_actions = Vec::new();
        egui::Panel::top("top_toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            toolbar_actions = render_top_toolbar(
                ui,
                &self.tree,
                self.zoom_root,
                &self.volumes,
                self.current_volume.as_ref(),
                is_scanning,
                is_paused,
                &mut self.filter_input,
                &mut self.focus_filter_next,
                &mut self.detail_level,
                &mut self.size_mode,
                &mut self.show_cloud_overlay,
                &mut self.color_mode,
                &mut self.theme,
                &mut self.show_sidebar,
                self.permission_warnings,
            );
            ui.add_space(4.0);
        });

        // 切换「物理占用 / 逻辑大小 / 云端」或「虚线显示云端」开关时重算过滤与布局缓存
        if self.size_mode != prev_size_mode || self.show_cloud_overlay != prev_cloud_overlay {
            if self.filter_query.is_active() {
                self.tree.recompute_filter(
                    &self.filter_query,
                    self.size_mode,
                    self.show_cloud_overlay,
                );
            }
            self.layout_cache.invalidate();
            self.top_cache.invalidate();
        }

        for act in toolbar_actions {
            match act {
                ToolbarAction::StartScan(path) => self.start_new_scan(path),
                ToolbarAction::RescanCurrent => {
                    let root = self.tree.root_path.clone();
                    self.start_new_scan(root);
                }
                ToolbarAction::TogglePause => {
                    if let Some(s) = &self.scan_session {
                        s.set_paused(!s.is_paused());
                    }
                }
                ToolbarAction::CancelScan => {
                    if let Some(s) = &self.scan_session {
                        s.cancel();
                    }
                }
                ToolbarAction::ZoomTo(id) => {
                    self.zoom_root = id;
                }
                ToolbarAction::ZoomUp => self.zoom_up(),
                ToolbarAction::ZoomRoot => {
                    self.zoom_root = self.tree.root();
                }
                ToolbarAction::ApplyFilter(expr) => self.apply_filter(expr),
                ToolbarAction::RefreshVolumes => {
                    self.volumes = list_mounted_volumes();
                    self.current_volume = query_volume_for_path(&self.tree.root_path);
                    self.set_toast("已刷新 macOS 挂载卷列表");
                }
            }
        }

        // 2. 底部实时指标状态栏
        let fsevents_active = self
            .watcher
            .as_ref()
            .is_some_and(|w| w.metrics.active.load(Ordering::Relaxed));
        let fsevents_updates = self
            .watcher
            .as_ref()
            .map(|w| w.metrics.reconciled_updates.load(Ordering::Relaxed))
            .unwrap_or(0);
        let toast_text = self.toast.as_ref().map(|(m, _)| m.as_str());

        egui::Panel::bottom("bottom_status_bar").show(ui, |ui| {
            ui.add_space(2.0);
            render_status_bar(
                ui,
                &self.tree,
                self.zoom_root,
                self.size_mode,
                self.filter_query.is_active(),
                self.show_cloud_overlay,
                is_scanning,
                is_paused,
                self.scan_elapsed_secs,
                self.last_metrics,
                fsevents_active,
                fsevents_updates,
                self.layout_cache.rects.len(),
                self.layout_cache.last_layout_us,
                toast_text,
            );
            ui.add_space(2.0);
        });

        // 3. 右侧可折叠大文件/实时流抽屉
        let mut sidebar_actions = Vec::new();
        if self.show_sidebar {
            egui::Panel::right("right_insight_drawer")
                .resizable(true)
                .default_size(310.0)
                .size_range(240.0..=520.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    sidebar_actions = render_sidebar(
                        ui,
                        &self.tree,
                        self.zoom_root,
                        self.selected,
                        &mut self.sidebar_tab,
                        &mut self.top_cache,
                        self.size_mode,
                        self.filter_query.is_active(),
                        self.show_cloud_overlay,
                        now,
                    );
                });
        }

        for act in sidebar_actions {
            match act {
                SidebarAction::LocateNode(id) => self.locate_node(id),
                SidebarAction::RevealInFinder(path) => {
                    if let Err(err) = actions::reveal_in_finder(&path) {
                        self.set_toast(err);
                    }
                }
                SidebarAction::ClearFeed => {
                    self.tree.activities.clear();
                }
            }
        }

        // 4. 中央 SpaceSniffer 嵌套矩形图画布
        let mut canvas_actions = Vec::new();
        egui::CentralPanel::no_frame().show(ui, |ui| {
            canvas_actions = render_treemap_canvas(
                ui,
                &self.tree,
                self.zoom_root,
                self.selected,
                &mut self.context_target,
                &mut self.layout_cache,
                self.size_mode,
                self.color_mode,
                self.theme,
                self.filter_query.is_active(),
                self.show_cloud_overlay,
                self.detail_level,
                is_scanning,
                now,
            );
        });

        for act in canvas_actions {
            match act {
                CanvasAction::Select(id) => self.selected = id,
                CanvasAction::ZoomInto(id) => {
                    self.zoom_root = id;
                    self.selected = None;
                }
                CanvasAction::ZoomUp => self.zoom_up(),
                CanvasAction::RevealInFinder(path) => {
                    if let Err(err) = actions::reveal_in_finder(&path) {
                        self.set_toast(err);
                    }
                }
                CanvasAction::OpenDefault(path) => {
                    if let Err(err) = actions::open_with_default_app(&path) {
                        self.set_toast(err);
                    }
                }
                CanvasAction::OpenInTerminal(path) => {
                    if let Err(err) = actions::open_in_terminal(&path) {
                        self.set_toast(err);
                    }
                }
                CanvasAction::CopyPath(path) => {
                    let s = path.display().to_string();
                    ctx.copy_text(s);
                    self.set_toast("已拷贝完整路径到剪贴板");
                }
                CanvasAction::RescanSubtree(path) => {
                    self.set_toast(format!("正在后台重扫：{}", path.display()));
                    self.spawn_subtree_rescan(path);
                }
                CanvasAction::MoveToTrash(path) => match actions::move_to_trash(&path) {
                    Ok(()) => {
                        // 立刻本地移除并点亮红脉冲，零等待体验（随后 FSEvents 到达时自动幂等忽略）
                        self.tree.remove_by_path(&path, Instant::now());
                        if self.tree.get(self.zoom_root).is_none() {
                            self.zoom_root = self.tree.root();
                        }
                        self.selected = None;
                        self.current_volume = query_volume_for_path(&self.tree.root_path);
                        self.set_toast(format!(
                            "已安全移入废纸篓：{}",
                            path.file_name().and_then(|s| s.to_str()).unwrap_or("项目")
                        ));
                    }
                    Err(err) => self.set_toast(err),
                },
            }
        }
    }
}

/// 加载 macOS 系统内置中文字体作为默认回退字体，确保中文界面与中/日/韩文件名清晰无方块。
///
/// 按优先级依次探测常见系统字体路径（兼容 macOS Sonoma/Sequoia/Tahoe 及更新版本），
/// 一旦命中即挂载到 Proportional 与 Monospace 字体族尾部。
fn configure_macos_cjk_fonts(ctx: &egui::Context) {
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Supplemental/PingFang.ttc",
        "/System/Library/Fonts/Supplemental/Songti.ttc",
    ];

    for path in CANDIDATES {
        if Path::new(path).exists()
            && let Ok(bytes) = std::fs::read(path)
        {
            let mut fonts = FontDefinitions::default();
            fonts.font_data.insert(
                "macos_cjk".to_owned(),
                Arc::new(FontData::from_owned(bytes)),
            );

            if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
                fam.push("macos_cjk".to_owned());
            }
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
                fam.push("macos_cjk".to_owned());
            }
            ctx.set_fonts(fonts);
            return;
        }
    }
}
