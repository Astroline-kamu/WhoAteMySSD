/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:35 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! 顶部控制栏、SpaceSniffer 过滤条、面包屑路径导航与状态栏渲染。

use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, RichText, Stroke};

use crate::actions::{open_full_disk_access_settings, pick_folder_dialog};
use crate::model::{AppTheme, ColorMode, NodeId, SizeMode, format_bytes, format_count};
use crate::scanner::ScanMetricsSnapshot;
use crate::tree::DiskTree;
use crate::volumes::VolumeInfo;

/// 顶部工具栏与面包屑操作产生的高层指令，统一交由主应用状态机执行。
pub enum ToolbarAction {
    /// 切换并扫描新的根目录。
    StartScan(PathBuf),
    /// 重新扫描当前根目录。
    RescanCurrent,
    /// 切换暂停/继续。
    TogglePause,
    /// 停止当前扫描。
    CancelScan,
    /// 跳转到面包屑中的某个祖先节点。
    ZoomTo(NodeId),
    /// 返回上一级目录。
    ZoomUp,
    /// 回到当前扫描根。
    ZoomRoot,
    /// 过滤器表达式变更，需重新求值。
    ApplyFilter(String),
    /// 刷新挂载卷列表。
    RefreshVolumes,
}

/// 绘制顶部双层工具栏（第一排：卷选择 + 扫描控制 + SpaceSniffer 过滤栏；第二排：面包屑 + 视图参数）。
#[allow(clippy::too_many_arguments)]
pub fn render_top_toolbar(
    ui: &mut egui::Ui,
    tree: &DiskTree,
    zoom_root: NodeId,
    volumes: &[VolumeInfo],
    current_volume: Option<&VolumeInfo>,
    is_scanning: bool,
    is_paused: bool,
    filter_input: &mut String,
    focus_filter: &mut bool,
    detail_level: &mut u8,
    size_mode: &mut SizeMode,
    show_cloud_overlay: &mut bool,
    color_mode: &mut ColorMode,
    theme: &mut AppTheme,
    show_sidebar: &mut bool,
    permission_warnings: usize,
) -> Vec<ToolbarAction> {
    let mut actions = Vec::new();

    // 第一排：目标目录/磁盘卷选择、扫描启停控制与 SpaceSniffer 实时过滤输入框
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        // 卷与快捷路径下拉菜单
        let current_label = format!(
            "📁 {}",
            truncate_middle(&tree.root_path.display().to_string(), 34)
        );
        egui::ComboBox::from_id_salt("volume_selector")
            .selected_text(RichText::new(current_label).strong())
            .width(240.0)
            .show_ui(ui, |ui| {
                ui.label(RichText::new("快捷位置").weak().small());
                if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
                    if ui
                        .selectable_label(tree.root_path == home, "🏠 个人主目录 (~)")
                        .clicked()
                    {
                        actions.push(ToolbarAction::StartScan(home.clone()));
                    }
                    let dl = home.join("Downloads");
                    if dl.exists()
                        && ui
                            .selectable_label(tree.root_path == dl, "⬇ 下载 (~/Downloads)")
                            .clicked()
                    {
                        actions.push(ToolbarAction::StartScan(dl));
                    }
                    let lib = home.join("Library");
                    if lib.exists()
                        && ui
                            .selectable_label(tree.root_path == lib, "📦 资源库 (~/Library)")
                            .clicked()
                    {
                        actions.push(ToolbarAction::StartScan(lib));
                    }
                }
                let apps = PathBuf::from("/Applications");
                if apps.exists()
                    && ui
                        .selectable_label(tree.root_path == apps, "🧩 应用程序 (/Applications)")
                        .clicked()
                {
                    actions.push(ToolbarAction::StartScan(apps));
                }

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("已挂载磁盘卷").weak().small());
                    if ui.small_button("刷新").clicked() {
                        actions.push(ToolbarAction::RefreshVolumes);
                    }
                });
                for vol in volumes {
                    let sub = if vol.total_bytes > 0 {
                        format!(
                            "💾 {}  ({} / {} 可用)",
                            vol.display_name,
                            format_bytes(vol.available_bytes),
                            format_bytes(vol.total_bytes)
                        )
                    } else {
                        format!("💾 {}", vol.display_name)
                    };
                    if ui
                        .selectable_label(tree.root_path == vol.mount_point, sub)
                        .clicked()
                    {
                        actions.push(ToolbarAction::StartScan(vol.mount_point.clone()));
                    }
                }
            });

        if ui
            .button("选择目录…")
            .on_hover_text("打开 macOS 访达面板选择任意目录")
            .clicked()
            && let Some(picked) = pick_folder_dialog(Some(&tree.root_path))
        {
            actions.push(ToolbarAction::StartScan(picked));
        }

        ui.separator();

        // 扫描启停控制
        if is_scanning {
            let pause_label = if is_paused {
                "▶ 继续"
            } else {
                "⏸ 暂停"
            };
            if ui.button(pause_label).clicked() {
                actions.push(ToolbarAction::TogglePause);
            }
            if ui
                .button(RichText::new("⏹ 停止").color(Color32::from_rgb(235, 110, 100)))
                .clicked()
            {
                actions.push(ToolbarAction::CancelScan);
            }
        } else if ui
            .button("🔄 重新扫描")
            .on_hover_text("快捷键 Cmd+R / F5")
            .clicked()
        {
            actions.push(ToolbarAction::RescanCurrent);
        }

        ui.separator();

        // SpaceSniffer 灵魂功能：实时组合过滤器
        ui.label(RichText::new("过滤:").weak());
        let filter_resp = ui.add(
            egui::TextEdit::singleline(filter_input)
                .desired_width(230.0)
                .hint_text("*.dmg;*.mp4 >100mb <7d -node_modules"),
        );
        if *focus_filter {
            filter_resp.request_focus();
            *focus_filter = false;
        }
        if filter_resp.changed() {
            actions.push(ToolbarAction::ApplyFilter(filter_input.clone()));
        }

        if !filter_input.is_empty()
            && ui
                .small_button("✕")
                .on_hover_text("清空过滤 (Esc)")
                .clicked()
        {
            filter_input.clear();
            actions.push(ToolbarAction::ApplyFilter(String::new()));
        }

        // 一键常用过滤预设芯片
        for (label, expr) in [
            (">100MB", ">100mb"),
            ("镜像", "@disk"),
            ("音视频", "@media"),
            ("排依赖", "-node_modules -target -.git"),
        ] {
            let active = filter_input.trim() == expr;
            if ui
                .selectable_label(active, RichText::new(label).small())
                .on_hover_text(format!("快捷过滤：{expr}"))
                .clicked()
            {
                if active {
                    filter_input.clear();
                } else {
                    *filter_input = expr.to_string();
                }
                actions.push(ToolbarAction::ApplyFilter(filter_input.clone()));
            }
        }

        // 右侧展示当前卷容量迷你条
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some(vol) = current_volume
                && vol.total_bytes > 0
            {
                let ratio = vol.used_ratio();
                let bar_color = if ratio > 0.90 {
                    Color32::from_rgb(225, 85, 85)
                } else if ratio > 0.78 {
                    Color32::from_rgb(225, 165, 65)
                } else {
                    Color32::from_rgb(75, 165, 220)
                };
                let tip = format!(
                    "{} ({})\n已用 {} / 总计 {}\n剩余可用 {}",
                    vol.display_name,
                    vol.fs_type.to_uppercase(),
                    format_bytes(vol.used_bytes),
                    format_bytes(vol.total_bytes),
                    format_bytes(vol.available_bytes),
                );
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(108.0, 14.0), egui::Sense::hover());
                let painter = ui.painter();
                painter.rect(
                    rect,
                    3.0,
                    Color32::from_gray(42),
                    Stroke::new(1.0, Color32::from_gray(72)),
                    egui::StrokeKind::Inside,
                );
                let fill_rect = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.min.x + rect.width() * ratio, rect.max.y),
                );
                painter.rect_filled(fill_rect, 2.0, bar_color);
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    format!("余 {}", format_bytes(vol.available_bytes)),
                    egui::FontId::proportional(10.0),
                    Color32::WHITE,
                );
                resp.on_hover_text(tip);
            }
        });
    });

    ui.add_space(3.0);

    // 第二排：左侧面包屑导航 + 右侧 SpaceSniffer 细节深度、大小口径、着色模式与抽屉开关
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;

        let at_root = zoom_root == tree.root();
        if ui
            .add_enabled(!at_root, egui::Button::new("⬆ 上级").small())
            .on_hover_text("返回上一级目录 (Backspace)")
            .clicked()
        {
            actions.push(ToolbarAction::ZoomUp);
        }
        if ui
            .add_enabled(!at_root, egui::Button::new("⌂ 根").small())
            .on_hover_text("回到本次扫描根目录")
            .clicked()
        {
            actions.push(ToolbarAction::ZoomRoot);
        }

        ui.separator();

        // 交互式面包屑路径条
        let chain = tree.ancestor_chain(zoom_root);
        let max_crumbs = 7usize;
        let skip = chain.len().saturating_sub(max_crumbs);
        if skip > 0 {
            ui.label(RichText::new("… ›").weak().small());
        }
        for (idx, &node_id) in chain.iter().skip(skip).enumerate() {
            if idx > 0 {
                ui.label(RichText::new("›").weak().small());
            }
            let label = if node_id == tree.root() {
                tree.root_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_string()
            } else {
                tree.name(node_id).to_string()
            };
            let is_current = node_id == zoom_root;
            let text = if is_current {
                RichText::new(label).strong()
            } else {
                RichText::new(label)
            };
            if ui.selectable_label(is_current, text).clicked() && !is_current {
                actions.push(ToolbarAction::ZoomTo(node_id));
            }
        }

        // 右侧紧凑控制项
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // 右侧抽屉开关
            let drawer_btn = if *show_sidebar {
                "📊 隐藏侧栏"
            } else {
                "📊 榜单/实时流"
            };
            if ui.selectable_label(*show_sidebar, drawer_btn).clicked() {
                *show_sidebar = !*show_sidebar;
            }

            ui.separator();

            // 主题切换
            let theme_btn = match *theme {
                AppTheme::Dark => "🌙 暗夜",
                AppTheme::ClassicLight => "☀ 经典",
            };
            if ui
                .small_button(theme_btn)
                .on_hover_text("切换暗夜高对比 / 经典 SpaceSniffer 浅色主题")
                .clicked()
            {
                *theme = match *theme {
                    AppTheme::Dark => AppTheme::ClassicLight,
                    AppTheme::ClassicLight => AppTheme::Dark,
                };
            }

            // 着色模式切换
            egui::ComboBox::from_id_salt("color_mode_combo")
                .selected_text(color_mode.label_zh())
                .width(86.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(color_mode, ColorMode::Classic, "经典层级");
                    ui.selectable_value(color_mode, ColorMode::ByCategory, "文件类型");
                    ui.selectable_value(color_mode, ColorMode::ByAge, "修改热度");
                });

            // 云端虚线占位开关（在物理/逻辑模式下决定是否把未下载云文件按真实云端大小画成虚线框）
            if *size_mode != SizeMode::CloudOnly {
                let cloud_tip = "开启：在主矩形图中用半透明虚线框按云端真实大小标出未下载云文件（不计入本地 SSD，零下载）\n关闭：仅展示真实占用本地磁盘的实心方块";
                if ui
                    .selectable_label(
                        *show_cloud_overlay,
                        RichText::new("☁ 虚线云端")
                            .small()
                            .color(if *show_cloud_overlay {
                                Color32::from_rgb(120, 205, 250)
                            } else {
                                Color32::from_gray(155)
                            }),
                    )
                    .on_hover_text(cloud_tip)
                    .clicked()
                {
                    *show_cloud_overlay = !*show_cloud_overlay;
                }
            }

            // 体积统计口径切换（物理占用 / 本地逻辑 / 仅看云端未下载）
            egui::ComboBox::from_id_salt("size_mode_combo")
                .selected_text(size_mode.label_zh())
                .width(96.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(size_mode, SizeMode::Allocated, "物理占用")
                        .on_hover_text(
                            "APFS 实际本地磁盘块占用（含压缩/稀疏节省，自动剔除未下载云文件）",
                        );
                    ui.selectable_value(size_mode, SizeMode::Logical, "逻辑大小")
                        .on_hover_text("本地已下载文件的逻辑字节大小（不含纯云端占位文件）");
                    ui.selectable_value(size_mode, SizeMode::CloudOnly, "☁ 云端未下载")
                        .on_hover_text(
                            "仅查看 iCloud / OneDrive / Dropbox 等未下载到本地的云端占位文件（零下载开销）",
                        );
                });

            ui.separator();

            // SpaceSniffer 招牌功能：细节深度增减 (- / +)
            if ui
                .small_button("+")
                .on_hover_text("提高嵌套细节深度 (快捷键 +)")
                .clicked()
            {
                *detail_level = (*detail_level + 1).min(6);
            }
            ui.label(RichText::new(format!("细节 {}", *detail_level)).small());
            if ui
                .small_button("−")
                .on_hover_text("降低嵌套细节深度 (快捷键 -)")
                .clicked()
            {
                *detail_level = detail_level.saturating_sub(1).max(1);
            }
        });
    });

    // 权限提示条：仅在碰到 macOS TCC 权限拦截时温和出现，不打扰正常目录浏览
    if permission_warnings > 0 {
        ui.add_space(3.0);
        egui::Frame::NONE
            .fill(Color32::from_rgba_unmultiplied(185, 125, 35, 36))
            .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(210, 150, 45, 90)))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::symmetric(8, 3))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "⚠ 有 {} 个受 macOS 隐私保护目录因权限不足被跳过（扫描系统目录或 ~/Library 时常见）。",
                            format_count(permission_warnings as u64)
                        ))
                        .small()
                        .color(Color32::from_rgb(240, 190, 95)),
                    );
                    if ui
                        .small_button("前往「完全磁盘访问权限」授权")
                        .clicked()
                    {
                        let _ = open_full_disk_access_settings();
                    }
                });
            });
    }

    actions
}

