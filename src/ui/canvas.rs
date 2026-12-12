/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:39 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! SpaceSniffer 风格嵌套矩形图画布渲染、交互响应、实时脉冲动效与原生右键菜单。
//!
//! 视觉与交互设计：
//! - 严格遵循「父框先绘、子块后盖」顺序，目录用暖色/深钢色带顶栏容器，文件用差异化色板，
//!   并在每个矩形内做严格 `clip_rect` 裁切，杜绝文字越界互相踩踏；
//! - FSEvents 触发文件增删改时，对应方块和所有外层目录边框会点亮一圈渐变褪色的脉冲辉光
//!   （增长=青翠、缩小=琥珀、删除=绯红），一眼捕捉磁盘正在写什么；
//! - 左键选中、双击目录缩放下钻、右键弹出 macOS 原生集成菜单（访达定位、默认打开、终端打开、
//!   拷贝路径、重扫子树、安全移入废纸篓）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Shape, Stroke,
    StrokeKind,
};

use crate::model::{
    AppTheme, ColorMode, FileCategory, FlashKind, NodeId, NodeKind, SizeMode, display_node_name,
    format_bytes, format_count, format_relative_age, now_unix_secs,
};
use crate::tree::DiskTree;
use crate::treemap::{TreemapLayoutCache, TreemapRect};

/// 实时脉冲高亮的淡出持续时长。
pub const FLASH_DURATION: Duration = Duration::from_millis(1800);

/// 画布交互产生的用户指令，返回给主状态机统一处理。
pub enum CanvasAction {
    /// 选中节点。
    Select(Option<NodeId>),
    /// 缩放进入目标目录。
    ZoomInto(NodeId),
    /// 返回上一级目录。
    ZoomUp,
    /// 在访达中显示。
    RevealInFinder(PathBuf),
    /// 用默认应用打开。
    OpenDefault(PathBuf),
    /// 在终端中打开所在目录。
    OpenInTerminal(PathBuf),
    /// 拷贝路径到剪贴板。
    CopyPath(PathBuf),
    /// 后台局部重扫指定目录。
    RescanSubtree(PathBuf),
    /// 安全移入 macOS 废纸篓。
    MoveToTrash(PathBuf),
}

