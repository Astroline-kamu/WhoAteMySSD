/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:30 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! SpaceSniffer 风格 Squarified Treemap 嵌套布局与缓存引擎。
//!
//! 核心机制：
//! 1. **Squarified 算法**：始终沿剩余矩形的较短边排布一行，贪心优化行内最大长宽比，
//!    保证大小方块尽量接近正方形，避免传统 Slice-and-Dice 产生不可阅读的细长条。
//! 2. **SpaceSniffer 嵌套套框**：目录节点不是纯色叶块，而是带顶部标题条（目录名 + 体积）
//!    与内边距的容器，子项直接排版在其内部区域，渲染时父先子后、命中检测时逆序扫描，
//!    既能一眼看清层级归属，又能精准点中任意深层文件或点击父目录标题栏向上下钻。
//! 3. **海量小文件零卡顿折叠**：遇到单目录下塞满几万个 4KB 碎片文件时，先按像素面积门槛
//!    筛出肉眼可见的大项参与排序，把剩余亚像素碎片聚合成一块「其余 N 个小项」占位块，
//!    既忠实保留真实体积占比，又把单帧布局耗时稳死在 1ms 以内。

use eframe::egui::{Pos2, Rect};

use crate::model::{FileCategory, NodeId, NodeKind, SizeMode};
use crate::tree::DiskTree;

/// 布局产出的单个可视矩形块（文件、目录或折叠小项聚合块）。
#[derive(Debug, Clone)]
pub struct TreemapRect {
    /// 对应内存树节点；对于「其余 N 个小项」聚合块，指向其所属父目录 `NodeId`。
    pub node_id: NodeId,
    /// 所属父目录（便于高亮与右键定位）。
    pub parent_id: NodeId,
    /// 外框屏幕坐标。
    pub rect: Rect,
    /// 目录节点的标题栏区域（普通文件或过小未展开目录为 `None`）。
    pub header_rect: Option<Rect>,
    /// 节点类型。
    pub kind: NodeKind,
    /// 文件扩展名大类（着色用）。
    pub category: FileCategory,
    /// 当前统计口径下的有效展示体积（字节，若开启「虚线云端」则包含云端体积）。
    pub size: u64,
    /// 该块中包含的本地磁盘体积（字节）。
    pub local_size: u64,
    /// 该块中包含的纯云端未下载体积（字节）。
    pub cloud_size: u64,
    /// 是否为纯云端占位块（纯云端文件、纯云端目录或纯云端折叠块 -> 渲染为半透明虚线框）。
    pub is_cloud_only: bool,
    /// 最后修改时间戳（修改热度着色用）。
    pub mtime_secs: i64,
    /// 相对当前缩放根的嵌套深度（0 表示缩放根直接子项）。
    pub depth: u8,
    /// 是否已在内部递归展开了子节点。
    pub expanded: bool,
    /// 若为 `Some(count)`，表示这是由 `count` 个极小项合并成的聚合块。
    pub collapsed_count: Option<u32>,
}

/// 布局缓存签名，用于零开销判断当前帧是否需要重排。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutKey {
    generation: u64,
    zoom_root: NodeId,
    width_px: i32,
    height_px: i32,
    origin_x_px: i32,
    origin_y_px: i32,
    size_mode: SizeMode,
    filter_active: bool,
    include_cloud_overlay: bool,
    detail_level: u8,
}

/// 带脏检测的 Treemap 布局缓存器。
pub struct TreemapLayoutCache {
    last_key: Option<LayoutKey>,
    /// 按绘制顺序（父先子后）排布的矩形列表。
    pub rects: Vec<TreemapRect>,
    /// 本次布局耗时（微秒），供底部性能指标栏参考。
    pub last_layout_us: u64,
}

impl Default for TreemapLayoutCache {
    fn default() -> Self {
        Self {
            last_key: None,
            rects: Vec::with_capacity(2048),
            last_layout_us: 0,
        }
    }
}

