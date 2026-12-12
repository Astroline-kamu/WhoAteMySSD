/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 04:15 PM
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
//! 布局硬约束：
//! `egui::Panel::right` 锚定在窗口右缘，若内部任何 `ui.horizontal` 里的长文件名不做截断，
//! 面板宽度会被强行撑破并向左伸到中央画布下方导致内容被遮挡。因此本模块严格锁定
//! `panel_w`，所有标题与路径一律走 `.truncate()` 并配悬停完整路径提示，保证永不越界。

use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Color32, Layout, RichText, Stroke};

use crate::model::{
    FlashKind, NodeId, NodeKind, SizeMode, display_node_name, format_bytes, format_signed_bytes,
};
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
    last_cloud_overlay: bool,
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
        include_cloud_overlay: bool,
    ) {
        if tab == SidebarTab::LiveFeed {
            return;
        }
        if self.last_generation == tree.generation
            && self.last_scope == scope
            && self.last_tab == Some(tab)
            && self.last_size_mode == Some(size_mode)
            && self.last_filter == filter_active
            && self.last_cloud_overlay == include_cloud_overlay
        {
            return;
        }
        let only_files = tab == SidebarTab::TopFiles;
        self.items = tree.top_largest(
            scope,
            size_mode,
            filter_active,
            include_cloud_overlay,
            only_files,
            80,
        );
        self.last_generation = tree.generation;
        self.last_scope = scope;
        self.last_tab = Some(tab);
        self.last_size_mode = Some(size_mode);
        self.last_filter = filter_active;
        self.last_cloud_overlay = include_cloud_overlay;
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
    show_cloud_overlay: bool,
    now: Instant,
) -> Vec<SidebarAction> {
    let mut actions = Vec::new();

    // 第一段：锁死右侧抽屉可视宽度，彻底阻止超长电影/模型文件名把 Panel::right 向左撑出边界
    let panel_w = ui.available_width().max(200.0);
    ui.set_max_width(panel_w);

    // 页签切换条
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.selectable_value(tab, SidebarTab::TopFiles, "🔥 大文件");
        ui.selectable_value(tab, SidebarTab::TopDirs, "📁 大目录");
        let live_label = if tree.activities.is_empty() {
            "⚡ 实时".to_string()
        } else {
            format!("⚡ 实时 ({})", tree.activities.len())
        };
        ui.selectable_value(tab, SidebarTab::LiveFeed, live_label);
    });
    ui.separator();

    // 为滚动条预留 12px 右侧呼吸位
    let content_w = (panel_w - 14.0).max(160.0);

    match *tab {
        SidebarTab::TopFiles | SidebarTab::TopDirs => {
            top_cache.ensure(
                tree,
                zoom_root,
                *tab,
                size_mode,
                filter_active,
                show_cloud_overlay,
            );
            let scope_total = tree
                .get(zoom_root)
                .map(|n| n.effective_size(size_mode, filter_active, show_cloud_overlay))
                .unwrap_or(0);

            if top_cache.items.is_empty() {
                ui.add_space(16.0);
                let empty_hint = if size_mode == SizeMode::CloudOnly {
                    "当前视角下没有未下载的云端占位文件"
                } else {
                    "当前视角下暂无可排行项"
                };
                ui.label(RichText::new(empty_hint).weak());
                return actions;
            }

            let scope_path = tree.full_path(zoom_root);

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_width(panel_w)
                .show(ui, |ui| {
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);

                    // Frame 左右内边距共 12px，实际行内容宽度精准锁死
                    let row_w = (content_w - 12.0).max(120.0);

                    for (rank, &(node_id, sz)) in top_cache.items.iter().enumerate() {
                        let Some(node) = tree.get(node_id) else {
                            continue;
                        };
                        let is_pure_cloud = node.is_cloud_only()
                            || (node.kind == NodeKind::Dir
                                && node.raw_size(size_mode) == 0
                                && node.cloud_size > 0);
                        let name = display_node_name(tree.name(node_id), node.is_cloud_only());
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
                                ui.set_width(row_w);
                                ui.set_max_width(row_w);

                                // 顶部行：左起固定宽度放排名 + 截断文件名，右缘固定宽度放体积读数
                                let rank_w = 26.0;
                                let size_w = 66.0;
                                let name_w = (row_w - rank_w - size_w - 8.0).max(40.0);

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;

                                    ui.allocate_ui_with_layout(
                                        egui::vec2(rank_w, 16.0),
                                        Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!("#{}", rank + 1))
                                                        .small()
                                                        .weak()
                                                        .monospace(),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );

                                    let icon = if is_pure_cloud {
                                        "☁"
                                    } else if node.kind == NodeKind::Dir {
                                        "📁"
                                    } else {
                                        "📄"
                                    };
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(name_w, 16.0),
                                        Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(format!("{icon} {name}"))
                                                        .strong(),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );

                                    ui.allocate_ui_with_layout(
                                        egui::vec2(size_w, 16.0),
                                        Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let sz_color = if is_pure_cloud {
                                                Color32::from_rgb(115, 200, 245)
                                            } else {
                                                Color32::from_rgb(130, 210, 175)
                                            };
                                            let sz_text = if is_pure_cloud {
                                                format!("☁ {}", format_bytes(sz))
                                            } else {
                                                format_bytes(sz)
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(sz_text)
                                                        .small()
                                                        .color(sz_color)
                                                        .strong(),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                });

                                // 占比进度条（严格限定为 row_w）
                                let (bar_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(row_w, 4.0),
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
                                    if is_pure_cloud {
                                        Color32::from_rgba_unmultiplied(90, 185, 240, 140)
                                    } else {
                                        Color32::from_rgb(85, 165, 225)
                                    },
                                );

                                // 相对路径行同样严格截断，杜绝任何水平撑宽
                                ui.allocate_ui_with_layout(
                                    egui::vec2(row_w, 14.0),
                                    Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(RichText::new(&rel).small().weak())
                                                .truncate(),
                                        );
                                    },
                                );
                            })
                            .response
                            .interact(egui::Sense::click());

                        let tip = if node.is_cloud_only() {
                            format!(
                                "{}\n☁ 纯云端未下载文件（本地 0 B · 云端 {}）",
                                full.display(),
                                format_bytes(node.cloud_size)
                            )
                        } else {
                            format!(
                                "{}\n物理 {} · 逻辑 {}",
                                full.display(),
                                format_bytes(node.allocated_size),
                                format_bytes(node.logical_size)
                            )
                        };
                        let resp = resp.on_hover_text(tip);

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
                ui.set_max_width(content_w);
                ui.add(
                    egui::Label::new(RichText::new("FSEvents 实时变动流").small().weak())
                        .truncate(),
                );
                ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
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
                .max_width(panel_w)
                .show(ui, |ui| {
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);
                    let row_w = (content_w - 12.0).max(120.0);

                    for act in &tree.activities {
                        let (badge_color, badge) = match act.kind {
                            FlashKind::Grow => (Color32::from_rgb(70, 215, 145), "▲"),
                            FlashKind::Shrink => (Color32::from_rgb(240, 185, 65), "▼"),
                            FlashKind::Remove => (Color32::from_rgb(240, 95, 100), "✕"),
                        };
                        let delta = match size_mode {
                            SizeMode::Allocated => act.delta_allocated,
                            SizeMode::Logical | SizeMode::CloudOnly => act.delta_logical,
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
                                ui.set_width(row_w);
                                ui.set_max_width(row_w);

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let meta_w = if delta != 0 { 110.0 } else { 52.0 };
                                    let left_w = (row_w - meta_w - 6.0).max(50.0);

                                    ui.allocate_ui_with_layout(
                                        egui::vec2(left_w, 16.0),
                                        Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(badge).color(badge_color).strong(),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&act.summary).small().strong(),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(meta_w, 16.0),
                                        Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&age_label).small().weak(),
                                                )
                                                .truncate(),
                                            );
                                            if delta != 0 {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format_signed_bytes(delta))
                                                            .small()
                                                            .color(badge_color)
                                                            .strong(),
                                                    )
                                                    .truncate(),
                                                );
                                            }
                                        },
                                    );
                                });

                                ui.allocate_ui_with_layout(
                                    egui::vec2(row_w, 14.0),
                                    Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&rel_path).small().weak(),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            })
                            .response
                            .interact(egui::Sense::click())
                            .on_hover_text(act.path.display().to_string());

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