/// 渲染中央 SpaceSniffer Treemap 画布。
#[allow(clippy::too_many_arguments)]
pub fn render_treemap_canvas(
    ui: &mut egui::Ui,
    tree: &DiskTree,
    zoom_root: NodeId,
    selected: Option<NodeId>,
    context_target: &mut Option<NodeId>,
    cache: &mut TreemapLayoutCache,
    size_mode: SizeMode,
    color_mode: ColorMode,
    theme: AppTheme,
    filter_active: bool,
    show_cloud_overlay: bool,
    detail_level: u8,
    is_scanning: bool,
    now: Instant,
) -> Vec<CanvasAction> {
    let mut actions = Vec::new();
    let available = ui.available_rect_before_wrap();

    // 画布底色
    let bg_color = match theme {
        AppTheme::Dark => Color32::from_rgb(16, 18, 23),
        AppTheme::ClassicLight => Color32::from_rgb(228, 224, 214),
    };
    let (rect, response) = ui.allocate_exact_size(available.size(), Sense::click());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, bg_color);

    // 刷新或命中 Treemap 布局缓存
    cache.ensure_layout(
        tree,
        zoom_root,
        rect,
        size_mode,
        filter_active,
        show_cloud_overlay,
        detail_level,
    );

    // 空状态友好提示（刚开扫、空目录或过滤条件未命中任何文件）
    if cache.rects.is_empty() {
        let msg = if is_scanning {
            "正在调用 getattrlistbulk 高速扫描磁盘…"
        } else if filter_active {
            "当前过滤条件下没有匹配到任何文件（按 Esc 清空过滤）"
        } else {
            "当前目录为空或没有可显示的占用体积"
        };
        let fg = match theme {
            AppTheme::Dark => Color32::from_gray(165),
            AppTheme::ClassicLight => Color32::from_gray(85),
        };
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(15.0),
            fg,
        );
        return actions;
    }

    // 鼠标命中测试（仅在指针位于画布内时执行）
    let hover_pos = response.hover_pos();
    let hovered_item = hover_pos.and_then(|p| cache.hit_test(p)).cloned();

    // 处理左键单击、双击与辅助返回键
    if response.clicked() {
        if let Some(hit) = &hovered_item {
            actions.push(CanvasAction::Select(Some(hit.node_id)));
        } else {
            actions.push(CanvasAction::Select(None));
        }
    }

    if response.double_clicked()
        && let Some(hit) = &hovered_item
    {
        if hit.collapsed_count.is_some() {
            // 双击「其余 N 个小项」直接下钻到其所属目录查看明细
            if hit.parent_id != zoom_root {
                actions.push(CanvasAction::ZoomInto(hit.parent_id));
            }
        } else if hit.kind == NodeKind::Dir {
            actions.push(CanvasAction::ZoomInto(hit.node_id));
        } else if hit.parent_id != zoom_root && hit.parent_id.is_valid() {
            // 双击深层文件时先下钻到其所在目录，方便进一步聚焦观察
            actions.push(CanvasAction::ZoomInto(hit.parent_id));
        }
    }

    // 右键按下瞬间记住命中的目标节点，确保上下文菜单弹出期间不因鼠标移动而漂移
    if response.secondary_clicked() {
        *context_target = hovered_item.as_ref().map(|h| h.node_id);
        if let Some(id) = *context_target {
            actions.push(CanvasAction::Select(Some(id)));
        }
    }

    let unix_now = now_unix_secs();

    // 第一段：按父先子后顺序批量绘制全部矩形块与标题文字
    for item in &cache.rects {
        let is_selected = selected == Some(item.node_id) && item.collapsed_count.is_none();
        let is_hovered = hovered_item.as_ref().is_some_and(|h| {
            h.node_id == item.node_id && h.collapsed_count == item.collapsed_count
        });

        draw_treemap_item(
            &painter,
            tree,
            item,
            color_mode,
            theme,
            unix_now,
            now,
            is_selected,
            is_hovered,
        );
    }

    // 第二段：最顶层叠加悬停与选中描边，确保高亮框不被子节点盖住
    if let Some(sel_id) = selected
        && let Some(sel_rect) = cache
            .rects
            .iter()
            .find(|r| r.node_id == sel_id && r.collapsed_count.is_none())
    {
        painter.rect_stroke(
            sel_rect.rect,
            CornerRadius::same(2),
            Stroke::new(2.0, Color32::from_rgb(255, 220, 85)),
            StrokeKind::Inside,
        );
    }
    if let Some(hit) = &hovered_item {
        let hover_stroke = match theme {
            AppTheme::Dark => Color32::from_rgba_unmultiplied(255, 255, 255, 210),
            AppTheme::ClassicLight => Color32::from_rgba_unmultiplied(25, 25, 35, 215),
        };
        painter.rect_stroke(
            hit.rect,
            CornerRadius::same(2),
            Stroke::new(1.5, hover_stroke),
            StrokeKind::Inside,
        );
    }

    // 第三段：悬浮详情卡片（在上下文菜单未打开时展示）
    if !response.context_menu_opened()
        && let Some(hit) = &hovered_item
        && let Some(pos) = hover_pos
    {
        draw_hover_tooltip(
            ui,
            tree,
            zoom_root,
            hit,
            pos,
            size_mode,
            filter_active,
            show_cloud_overlay,
            unix_now,
        );
    }

    // 第四段：原生 macOS 右键上下文菜单
    let menu_node_id = *context_target;
    response.context_menu(|ui| {
        ui.set_min_width(210.0);
        if let Some(node_id) = menu_node_id {
            if let Some(node) = tree.get(node_id) {
                let name = tree.name(node_id);
                let full_path = tree.full_path(node_id);
                let is_dir = node.kind == NodeKind::Dir;

                ui.label(
                    RichText::new(format!(
                        "{} {}",
                        if is_dir { "📁" } else { "📄" },
                        truncate_label(name, 26)
                    ))
                    .strong(),
                );
                ui.label(
                    RichText::new(format!(
                        "物理 {} · 逻辑 {}",
                        format_bytes(node.allocated_size),
                        format_bytes(node.logical_size)
                    ))
                    .small()
                    .weak(),
                );
                ui.separator();

                if is_dir && node_id != zoom_root && ui.button("🔍 下钻放大到此目录").clicked()
                {
                    actions.push(CanvasAction::ZoomInto(node_id));
                    ui.close();
                }
                if zoom_root != tree.root() && ui.button("⬆ 返回上一级目录").clicked() {
                    actions.push(CanvasAction::ZoomUp);
                    ui.close();
                }

                ui.separator();

                if ui.button("📂 在访达中显示 (Reveal)").clicked() {
                    actions.push(CanvasAction::RevealInFinder(full_path.clone()));
                    ui.close();
                }
                if ui.button("🚀 用默认应用打开").clicked() {
                    actions.push(CanvasAction::OpenDefault(full_path.clone()));
                    ui.close();
                }
                if ui.button("⌨ 在终端中打开所在目录").clicked() {
                    actions.push(CanvasAction::OpenInTerminal(full_path.clone()));
                    ui.close();
                }
                if ui.button("📋 拷贝完整路径").clicked() {
                    actions.push(CanvasAction::CopyPath(full_path.clone()));
                    ui.close();
                }

                if is_dir {
                    ui.separator();
                    if ui.button("🔄 强制重扫此子目录").clicked() {
                        actions.push(CanvasAction::RescanSubtree(full_path.clone()));
                        ui.close();
                    }
                }

                // 安全护栏：禁止直接把扫描根目录或系统 `/` 移入废纸篓
                let can_trash = node_id != tree.root() && full_path != Path::new("/");
                if can_trash {
                    ui.separator();
                    if ui
                        .button(
                            RichText::new("🗑 移到废纸篓 (Move to Trash)")
                                .color(Color32::from_rgb(240, 105, 95)),
                        )
                        .clicked()
                    {
                        actions.push(CanvasAction::MoveToTrash(full_path));
                        ui.close();
                    }
                }
            }
        } else if zoom_root != tree.root() && ui.button("⬆ 返回上一级目录").clicked() {
            actions.push(CanvasAction::ZoomUp);
            ui.close();
        }
    });

    actions
}