impl TreemapLayoutCache {
    /// 强制失效缓存（例如切换目录或清空树时）。
    pub fn invalidate(&mut self) {
        self.last_key = None;
        self.rects.clear();
    }

    /// 确保当前帧的矩形布局有效；参数未变化时直接零开销复用缓存。
    ///
    /// - `tree`: 内存树引用
    /// - `zoom_root`: 当前缩放视角根节点
    /// - `canvas`: 可用画布屏幕矩形
    /// - `size_mode`: 物理占用 / 逻辑大小
    /// - `filter_active`: 过滤器是否激活
    /// - `detail_level`: SpaceSniffer 细节深度（1~6，默认 3）
    /// - `force_refresh`: 强制跳过节流立刻重排
    #[allow(clippy::too_many_arguments)]
    pub fn ensure_layout(
        &mut self,
        tree: &DiskTree,
        zoom_root: NodeId,
        canvas: Rect,
        size_mode: SizeMode,
        filter_active: bool,
        include_cloud_overlay: bool,
        detail_level: u8,
    ) {
        if canvas.width() < 8.0 || canvas.height() < 8.0 {
            self.rects.clear();
            return;
        }

        let key = LayoutKey {
            generation: tree.generation,
            zoom_root,
            width_px: canvas.width().round() as i32,
            height_px: canvas.height().round() as i32,
            origin_x_px: canvas.min.x.round() as i32,
            origin_y_px: canvas.min.y.round() as i32,
            size_mode,
            filter_active,
            include_cloud_overlay,
            detail_level,
        };

        if self.last_key.as_ref() == Some(&key) {
            return;
        }

        let start = std::time::Instant::now();
        self.rects.clear();

        let cfg = DetailConfig::from_level(detail_level);
        layout_directory(
            tree,
            zoom_root,
            canvas.shrink(2.0),
            0,
            size_mode,
            filter_active,
            include_cloud_overlay,
            &cfg,
            &mut self.rects,
        );

        self.last_layout_us = start.elapsed().as_micros() as u64;
        self.last_key = Some(key);
    }

    /// 根据鼠标坐标执行精确命中测试（逆序扫描，优先命中视觉最上层的深层文件或目录标题栏）。
    pub fn hit_test(&self, pos: Pos2) -> Option<&TreemapRect> {
        self.rects.iter().rev().find(|r| r.rect.contains(pos))
    }
}

/// 根据 SpaceSniffer 细节档位（1~6）派生的排版阈值参数。
#[derive(Debug, Clone, Copy)]
struct DetailConfig {
    /// 最大递归嵌套层数。
    max_depth: u8,
    /// 单个方块允许出现的最小像素面积（小于该阈值的小文件合并为聚合块）。
    min_tile_area: f32,
    /// 目录允许继续展开内部子项的最小宽高（像素）。
    min_expand_w: f32,
    min_expand_h: f32,
    /// 最多输出的可见矩形总数保护，确保在 4K 屏 + 极限细节档下也稳跑 60fps。
    max_rects: usize,
}

impl DetailConfig {
    fn from_level(level: u8) -> Self {
        match level.clamp(1, 6) {
            1 => Self {
                max_depth: 1,
                min_tile_area: 420.0,
                min_expand_w: 96.0,
                min_expand_h: 64.0,
                max_rects: 1800,
            },
            2 => Self {
                max_depth: 2,
                min_tile_area: 220.0,
                min_expand_w: 76.0,
                min_expand_h: 52.0,
                max_rects: 3200,
            },
            3 => Self {
                max_depth: 4,
                min_tile_area: 110.0,
                min_expand_w: 58.0,
                min_expand_h: 42.0,
                max_rects: 5200,
            },
            4 => Self {
                max_depth: 5,
                min_tile_area: 56.0,
                min_expand_w: 44.0,
                min_expand_h: 34.0,
                max_rects: 8000,
            },
            5 => Self {
                max_depth: 7,
                min_tile_area: 28.0,
                min_expand_w: 34.0,
                min_expand_h: 26.0,
                max_rects: 12000,
            },
            _ => Self {
                max_depth: 9,
                min_tile_area: 16.0,
                min_expand_w: 28.0,
                min_expand_h: 22.0,
                max_rects: 18000,
            },
        }
    }
}