/// 绘制底部状态栏：实时吞吐速度、已扫文件/目录数、当前视角体积、Arena 内存占用与 FSEvents 状态灯。
#[allow(clippy::too_many_arguments)]
pub fn render_status_bar(
    ui: &mut egui::Ui,
    tree: &DiskTree,
    zoom_root: NodeId,
    size_mode: SizeMode,
    filter_active: bool,
    show_cloud_overlay: bool,
    is_scanning: bool,
    is_paused: bool,
    scan_elapsed_secs: f64,
    metrics: ScanMetricsSnapshot,
    fsevents_active: bool,
    fsevents_updates: u64,
    visible_rects: usize,
    layout_us: u64,
    status_toast: Option<&str>,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;

        // 扫描状态灯与吞吐率
        if is_scanning {
            let dot_color = if is_paused {
                Color32::from_rgb(235, 180, 50)
            } else {
                Color32::from_rgb(70, 210, 130)
            };
            let rate = if scan_elapsed_secs > 0.05 {
                (metrics.files_scanned as f64 / scan_elapsed_secs) as u64
            } else {
                0
            };
            let label = if is_paused {
                "● 已暂停".to_string()
            } else {
                format!(
                    "● 扫描中 ({} 线程 · {}/s · {:.1}s)",
                    metrics.active_workers.max(1),
                    format_count(rate),
                    scan_elapsed_secs
                )
            };
            ui.label(RichText::new(label).small().color(dot_color).strong());
        } else {
            let done_text = if scan_elapsed_secs > 0.0 {
                format!("✓ 扫描完成 ({:.2}s)", scan_elapsed_secs)
            } else {
                "✓ 就绪".to_string()
            };
            ui.label(
                RichText::new(done_text)
                    .small()
                    .color(Color32::from_rgb(120, 200, 145)),
            );
        }

        ui.separator();

        // 当前视角节点统计（本地占用与云端虚线占位清晰分开报数）
        if let Some(node) = tree.get(zoom_root) {
            let eff = node.effective_size(size_mode, filter_active, show_cloud_overlay);
            let local_raw = node.raw_size(size_mode);
            let size_str = if filter_active {
                format!(
                    "匹配 {} / 总计 {}",
                    format_bytes(eff),
                    format_bytes(node.raw_display_size(size_mode, show_cloud_overlay))
                )
            } else if size_mode != SizeMode::CloudOnly && node.cloud_size > 0 {
                format!(
                    "本地 {} (+☁ {} 虚线)",
                    format_bytes(local_raw),
                    format_bytes(node.cloud_size)
                )
            } else {
                format_bytes(eff)
            };
            ui.label(
                RichText::new(format!(
                    "{}  |  {} 文件 · {} 目录",
                    size_str,
                    format_count(node.file_count as u64),
                    format_count(node.dir_count as u64),
                ))
                .small(),
            );
        }

        if let Some(msg) = status_toast {
            ui.separator();
            ui.label(
                RichText::new(msg)
                    .small()
                    .color(Color32::from_rgb(245, 200, 110)),
            );
        }

        // 右侧工程级指标：FSEvents 状态、Arena 内存占用、布局耗时
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (fs_color, fs_label) = if fsevents_active {
                (
                    Color32::from_rgb(85, 215, 165),
                    format!("⚡ FSEvents 实时监听 ({})", format_count(fsevents_updates)),
                )
            } else {
                (Color32::GRAY, "FSEvents 未启用".to_string())
            };
            ui.label(RichText::new(fs_label).small().color(fs_color));

            ui.separator();

            let mem_str = format_bytes(tree.estimated_memory_bytes() as u64);
            ui.label(
                RichText::new(format!(
                    "内存树 {} · {} 块 · {:.2}ms",
                    mem_str,
                    visible_rects,
                    layout_us as f64 / 1000.0
                ))
                .small()
                .weak(),
            );

            if metrics.cloud_only_files > 0 {
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "☁ 云端占位 {} ({} 不占本地)",
                        format_count(metrics.cloud_only_files),
                        format_bytes(metrics.cloud_only_bytes)
                    ))
                    .small()
                    .color(Color32::from_rgb(120, 198, 245)),
                )
                .on_hover_text(
                    "检测到 macOS SF_DATALESS / .icloud 未下载云文件，已自动排除出本地磁盘占用，且全程不会触发下载。\n切换顶部口径为「☁ 云端未下载」即可单独查看它们。",
                );
            }

            if metrics.hardlink_dups > 0 {
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "去重硬链接 {}",
                        format_count(metrics.hardlink_dups)
                    ))
                    .small()
                    .weak(),
                );
            }
        });
    });
}

/// 路径过长时保留头尾、中间折叠为 `…`，保证下拉栏不撑爆宽度。
fn truncate_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars || max_chars < 6 {
        return s.to_string();
    }
    let head = max_chars / 2 - 1;
    let tail = max_chars - head - 1;
    let prefix: String = s.chars().take(head).collect();
    let suffix: String = s.chars().skip(count - tail).collect();
    format!("{prefix}…{suffix}")
}

/// 避免未用 Path 警告的辅助扩展（占位供后续路径格式化扩展）。
#[allow(dead_code)]
fn _path_hint(_p: &Path) {}