/// 绘制单个 Treemap 方块（目录套框、文件块或折叠小项块）及脉冲高亮层。
#[allow(clippy::too_many_arguments)]
fn draw_treemap_item(
    painter: &egui::Painter,
    tree: &DiskTree,
    item: &TreemapRect,
    color_mode: ColorMode,
    theme: AppTheme,
    unix_now: i64,
    now: Instant,
    is_selected: bool,
    is_hovered: bool,
) {
    let (mut fill, border, text_color, sub_text_color) =
        compute_item_palette(item, color_mode, theme, unix_now);

    if is_hovered && !item.expanded {
        fill = brighten_color(fill, 16);
    }
    if is_selected {
        fill = brighten_color(fill, 22);
    }

    let rounding = if item.kind == NodeKind::Dir {
        CornerRadius::same(3)
    } else {
        CornerRadius::same(2)
    };

    // 纯云端占位块（未下载文件 / 纯云端目录 / 纯云端折叠小项）：用半透明天青底色 + 虚线边框绘制，
    // 让用户一眼分清「实心占本地 SSD」与「虚线悬在云端」的体积比例。
    if item.is_cloud_only {
        let (cloud_fill, dash_color) =
            cloud_dashed_style(item.kind, theme, is_hovered, is_selected);
        let stroke_w = if item.depth == 0 { 1.4 } else { 1.1 };
        draw_dashed_rect(painter, item.rect, cloud_fill, dash_color, stroke_w);
    } else {
        painter.rect(
            item.rect,
            rounding,
            fill,
            Stroke::new(if item.depth == 0 { 1.2 } else { 0.8 }, border),
            StrokeKind::Inside,
        );
    }

    // 实时 FSEvents 脉冲发光层：增长=青绿、缩小=琥珀、删除=绯红
    if item.collapsed_count.is_none()
        && let Some((intensity, flash_kind)) =
            tree.flash_intensity(item.node_id, now, FLASH_DURATION)
    {
        let (r, g, b) = match flash_kind {
            FlashKind::Grow => (55, 235, 165),
            FlashKind::Shrink => (245, 185, 55),
            FlashKind::Remove => (245, 85, 95),
        };
        let fill_alpha = (intensity * 95.0) as u8;
        let border_alpha = (intensity * 245.0) as u8;
        painter.rect_filled(
            item.rect,
            rounding,
            Color32::from_rgba_unmultiplied(r, g, b, fill_alpha),
        );
        painter.rect_stroke(
            item.rect,
            rounding,
            Stroke::new(2.2, Color32::from_rgba_unmultiplied(r, g, b, border_alpha)),
            StrokeKind::Inside,
        );
    }

    // 折叠小项聚合块：展示聚合提示文字（纯云端折叠块标明「☁ 云端」）
    if let Some(count) = item.collapsed_count {
        if item.rect.width() >= 52.0 && item.rect.height() >= 18.0 {
            let clipped = painter.with_clip_rect(item.rect.shrink(3.0));
            let label = if item.is_cloud_only {
                format!(
                    "☁ 其余 {} 云端项 · {}",
                    format_count(count as u64),
                    format_bytes(item.size)
                )
            } else {
                format!(
                    "其余 {} 项 · {}",
                    format_count(count as u64),
                    format_bytes(item.size)
                )
            };
            let color = if item.is_cloud_only {
                cloud_text_color(theme).1
            } else {
                sub_text_color
            };
            clipped.text(
                item.rect.center(),
                Align2::CENTER_CENTER,
                fit_label_to_width(&label, item.rect.width() - 8.0, 10.5),
                FontId::proportional(10.5),
                color,
            );
        }
        return;
    }

    let raw_name = tree.name(item.node_id);
    let name = display_node_name(raw_name, item.is_cloud_only);
    let (final_text_color, final_sub_color) = if item.is_cloud_only {
        cloud_text_color(theme)
    } else {
        (text_color, sub_text_color)
    };

    // 目录标题栏（SpaceSniffer 经典套框顶部横条；混合目录并排标出本地大小与云端虚线增量）
    if let Some(header_rect) = item.header_rect {
        let header_bg = if item.is_cloud_only {
            match theme {
                AppTheme::Dark => Color32::from_rgba_unmultiplied(65, 165, 235, 34),
                AppTheme::ClassicLight => Color32::from_rgba_unmultiplied(45, 130, 195, 36),
            }
        } else {
            match theme {
                AppTheme::Dark => Color32::from_rgba_unmultiplied(0, 0, 0, 52),
                AppTheme::ClassicLight => Color32::from_rgba_unmultiplied(90, 62, 20, 26),
            }
        };
        painter.rect_filled(
            header_rect,
            CornerRadius {
                nw: 3,
                ne: 3,
                sw: 0,
                se: 0,
            },
            header_bg,
        );

        let clipped = painter.with_clip_rect(header_rect.shrink2(egui::vec2(4.0, 1.0)));
        let font_sz = if item.depth == 0 { 11.5 } else { 10.5 };
        let title_str = if item.is_cloud_only {
            format!("☁ {name}")
        } else {
            name.to_string()
        };
        let size_text = if item.is_cloud_only {
            format!("云端 {}", format_bytes(item.cloud_size))
        } else if item.cloud_size > 0 && header_rect.width() >= 220.0 {
            format!(
                "{} (+{} ☁)",
                format_bytes(item.local_size),
                format_bytes(item.cloud_size)
            )
        } else if item.cloud_size > 0 {
            format!("{} ☁", format_bytes(item.local_size))
        } else {
            format_bytes(item.size)
        };

        if header_rect.width() >= 120.0 {
            let reserve_px = (size_text.chars().count() as f32 * font_sz * 0.62).max(66.0);
            let max_name_px = (header_rect.width() - reserve_px - 10.0).max(24.0);
            let display_name = fit_label_to_width(&title_str, max_name_px, font_sz);
            clipped.text(
                Pos2::new(header_rect.min.x + 4.0, header_rect.center().y),
                Align2::LEFT_CENTER,
                display_name,
                FontId::proportional(font_sz),
                final_text_color,
            );
            clipped.text(
                Pos2::new(header_rect.max.x - 4.0, header_rect.center().y),
                Align2::RIGHT_CENTER,
                size_text,
                FontId::proportional(font_sz - 0.5),
                final_sub_color,
            );
        } else if header_rect.width() >= 42.0 {
            let display_name = fit_label_to_width(&title_str, header_rect.width() - 8.0, 10.0);
            clipped.text(
                Pos2::new(header_rect.min.x + 3.0, header_rect.center().y),
                Align2::LEFT_CENTER,
                display_name,
                FontId::proportional(10.0),
                final_text_color,
            );
        }
        return;
    }

    // 叶子块（普通文件、纯云端占位块或未展开的紧凑目录）文字排版
    let w = item.rect.width();
    let h = item.rect.height();
    if w < 34.0 || h < 15.0 {
        return;
    }

    let clipped = painter.with_clip_rect(item.rect.shrink(3.0));
    let prefix = if item.is_cloud_only {
        "☁ "
    } else if item.kind == NodeKind::Dir {
        "▸ "
    } else {
        ""
    };
    let full_label = format!("{prefix}{name}");
    let avail_text_w = (w - 8.0).max(16.0);

    if w >= 66.0 && h >= 34.0 {
        let title_y = item.rect.center().y - 7.0;
        let sub_y = item.rect.center().y + 7.5;
        let title_font = if w >= 150.0 && h >= 70.0 { 12.0 } else { 11.0 };
        let fitted = fit_label_to_width(&full_label, avail_text_w, title_font);
        let sub_label = if item.is_cloud_only {
            format!("云端 {}", format_bytes(item.size))
        } else {
            format_bytes(item.size)
        };
        clipped.text(
            Pos2::new(item.rect.center().x, title_y),
            Align2::CENTER_CENTER,
            fitted,
            FontId::proportional(title_font),
            final_text_color,
        );
        clipped.text(
            Pos2::new(item.rect.center().x, sub_y),
            Align2::CENTER_CENTER,
            fit_label_to_width(&sub_label, avail_text_w, 10.0),
            FontId::proportional(10.0),
            final_sub_color,
        );
    } else {
        let fitted = fit_label_to_width(&full_label, avail_text_w, 10.0);
        clipped.text(
            item.rect.center(),
            Align2::CENTER_CENTER,
            fitted,
            FontId::proportional(10.0),
            final_text_color,
        );
    }
}