/// 参与单层 Squarified 排版的轻量化条目。
#[derive(Clone, Copy)]
struct LayoutItem {
    node_id: NodeId,
    size: u64,
    local_size: u64,
    cloud_size: u64,
    collapsed_count: Option<u32>,
}

/// 递归对某个目录的直接子项执行 Squarified 排版，并为足够大的子目录继续下钻。
#[allow(clippy::too_many_arguments)]
fn layout_directory(
    tree: &DiskTree,
    dir_id: NodeId,
    bounds: Rect,
    depth: u8,
    size_mode: SizeMode,
    filter_active: bool,
    include_cloud_overlay: bool,
    cfg: &DetailConfig,
    out: &mut Vec<TreemapRect>,
) {
    if out.len() >= cfg.max_rects {
        return;
    }
    let total_area = bounds.width() * bounds.height();
    if total_area < cfg.min_tile_area || bounds.width() < 4.0 || bounds.height() < 4.0 {
        return;
    }

    let Some(dir_node) = tree.get(dir_id) else {
        return;
    };
    let dir_total = dir_node.effective_size(size_mode, filter_active, include_cloud_overlay);
    if dir_total == 0 {
        return;
    }

    // 第一段：收集可见大项，并把面积小于阈值的小碎片折叠进一块聚合尾项。
    // 这步是性能关键：即使单个目录塞了 10 万个小文件，真正进排序的往往只有几十个可见大项。
    let min_bytes =
        ((dir_total as f64) * (cfg.min_tile_area as f64 / total_area as f64)).floor() as u64;

    let mut items: Vec<LayoutItem> = Vec::with_capacity(64);
    let mut small_bytes: u64 = 0;
    let mut small_local_bytes: u64 = 0;
    let mut small_cloud_bytes: u64 = 0;
    let mut small_count: u32 = 0;
    let mut accounted_total: u64 = 0;

    for child_id in tree.children(dir_id) {
        let Some(child) = tree.get(child_id) else {
            continue;
        };
        let sz = child.effective_size(size_mode, filter_active, include_cloud_overlay);
        if sz == 0 {
            continue;
        }
        let local_sz = match size_mode {
            SizeMode::Allocated => child.allocated_size,
            SizeMode::Logical => child.logical_size,
            SizeMode::CloudOnly => 0,
        };
        let cloud_sz = if include_cloud_overlay || size_mode == SizeMode::CloudOnly {
            child.cloud_size
        } else {
            0
        };

        accounted_total = accounted_total.saturating_add(sz);
        if sz >= min_bytes.max(1) {
            items.push(LayoutItem {
                node_id: child_id,
                size: sz,
                local_size: local_sz,
                cloud_size: cloud_sz,
                collapsed_count: None,
            });
        } else {
            small_bytes = small_bytes.saturating_add(sz);
            small_local_bytes = small_local_bytes.saturating_add(local_sz);
            small_cloud_bytes = small_cloud_bytes.saturating_add(cloud_sz);
            small_count = small_count.saturating_add(1);
        }
    }

    if accounted_total == 0 {
        return;
    }

    // 如果可见大项过多，按体积截断保留最显著的前 256 项，其余并入聚合尾项
    items.sort_unstable_by_key(|item| std::cmp::Reverse(item.size));
    const MAX_DIRECT_ITEMS: usize = 256;
    if items.len() > MAX_DIRECT_ITEMS {
        for tail in items.drain(MAX_DIRECT_ITEMS..) {
            small_bytes = small_bytes.saturating_add(tail.size);
            small_local_bytes = small_local_bytes.saturating_add(tail.local_size);
            small_cloud_bytes = small_cloud_bytes.saturating_add(tail.cloud_size);
            small_count = small_count.saturating_add(1);
        }
    }

    if small_bytes > 0 && small_count > 0 {
        items.push(LayoutItem {
            node_id: dir_id,
            size: small_bytes,
            local_size: small_local_bytes,
            cloud_size: small_cloud_bytes,
            collapsed_count: Some(small_count),
        });
    }

    if items.is_empty() {
        return;
    }

    // 第二段：执行标准 Squarified Treemap 划分，得到每个条目的屏幕矩形
    let mut placed: Vec<(LayoutItem, Rect)> = Vec::with_capacity(items.len());
    squarify(&items, accounted_total, bounds, &mut placed);

    // 第三段：发射当前层矩形，并对面积充裕的目录递归展开内部子项
    let gap = if depth == 0 { 1.5 } else { 1.0 };

    for (item, raw_rect) in placed {
        if out.len() >= cfg.max_rects {
            break;
        }
        let rect = if raw_rect.width() > gap * 3.0 && raw_rect.height() > gap * 3.0 {
            raw_rect.shrink(gap * 0.5)
        } else {
            raw_rect
        };
        if rect.width() < 2.0 || rect.height() < 2.0 {
            continue;
        }

        // 折叠聚合块直接作为叶子发射，不再下钻
        if let Some(cnt) = item.collapsed_count {
            let pure_cloud = item.local_size == 0 && item.cloud_size > 0;
            out.push(TreemapRect {
                node_id: item.node_id,
                parent_id: dir_id,
                rect,
                header_rect: None,
                kind: NodeKind::Other,
                category: FileCategory::Other,
                size: item.size,
                local_size: item.local_size,
                cloud_size: item.cloud_size,
                is_cloud_only: pure_cloud,
                mtime_secs: 0,
                depth,
                expanded: false,
                collapsed_count: Some(cnt),
            });
            continue;
        }

        let Some(node) = tree.get(item.node_id) else {
            continue;
        };

        if node.kind == NodeKind::Dir {
            let pure_cloud = item.local_size == 0 && item.cloud_size > 0;
            let can_expand = depth < cfg.max_depth
                && rect.width() >= cfg.min_expand_w
                && rect.height() >= cfg.min_expand_h
                && node.first_child.is_valid();

            if can_expand {
                // SpaceSniffer 灵魂所在：目录顶栏显示名称与总大小，下方留内边距装子方块
                let header_h = if depth == 0 {
                    20.0
                } else if depth == 1 {
                    18.0
                } else {
                    16.0
                };
                let pad = if depth == 0 { 3.0 } else { 2.0 };
                let header_rect = Rect::from_min_max(
                    rect.min,
                    Pos2::new(rect.max.x, (rect.min.y + header_h).min(rect.max.y)),
                );
                let inner_rect = Rect::from_min_max(
                    Pos2::new(rect.min.x + pad, rect.min.y + header_h + 1.0),
                    Pos2::new(rect.max.x - pad, rect.max.y - pad),
                );

                let actually_expanded = inner_rect.width() >= 14.0 && inner_rect.height() >= 14.0;
                out.push(TreemapRect {
                    node_id: item.node_id,
                    parent_id: dir_id,
                    rect,
                    header_rect: Some(header_rect),
                    kind: NodeKind::Dir,
                    category: FileCategory::Directory,
                    size: item.size,
                    local_size: item.local_size,
                    cloud_size: item.cloud_size,
                    is_cloud_only: pure_cloud,
                    mtime_secs: node.mtime_secs,
                    depth,
                    expanded: actually_expanded,
                    collapsed_count: None,
                });

                if actually_expanded {
                    layout_directory(
                        tree,
                        item.node_id,
                        inner_rect,
                        depth + 1,
                        size_mode,
                        filter_active,
                        include_cloud_overlay,
                        cfg,
                        out,
                    );
                }
            } else {
                out.push(TreemapRect {
                    node_id: item.node_id,
                    parent_id: dir_id,
                    rect,
                    header_rect: None,
                    kind: NodeKind::Dir,
                    category: FileCategory::Directory,
                    size: item.size,
                    local_size: item.local_size,
                    cloud_size: item.cloud_size,
                    is_cloud_only: pure_cloud,
                    mtime_secs: node.mtime_secs,
                    depth,
                    expanded: false,
                    collapsed_count: None,
                });
            }
        } else {
            out.push(TreemapRect {
                node_id: item.node_id,
                parent_id: dir_id,
                rect,
                header_rect: None,
                kind: node.kind,
                category: node.category,
                size: item.size,
                local_size: item.local_size,
                cloud_size: item.cloud_size,
                is_cloud_only: node.is_cloud_only(),
                mtime_secs: node.mtime_secs,
                depth,
                expanded: false,
                collapsed_count: None,
            });
        }
    }
}

