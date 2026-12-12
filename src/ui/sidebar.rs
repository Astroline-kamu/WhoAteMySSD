/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:42 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! 右侧可折叠洞察抽屉：Top 大文件/大目录排行榜 + FSEvents 实时磁盘变动流。
//!
//! 补齐 SpaceSniffer 纯矩形图在定位「埋得很深的单个巨型文件」和「刚才究竟是谁在疯狂写盘」
//! 时的效率盲区：点击榜单项或实时流条目即可直接定位高亮并跳入其所在目录。

use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, RichText, Stroke};

use crate::model::{FlashKind, NodeId, NodeKind, SizeMode, format_bytes, format_signed_bytes};
use crate::tree::DiskTree;

/// 侧栏当前激活的页签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    /// 最大文件排行榜。
    TopFiles,
    /// 最大目录排行榜。
    TopDirs,
    /// FSEvents 实时变动事件流。
    LiveFeed,
}

/// 侧栏点击产生的导航/操作指令。
pub enum SidebarAction {
    /// 选中并跳转视角到指定节点（若是文件则自动缩放到其父目录并高亮该文件）。
    LocateNode(NodeId),
    /// 在访达中显示。
    RevealInFinder(PathBuf),
    /// 清空活动流日志。
    ClearFeed,
}

/// 侧栏缓存的 Top 榜结果，避免每帧重新遍历整棵树。
#[derive(Default)]
pub struct TopListCache {
    last_generation: u64,
    last_scope: NodeId,
    last_tab: Option<SidebarTab>,
    last_size_mode: Option<SizeMode>,
    last_filter: bool,
    pub items: Vec<(NodeId, u64)>,
}

impl TopListCache {
    /// 仅在树版本号、视角或排序口径变化时重算前 80 名。
    pub fn ensure(
        &mut self,
        tree: &DiskTree,
        scope: NodeId,
        tab: SidebarTab,
        size_mode: SizeMode,
        filter_active: bool,
    ) {
        if tab == SidebarTab::LiveFeed {
            return;
        }
        if self.last_generation == tree.generation
            && self.last_scope == scope
            && self.last_tab == Some(tab)
            && self.last_size_mode == Some(size_mode)
            && self.last_filter == filter_active
        {
            return;
        }
        let only_files = tab == SidebarTab::TopFiles;
        self.items = tree.top_largest(scope, size_mode, filter_active, only_files, 80);
        self.last_generation = tree.generation;
        self.last_scope = scope;
        self.last_tab = Some(tab);
        self.last_size_mode = Some(size_mode);
        self.last_filter = filter_active;
    }

    /// 切目录时清空旧缓存。
    pub fn invalidate(&mut self) {
        self.last_generation = 0;
        self.items.clear();
    }
}