/// 根据着色模式（经典 SpaceSniffer / 文件类型 / 修改热度）与视觉主题计算方块配色。
fn compute_item_palette(
    item: &TreemapRect,
    color_mode: ColorMode,
    theme: AppTheme,
    unix_now: i64,
) -> (Color32, Color32, Color32, Color32) {
    // 折叠聚合块采用低饱和中性灰底，不抢大文件风头
    if item.collapsed_count.is_some() {
        return match theme {
            AppTheme::Dark => (
                Color32::from_rgb(36, 40, 48),
                Color32::from_rgb(58, 64, 76),
                Color32::from_gray(175),
                Color32::from_gray(145),
            ),
            AppTheme::ClassicLight => (
                Color32::from_rgb(205, 202, 194),
                Color32::from_rgb(165, 160, 150),
                Color32::from_gray(65),
                Color32::from_gray(85),
            ),
        };
    }

    let depth_shift = (item.depth.min(5) as i16) * 8;

    if item.kind == NodeKind::Dir {
        // 目录采用经典 SpaceSniffer 暖褐/琥珀石板渐变，随嵌套深度微调明度，层级感一目了然
        return match theme {
            AppTheme::Dark => {
                let r = (74 + depth_shift).clamp(0, 255) as u8;
                let g = (58 + (depth_shift * 3 / 4)).clamp(0, 255) as u8;
                let b = (42 + (depth_shift / 2)).clamp(0, 255) as u8;
                (
                    Color32::from_rgb(r, g, b),
                    Color32::from_rgb(
                        r.saturating_add(34),
                        g.saturating_add(28),
                        b.saturating_add(20),
                    ),
                    Color32::from_rgb(246, 232, 204),
                    Color32::from_rgb(212, 194, 162),
                )
            }
            AppTheme::ClassicLight => {
                let r = (224 - depth_shift * 2).clamp(160, 240) as u8;
                let g = (196 - depth_shift * 2).clamp(132, 215) as u8;
                let b = (146 - depth_shift * 2).clamp(90, 170) as u8;
                (
                    Color32::from_rgb(r, g, b),
                    Color32::from_rgb(142, 112, 68),
                    Color32::from_rgb(46, 32, 14),
                    Color32::from_rgb(86, 62, 32),
                )
            }
        };
    }

    // 文件块配色按模式分发
    let base_rgb: (u8, u8, u8) = match color_mode {
        ColorMode::Classic => match theme {
            AppTheme::Dark => {
                // 深蓝灰文件块，与暖棕目录框形成经典冷暖对撞
                let v = (depth_shift / 2).clamp(0, 24) as u8;
                (44 + v, 84 + v, 118 + v)
            }
            AppTheme::ClassicLight => {
                let v = (depth_shift).clamp(0, 28) as u8;
                (
                    164u8.saturating_sub(v),
                    198u8.saturating_sub(v),
                    224u8.saturating_sub(v),
                )
            }
        },
        ColorMode::ByCategory => category_rgb(item.category, theme),
        ColorMode::ByAge => age_heatmap_rgb(item.mtime_secs, unix_now, theme),
    };

    let fill = Color32::from_rgb(base_rgb.0, base_rgb.1, base_rgb.2);
    match theme {
        AppTheme::Dark => (
            fill,
            Color32::from_rgb(
                base_rgb.0.saturating_add(26),
                base_rgb.1.saturating_add(26),
                base_rgb.2.saturating_add(26),
            ),
            Color32::from_rgb(238, 244, 250),
            Color32::from_rgb(196, 210, 224),
        ),
        AppTheme::ClassicLight => (
            fill,
            Color32::from_rgb(
                base_rgb.0.saturating_sub(42),
                base_rgb.1.saturating_sub(42),
                base_rgb.2.saturating_sub(42),
            ),
            Color32::from_rgb(24, 28, 34),
            Color32::from_rgb(62, 68, 76),
        ),
    }
}