/// Bruls–Huizing–van Wijk Squarified Treemap 核心划分算法。
///
/// 每次在剩余矩形的较短边上贪心拼凑一行，只要新加入一项不会让该行的最差长宽比变坏就继续塞入；
/// 一旦变坏，立即定稿当前行并裁切出剩余矩形继续排版下一行。
fn squarify(
    items: &[LayoutItem],
    total_size: u64,
    mut rem_rect: Rect,
    out: &mut Vec<(LayoutItem, Rect)>,
) {
    if items.is_empty() || total_size == 0 {
        return;
    }

    let total_area = (rem_rect.width() as f64) * (rem_rect.height() as f64);
    if total_area <= 0.0 {
        return;
    }

    // 预把字节数换算为精确像素面积，避免循环内反复做除法
    let scale = total_area / (total_size as f64);
    let areas: Vec<f64> = items.iter().map(|it| (it.size as f64) * scale).collect();

    let mut idx = 0usize;
    while idx < items.len() {
        let w = (rem_rect.width() as f64).min(rem_rect.height() as f64);
        if w <= 0.001 {
            break;
        }

        let row_start = idx;
        let mut row_sum = areas[idx];
        let mut row_min = areas[idx];
        let mut row_max = areas[idx];
        let mut best_worst = worst_ratio(row_sum, row_min, row_max, w);
        idx += 1;

        while idx < items.len() {
            let next_a = areas[idx];
            let cand_sum = row_sum + next_a;
            let cand_min = row_min.min(next_a);
            let cand_max = row_max.max(next_a);
            let cand_worst = worst_ratio(cand_sum, cand_min, cand_max, w);
            if cand_worst <= best_worst {
                row_sum = cand_sum;
                row_min = cand_min;
                row_max = cand_max;
                best_worst = cand_worst;
                idx += 1;
            } else {
                break;
            }
        }

        // 将 [row_start..idx] 这一行沿着较短边依次贴满，并更新剩余矩形 rem_rect
        let horizontal_strip = rem_rect.width() <= rem_rect.height();
        if horizontal_strip {
            let strip_h = if rem_rect.width() > 0.0 {
                (row_sum / rem_rect.width() as f64) as f32
            } else {
                0.0
            }
            .min(rem_rect.height());

            let mut x = rem_rect.min.x;
            for k in row_start..idx {
                let frac = if row_sum > 0.0 {
                    areas[k] / row_sum
                } else {
                    0.0
                };
                let item_w = if k + 1 == idx {
                    (rem_rect.max.x - x).max(0.0)
                } else {
                    (rem_rect.width() as f64 * frac) as f32
                };
                let r = Rect::from_min_max(
                    Pos2::new(x, rem_rect.min.y),
                    Pos2::new((x + item_w).min(rem_rect.max.x), rem_rect.min.y + strip_h),
                );
                out.push((items[k], r));
                x += item_w;
            }
            rem_rect.min.y = (rem_rect.min.y + strip_h).min(rem_rect.max.y);
        } else {
            let strip_w = if rem_rect.height() > 0.0 {
                (row_sum / rem_rect.height() as f64) as f32
            } else {
                0.0
            }
            .min(rem_rect.width());

            let mut y = rem_rect.min.y;
            for k in row_start..idx {
                let frac = if row_sum > 0.0 {
                    areas[k] / row_sum
                } else {
                    0.0
                };
                let item_h = if k + 1 == idx {
                    (rem_rect.max.y - y).max(0.0)
                } else {
                    (rem_rect.height() as f64 * frac) as f32
                };
                let r = Rect::from_min_max(
                    Pos2::new(rem_rect.min.x, y),
                    Pos2::new(rem_rect.min.x + strip_w, (y + item_h).min(rem_rect.max.y)),
                );
                out.push((items[k], r));
                y += item_h;
            }
            rem_rect.min.x = (rem_rect.min.x + strip_w).min(rem_rect.max.x);
        }
    }
}