/// 渲染右侧可折叠洞察面板。
#[allow(clippy::too_many_arguments)]
pub fn render_sidebar(
    ui: &mut egui::Ui,
    tree: &DiskTree,
    zoom_root: NodeId,
    selected: Option<NodeId>,
    tab: &mut SidebarTab,
    top_cache: &mut TopListCache,
    size_mode: SizeMode,
    filter_active: bool,
    now: Instant,
) -> Vec<SidebarAction> {
    let mut actions = Vec::new();

    // 页签切换条
    ui.horizontal(|ui| {
        ui.selectable_value(tab, SidebarTab::TopFiles, "🔥 大文件");
        ui.selectable_value(tab, SidebarTab::TopDirs, "📁 大目录");
        let live_label = if tree.activities.is_empty() {
            "⚡ 实时变动".to_string()
        } else {
            format!("⚡ 实时 ({})", tree.activities.len())
        };
        ui.selectable_value(tab, SidebarTab::LiveFeed, live_label);
    });
    ui.separator();

    match *tab {
        SidebarTab::TopFiles | SidebarTab::TopDirs => {
            top_cache.ensure(tree, zoom_root, *tab, size_mode, filter_active);
            let scope_total = tree
                .get(zoom_root)
                .map(|n| n.effective_size(size_mode, filter_active))
                .unwrap_or(0);

            if top_cache.items.is_empty() {
                ui.add_space(16.0);
                ui.label(RichText::new("当前视角下暂无可排行项").weak());
                return actions;
            }

            let scope_path = tree.full_path(zoom_root);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for (rank, &(node_id, sz)) in top_cache.items.iter().enumerate() {
                        let Some(node) = tree.get(node_id) else {
                            continue;
                        };
                        let name = tree.name(node_id);
                        let full = tree.full_path(node_id);
                        let rel = full
                            .strip_prefix(&scope_path)
                            .unwrap_or(&full)
                            .display()
                            .to_string();
                        let ratio = if scope_total > 0 {
                            (sz as f64 / scope_total as f64).clamp(0.0, 1.0) as f32
                        } else {
                            0.0
                        };
                        let is_sel = selected == Some(node_id);

                        let frame_fill = if is_sel {
                            Color32::from_rgba_unmultiplied(80, 140, 210, 55)
                        } else {
                            Color32::TRANSPARENT
                        };

                        let resp = egui::Frame::NONE
                            .fill(frame_fill)
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!("#{}", rank + 1))
                                            .small()
                                            .weak()
                                            .monospace(),
                                    );
                                    let icon = if node.kind == NodeKind::Dir {
                                        "📁"
                                    } else {
                                        "📄"
                                    };
                                    ui.label(RichText::new(format!("{icon} {name}")).strong());
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(format_bytes(sz))
                                                    .small()
                                                    .color(Color32::from_rgb(130, 210, 175))
                                                    .strong(),
                                            );
                                        },
                                    );
                                });

                                // 占比进度条
                                let (bar_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(ui.available_width(), 4.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(
                                    bar_rect,
                                    2.0,
                                    Color32::from_rgba_unmultiplied(120, 128, 142, 45),
                                );
                                let fill_bar = egui::Rect::from_min_max(
                                    bar_rect.min,
                                    egui::pos2(
                                        bar_rect.min.x + (bar_rect.width() * ratio).max(2.0),
                                        bar_rect.max.y,
                                    ),
                                );
                                ui.painter().rect_filled(
                                    fill_bar,
                                    2.0,
                                    Color32::from_rgb(85, 165, 225),
                                );

                                ui.label(RichText::new(rel).small().weak());
                            })
                            .response
                            .interact(egui::Sense::click());

                        if resp.clicked() {
                            actions.push(SidebarAction::LocateNode(node_id));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("🎯 在矩形图中定位").clicked() {
                                actions.push(SidebarAction::LocateNode(node_id));
                                ui.close();
                            }
                            if ui.button("📂 在访达中显示").clicked() {
                                actions.push(SidebarAction::RevealInFinder(full.clone()));
                                ui.close();
                            }
                        });
                    }
                });
        }
        SidebarTab::LiveFeed => {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("磁盘写入、新建或删除会在此实时跳出")
                        .small()
                        .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !tree.activities.is_empty() && ui.small_button("清空").clicked() {
                        actions.push(SidebarAction::ClearFeed);
                    }
                });
            });
            ui.add_space(4.0);

            if tree.activities.is_empty() {
                ui.add_space(16.0);
                ui.label(
                    RichText::new("FSEvents 正在静默守望……\n一旦扫描目录内有文件增删改，左侧视图会闪烁脉冲，明细也会出现在这里。")
                        .weak()
                        .small(),
                );
                return actions;
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for act in &tree.activities {
                        let (badge_color, badge) = match act.kind {
                            FlashKind::Grow => (Color32::from_rgb(70, 215, 145), "▲"),
                            FlashKind::Shrink => (Color32::from_rgb(240, 185, 65), "▼"),
                            FlashKind::Remove => (Color32::from_rgb(240, 95, 100), "✕"),
                        };
                        let delta = match size_mode {
                            SizeMode::Allocated => act.delta_allocated,
                            SizeMode::Logical => act.delta_logical,
                        };
                        let age_secs = now.saturating_duration_since(act.timestamp).as_secs();
                        let age_label = if age_secs < 2 {
                            "刚刚".to_string()
                        } else if age_secs < 60 {
                            format!("{age_secs}秒前")
                        } else {
                            format!("{}分前", age_secs / 60)
                        };

                        let rel_path = act
                            .path
                            .strip_prefix(&tree.root_path)
                            .unwrap_or(&act.path)
                            .display()
                            .to_string();

                        let resp = egui::Frame::NONE
                            .stroke(Stroke::new(
                                0.5,
                                Color32::from_rgba_unmultiplied(120, 130, 150, 40),
                            ))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(badge).color(badge_color).strong());
                                    ui.label(RichText::new(&act.summary).small().strong());
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(RichText::new(age_label).small().weak());
                                            if delta != 0 {
                                                ui.label(
                                                    RichText::new(format_signed_bytes(delta))
                                                        .small()
                                                        .color(badge_color)
                                                        .strong(),
                                                );
                                            }
                                        },
                                    );
                                });
                                ui.label(RichText::new(rel_path).small().weak());
                            })
                            .response
                            .interact(egui::Sense::click());

                        if resp.clicked()
                            && let Some(nid) = act.node_id
                        {
                            actions.push(SidebarAction::LocateNode(nid));
                        }
                    }
                });
        }
    }

    actions
}