/// 按文件扩展名大类返回调校过的色板。
fn category_rgb(cat: FileCategory, theme: AppTheme) -> (u8, u8, u8) {
    match theme {
        AppTheme::Dark => match cat {
            FileCategory::Media => (142, 64, 108),    // 音视频：绛紫红
            FileCategory::DiskImage => (168, 92, 42), // 镜像/安装包：焦糖橙
            FileCategory::Archive => (108, 76, 152),  // 压缩包：紫罗兰
            FileCategory::Image => (46, 122, 98),     // 图片：青碧绿
            FileCategory::Code => (48, 106, 148),     // 代码：钢青蓝
            FileCategory::Document => (116, 108, 66), // 文档：暖橄榄
            FileCategory::Binary => (72, 82, 142),    // 模型/二进制：靛蓝
            FileCategory::Other | FileCategory::Directory => (66, 76, 90),
        },
        AppTheme::ClassicLight => match cat {
            FileCategory::Media => (224, 168, 196),
            FileCategory::DiskImage => (235, 186, 142),
            FileCategory::Archive => (196, 178, 228),
            FileCategory::Image => (158, 214, 192),
            FileCategory::Code => (158, 202, 232),
            FileCategory::Document => (220, 212, 162),
            FileCategory::Binary => (176, 186, 228),
            FileCategory::Other | FileCategory::Directory => (186, 194, 204),
        },
    }
}