/// 计算给定面积行在短边长度为 `side` 时的最差长宽比（>= 1.0，越接近 1.0 越方正）。
#[inline]
fn worst_ratio(sum: f64, min_a: f64, max_a: f64, side: f64) -> f64 {
    if min_a <= 0.0 || sum <= 0.0 || side <= 0.0 {
        return f64::INFINITY;
    }
    let s2 = sum * sum;
    let w2 = side * side;
    let r1 = (w2 * max_a) / s2;
    let r2 = s2 / (w2 * min_a);
    r1.max(r2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::{ROOT_SCAN_ID, ScannedEntry};
    use std::path::PathBuf;

    #[test]
    fn test_squarify_fills_bounds_proportionally() {
        let mut tree = DiskTree::new(PathBuf::from("/tmp/t"));
        tree.ingest_scan_batch(
            ROOT_SCAN_ID,
            vec![
                ScannedEntry {
                    name: "a.bin".into(),
                    kind: NodeKind::File,
                    child_scan_id: 0,
                    allocated_size: 600,
                    logical_size: 600,
                    mtime_secs: 1,
                    file_id: 1,
                    dev_id: 1,
                    is_hardlink_dup: false,
                    is_cloud_only: false,
                    is_hidden: false,
                },
                ScannedEntry {
                    name: "b.bin".into(),
                    kind: NodeKind::File,
                    child_scan_id: 0,
                    allocated_size: 300,
                    logical_size: 300,
                    mtime_secs: 1,
                    file_id: 2,
                    dev_id: 1,
                    is_hardlink_dup: false,
                    is_cloud_only: false,
                    is_hidden: false,
                },
                ScannedEntry {
                    name: "c.bin".into(),
                    kind: NodeKind::File,
                    child_scan_id: 0,
                    allocated_size: 100,
                    logical_size: 100,
                    mtime_secs: 1,
                    file_id: 3,
                    dev_id: 1,
                    is_hardlink_dup: false,
                    is_cloud_only: false,
                    is_hidden: false,
                },
            ],
            None,
            SizeMode::Allocated,
            true,
        );

        let mut cache = TreemapLayoutCache::default();
        let canvas = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1000.0, 600.0));
        cache.ensure_layout(
            &tree,
            tree.root(),
            canvas,
            SizeMode::Allocated,
            false,
            true,
            3,
        );

        assert_eq!(cache.rects.len(), 3);
        let a_area = cache.rects[0].rect.area();
        let b_area = cache.rects[1].rect.area();
        // 600 vs 300 的面积比应非常接近 2:1
        let ratio = a_area / b_area;
        assert!(ratio > 1.85 && ratio < 2.15, "意外面积比: {ratio}");
    }
}