/// 按文件距今修改时间生成冷暖热力色（越新越灼暖，越久越冰冷）。
fn age_heatmap_rgb(mtime_secs: i64, unix_now: i64, theme: AppTheme) -> (u8, u8, u8) {
    let age = unix_now.saturating_sub(mtime_secs).max(0);
    let bucket = if age < 3600 {
        0 // 1 小时内
    } else if age < 86_400 {
        1 // 24 小时内
    } else if age < 86_400 * 7 {
        2 // 7 天内
    } else if age < 86_400 * 30 {
        3 // 30 天内
    } else if age < 86_400 * 180 {
        4 // 半年内
    } else {
        5 // 超过半年
    };

    match theme {
        AppTheme::Dark => match bucket {
            0 => (182, 68, 56),
            1 => (174, 114, 46),
            2 => (124, 134, 52),
            3 => (56, 122, 108),
            4 => (48, 88, 128),
            _ => (44, 54, 76),
        },
        AppTheme::ClassicLight => match bucket {
            0 => (238, 152, 138),
            1 => (238, 192, 136),
            2 => (208, 218, 144),
            3 => (154, 212, 198),
            4 => (154, 188, 224),
            _ => (176, 184, 200),
        },
    }
}

/// 渲染悬浮在鼠标旁的透明信息浮卡。
#[allow(clippy::too_many_arguments)]
fn draw_hover_tooltip(
    ui: &egui::Ui,
    tree: &DiskTree,
    zoom_root: NodeId,
    hit: &TreemapRect,
    pointer: Pos2,
    size_mode: SizeMode,
    filter_active: bool,
    show_cloud_overlay: bool,
    unix_now: i64,
) {
    let ctx = ui.ctx();
    let screen = ctx.content_rect();
    let card_w = 340.0;
    let mut pos = Pos2::new(pointer.x + 16.0, pointer.y + 18.0);
    if pos.x + card_w > screen.max.x - 8.0 {
        pos.x = (pointer.x - card_w - 14.0).max(screen.min.x + 8.0);
    }
    if pos.y + 150.0 > screen.max.y - 8.0 {
        pos.y = (pointer.y - 140.0).max(screen.min.y + 8.0);
    }

    egui::Area::new(ui.make_persistent_id("treemap_hover_tooltip"))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style())
                .fill(Color32::from_rgba_unmultiplied(20, 23, 30, 242))
                .stroke(Stroke::new(1.0, Color32::from_rgb(78, 88, 108)))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_max_width(card_w);

                    if let Some(cnt) = hit.collapsed_count {
                        let parent_path = tree.full_path(hit.parent_id);
                        ui.label(
                            RichText::new(format!(
                                "折叠聚合：其余 {} 个小项",
                                format_count(cnt as u64)
                            ))
                            .strong()
                            .color(Color32::WHITE),
                        );
                        ui.label(
                            RichText::new(format!("合计占用：{}", format_bytes(hit.size)))
                                .color(Color32::from_rgb(130, 205, 245)),
                        );
                        ui.label(
                            RichText::new(parent_path.display().to_string())
                                .small()
                                .weak(),
                        );
                        ui.label(
                            RichText::new("双击可下钻进所属目录查看明细，或调高「细节」档位")
                                .small()
                                .color(Color32::from_rgb(200, 185, 130)),
                        );
                        return;
                    }

                    let Some(node) = tree.get(hit.node_id) else {
                        return;
                    };
                    let raw_name = tree.name(hit.node_id);
                    let name = display_node_name(raw_name, node.is_cloud_only());
                    let path = tree.full_path(hit.node_id);

                    let zoom_total = tree
                        .get(zoom_root)
                        .map(|n| n.effective_size(size_mode, filter_active, show_cloud_overlay))
                        .unwrap_or(0);
                    let pct = if zoom_total > 0 {
                        (hit.size as f64 / zoom_total as f64) * 100.0
                    } else {
                        0.0
                    };

                    ui.horizontal_wrapped(|ui| {
                        let icon = if hit.is_cloud_only {
                            "☁"
                        } else if node.kind == NodeKind::Dir {
                            "📁"
                        } else {
                            "📄"
                        };
                        ui.label(
                            RichText::new(format!("{icon} {name}"))
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.label(
                            RichText::new(format!("[{}]", node.category.label_zh()))
                                .small()
                                .color(Color32::from_rgb(155, 195, 230)),
                        );
                    });

                    ui.label(
                        RichText::new(path.display().to_string())
                            .small()
                            .color(Color32::from_gray(175)),
                    );

                    ui.add_space(4.0);
                    if node.is_cloud_only() {
                        ui.label(
                            RichText::new(format!(
                                "☁ 纯云端占位文件 (SF_DATALESS) · 云端大小 {}",
                                format_bytes(node.cloud_size)
                            ))
                            .strong()
                            .color(Color32::from_rgb(115, 205, 248)),
                        );
                        ui.label(
                            RichText::new(
                                "本地 SSD 实际占用: 0 B（未下载到本地，浏览不会触发下载）",
                            )
                            .small()
                            .color(Color32::from_gray(195)),
                        );
                    } else {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "物理占用: {}",
                                    format_bytes(node.allocated_size)
                                ))
                                .strong()
                                .color(Color32::from_rgb(120, 225, 175)),
                            );
                            ui.label(
                                RichText::new(format!("({pct:.2}%)"))
                                    .small()
                                    .color(Color32::from_rgb(245, 210, 115)),
                            );
                        });

                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "逻辑大小: {}",
                                    format_bytes(node.logical_size)
                                ))
                                .small()
                                .color(Color32::from_gray(205)),
                            );
                            if node.logical_size > 0 && node.allocated_size < node.logical_size {
                                let saved = (1.0
                                    - node.allocated_size as f64 / node.logical_size as f64)
                                    * 100.0;
                                if saved >= 5.0 {
                                    ui.label(
                                        RichText::new(format!("· APFS 压缩/稀疏节省 {saved:.0}%"))
                                            .small()
                                            .color(Color32::from_rgb(120, 200, 245)),
                                    );
                                }
                            }
                        });

                        if node.cloud_size > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "☁ 另含未下载云端文件: {}（不计入本地占用）",
                                    format_bytes(node.cloud_size)
                                ))
                                .small()
                                .color(Color32::from_rgb(115, 205, 248)),
                            );
                        }
                    }

                    if node.kind == NodeKind::Dir {
                        ui.label(
                            RichText::new(format!(
                                "包含: {} 文件 · {} 子目录",
                                format_count(node.file_count as u64),
                                format_count(node.dir_count as u64)
                            ))
                            .small()
                            .color(Color32::from_gray(195)),
                        );
                    } else if node.is_hardlink_dup() {
                        ui.label(
                            RichText::new("注：重复硬链接副本（物理占用已自动去重归零）")
                                .small()
                                .color(Color32::from_rgb(235, 185, 95)),
                        );
                    }

                    ui.label(
                        RichText::new(format!(
                            "修改时间: {}   ·   双击下钻 / 右键操作",
                            format_relative_age(node.mtime_secs, unix_now)
                        ))
                        .small()
                        .color(Color32::from_gray(150)),
                    );
                });
        });
}

/// 绘制纯云端占位块的半透明底色与四边虚线框。
fn draw_dashed_rect(
    painter: &egui::Painter,
    rect: Rect,
    fill: Color32,
    dash_color: Color32,
    width: f32,
) {
    painter.rect_filled(rect, CornerRadius::same(2), fill);
    let r = rect.shrink((width * 0.5).max(0.5));
    if r.width() < 3.0 || r.height() < 3.0 {
        return;
    }
    let tl = r.left_top();
    let tr = r.right_top();
    let br = r.right_bottom();
    let bl = r.left_bottom();
    let shapes = Shape::dashed_line(
        &[tl, tr, br, bl, tl],
        Stroke::new(width, dash_color),
        5.0,
        3.5,
    );
    painter.extend(shapes);
}

/// 计算纯云端虚线块的半透明填充色与虚线描边色。
fn cloud_dashed_style(
    kind: NodeKind,
    theme: AppTheme,
    is_hovered: bool,
    is_selected: bool,
) -> (Color32, Color32) {
    let boost: u8 = if is_selected {
        28
    } else if is_hovered {
        16
    } else {
        0
    };
    match theme {
        AppTheme::Dark => {
            let base_alpha: u8 = if kind == NodeKind::Dir { 20 } else { 30 };
            (
                Color32::from_rgba_unmultiplied(68, 178, 248, base_alpha.saturating_add(boost)),
                Color32::from_rgba_unmultiplied(115, 208, 255, 190u8.saturating_add(boost)),
            )
        }
        AppTheme::ClassicLight => {
            let base_alpha: u8 = if kind == NodeKind::Dir { 26 } else { 38 };
            (
                Color32::from_rgba_unmultiplied(55, 152, 224, base_alpha.saturating_add(boost)),
                Color32::from_rgba_unmultiplied(36, 122, 192, 210u8.saturating_add(boost)),
            )
        }
    }
}

/// 纯云端虚线块内的主/副文字配色。
fn cloud_text_color(theme: AppTheme) -> (Color32, Color32) {
    match theme {
        AppTheme::Dark => (
            Color32::from_rgb(176, 228, 255),
            Color32::from_rgb(122, 196, 238),
        ),
        AppTheme::ClassicLight => (
            Color32::from_rgb(22, 78, 128),
            Color32::from_rgb(44, 108, 160),
        ),
    }
}

#[inline]
fn brighten_color(c: Color32, delta: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(
        c.r().saturating_add(delta),
        c.g().saturating_add(delta),
        c.b().saturating_add(delta),
        c.a(),
    )
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// 按估计像素宽度优雅截断 Treemap 方块标题（区分 ASCII 半角与中文全角字宽，避免居中裁剪切掉文件名前缀）。
fn fit_label_to_width(s: &str, max_width_px: f32, font_size: f32) -> String {
    let mut used_px = 0.0f32;
    let mut out = String::new();
    let ellipsis_px = font_size * 0.7;

    for ch in s.chars() {
        let ch_px = if ch.is_ascii() {
            font_size * 0.56
        } else {
            font_size * 1.02
        };
        if used_px + ch_px > max_width_px {
            // 退让足够位置塞下省略号，确保头几个字清晰可见
            while !out.is_empty() && used_px + ellipsis_px > max_width_px {
                if let Some(last) = out.pop() {
                    used_px -= if last.is_ascii() {
                        font_size * 0.56
                    } else {
                        font_size * 1.02
                    };
                }
            }
            out.push('…');
            return out;
        }
        used_px += ch_px;
        out.push(ch);
    }
    out
}
