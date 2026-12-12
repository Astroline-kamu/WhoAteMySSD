/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:20 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! 高密度扁平 Arena 磁盘内存树。
//!
//! 设计取舍：
//! - **单连续节点池 (`Vec<Node>`) + 单连续字节字符串池 (`Vec<u8>`)**：
//!   彻底消灭百万文件场景下的百万次 `malloc` 碎片与 64 位指针开销，单节点仅约 64 字节，
//!   百万个文件仅占约 75~90 MB 内存，缓存命中率远高于传统的 `Arc<Mutex<Node>>` 树结构。
//! - **侵入式子/兄弟双向链表**：
//!   子目录插入与实时删除均为 $O(1)$，不需要为几十万个空目录各养一个 `Vec<NodeId>`。
//! - **FreeList 槽位回收**：
//!   FSEvents 删掉一棵旧子树后，空闲槽位立刻放回回收栈供新文件复用，不产生长期内存泄漏。
//! - **无序批次乱序吸收**：
//!   多线程工作窃取扫描时，子目录可能比父目录先跑完；`pending_batches` 暂存先到的孤儿批次，
//!   等父节点落座后立刻级联拼装并一次性沿祖先链聚合汇总体积。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;

use crate::filter::FilterQuery;
use crate::model::{FileCategory, FlashKind, NodeId, NodeKind, SizeMode, display_node_name};
use crate::scanner::macos_bulk::SingleEntryMeta;
use crate::scanner::{ROOT_SCAN_ID, ScannedEntry, SubtreeSnapshot};

// 节点位标志定义
const FLAG_ALIVE: u8 = 1 << 0;
const FLAG_HARDLINK_DUP: u8 = 1 << 1;
const FLAG_HIDDEN: u8 = 1 << 2;
const FLAG_FILTER_MATCH: u8 = 1 << 3;
const FLAG_CLOUD_ONLY: u8 = 1 << 4;

/// 实时变动脉冲状态（独立存放，避免撑大百万个静止节点）。
#[derive(Debug, Clone, Copy)]
pub struct FlashState {
    pub started_at: Instant,
    pub kind: FlashKind,
}

/// 单条由 FSEvents 或手动重扫产生的树变更摘要，供右侧实时活动流展示。
#[derive(Debug, Clone)]
pub struct TreeActivity {
    pub timestamp: Instant,
    pub path: PathBuf,
    pub node_id: Option<NodeId>,
    pub kind: FlashKind,
    pub delta_allocated: i64,
    pub delta_logical: i64,
    pub summary: String,
}

/// 扁平内存池中的单个文件/目录节点。
///
/// 布局紧凑，字段按对齐顺序排布，避免结构体内部填充浪费内存。
#[derive(Debug, Clone)]
pub struct Node {
    /// 磁盘物理占用字节数（目录为整棵子树本地汇总，纯云端占位文件为 0）。
    pub allocated_size: u64,
    /// 本地已下载文件逻辑字节数（目录为整棵子树本地汇总，纯云端占位文件为 0）。
    pub logical_size: u64,
    /// 纯云端未下载占位文件（`SF_DATALESS` / `.icloud`）的云端逻辑体积汇总（不占本地 SSD）。
    pub cloud_size: u64,
    /// 当前 SpaceSniffer 过滤器激活时的匹配体积汇总。
    pub filtered_size: u64,
    /// 最后修改时间戳（Unix 秒）。
    pub mtime_secs: i64,
    /// 字符串池中的起始字节偏移。
    name_offset: u32,
    /// 父节点索引（根节点的父为 `NodeId::NONE`）。
    pub parent: NodeId,
    /// 第一个子节点索引。
    pub first_child: NodeId,
    /// 下一个兄弟节点索引。
    pub next_sibling: NodeId,
    /// 上一个兄弟节点索引。
    pub prev_sibling: NodeId,
    /// 子树包含的文件总数（普通文件自身为 1）。
    pub file_count: u32,
    /// 子树包含的子目录总数（不含自身）。
    pub dir_count: u32,
    /// 名称字节长度。
    name_len: u16,
    /// 节点类型。
    pub kind: NodeKind,
    /// 扩展名分类。
    pub category: FileCategory,
    /// 位标志（存活、重复硬链接、隐藏、过滤命中）。
    flags: u8,
}

impl Node {
    /// 节点是否仍存活（未进入 FreeList）。
    #[inline]
    pub fn is_alive(&self) -> bool {
        (self.flags & FLAG_ALIVE) != 0
    }

    /// 是否为去重归零的重复硬链接。
    #[inline]
    pub fn is_hardlink_dup(&self) -> bool {
        (self.flags & FLAG_HARDLINK_DUP) != 0
    }

    /// 是否隐藏文件/目录。
    #[inline]
    pub fn is_hidden(&self) -> bool {
        (self.flags & FLAG_HIDDEN) != 0
    }

    /// 是否为未下载到本地的纯云端占位文件（`SF_DATALESS` / `.icloud`）。
    #[inline]
    pub fn is_cloud_only(&self) -> bool {
        (self.flags & FLAG_CLOUD_ONLY) != 0
    }

    /// 当前过滤器是否命中该节点。
    #[inline]
    pub fn is_filter_match(&self) -> bool {
        (self.flags & FLAG_FILTER_MATCH) != 0
    }

    /// 读取当前有效展示体积（考虑大小口径、是否叠加云端虚线占位以及过滤器是否激活）。
    #[inline]
    pub fn effective_size(
        &self,
        size_mode: SizeMode,
        filter_active: bool,
        include_cloud_overlay: bool,
    ) -> u64 {
        if filter_active {
            self.filtered_size
        } else {
            self.raw_display_size(size_mode, include_cloud_overlay)
        }
    }

    /// 按大小口径读取未过滤的单一口径体积（不含叠加）。
    #[inline]
    pub fn raw_size(&self, size_mode: SizeMode) -> u64 {
        match size_mode {
            SizeMode::Allocated => self.allocated_size,
            SizeMode::Logical => self.logical_size,
            SizeMode::CloudOnly => self.cloud_size,
        }
    }

    /// 按大小口径与「虚线显示云端」开关读取用于 Treemap 面积分配的展示体积。
    #[inline]
    pub fn raw_display_size(&self, size_mode: SizeMode, include_cloud_overlay: bool) -> u64 {
        match size_mode {
            SizeMode::Allocated => {
                if include_cloud_overlay {
                    self.allocated_size.saturating_add(self.cloud_size)
                } else {
                    self.allocated_size
                }
            }
            SizeMode::Logical => {
                if include_cloud_overlay {
                    self.logical_size.saturating_add(self.cloud_size)
                } else {
                    self.logical_size
                }
            }
            SizeMode::CloudOnly => self.cloud_size,
        }
    }
}

/// 整棵扫描目录的 Arena 扁平内存树。
///
/// 就像把散落在屋里各处的零碎物件按编号齐齐码进一整排窄格柜子里，名字另抄在一张长签条上；
/// 以后无论是顺手抽走一格，还是突然塞进来一摞新文件，都只动几个编号，不用把整面墙拆了重砌。
pub struct DiskTree {
    /// 规范化后的扫描根路径。
    pub root_path: PathBuf,
    /// 所有节点的连续存储数组（索引 0 固定为根节点）。
    nodes: Vec<Node>,
    /// 所有节点名称拼接存放的连续 UTF-8 字节池。
    name_slab: Vec<u8>,
    /// 已删除节点的槽位回收栈。
    free_list: Vec<NodeId>,
    /// 当前存活节点总数（含根）。
    pub alive_nodes: usize,
    /// 单调递增的结构/体积版本号，供 Treemap 布局缓存做脏检测。
    pub generation: u64,
    /// 扫描进行中的 `scan_id -> NodeId` 临时映射表。
    scan_id_to_node: FxHashMap<u64, NodeId>,
    /// 扫描进行中乱序早到的子目录批次暂存表。
    pending_batches: FxHashMap<u64, Vec<ScannedEntry>>,
    /// 当前正在闪烁脉冲高亮的节点集合。
    flashes: FxHashMap<NodeId, FlashState>,
    /// 最近产生的实时磁盘变动活动日志（环形队列，保留最新 200 条）。
    pub activities: VecDeque<TreeActivity>,
}

impl DiskTree {
    /// 为指定根路径初始化一棵新的内存树（仅包含索引 0 的根节点）。
    pub fn new(root_path: PathBuf) -> Self {
        let mut tree = Self {
            root_path: root_path.clone(),
            nodes: Vec::with_capacity(4096),
            name_slab: Vec::with_capacity(64 * 1024),
            free_list: Vec::new(),
            alive_nodes: 0,
            generation: 1,
            scan_id_to_node: FxHashMap::default(),
            pending_batches: FxHashMap::default(),
            flashes: FxHashMap::default(),
            activities: VecDeque::with_capacity(200),
        };

        let root_name = if root_path == Path::new("/") {
            "/".to_string()
        } else {
            root_path
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| root_path.display().to_string())
        };

        let root_id = tree.alloc_node(
            &root_name,
            NodeKind::Dir,
            0,
            0,
            0,
            0,
            false,
            false,
            false,
            NodeId::NONE,
        );
        debug_assert_eq!(root_id, NodeId(0));
        tree.scan_id_to_node.insert(ROOT_SCAN_ID, root_id);
        tree
    }

    /// 根节点固定为 `NodeId(0)`。
    #[inline]
    pub const fn root(&self) -> NodeId {
        NodeId(0)
    }

    /// 按索引读取节点引用（若越界或已删除则返回 `None`）。
    #[inline]
    pub fn get(&self, id: NodeId) -> Option<&Node> {
        if !id.is_valid() {
            return None;
        }
        let n = self.nodes.get(id.index())?;
        if n.is_alive() { Some(n) } else { None }
    }

    /// 零分配读取节点名称切片。
    #[inline]
    pub fn name(&self, id: NodeId) -> &str {
        let Some(node) = self.get(id) else {
            return "";
        };
        let start = node.name_offset as usize;
        let end = start + node.name_len as usize;
        std::str::from_utf8(&self.name_slab[start..end]).unwrap_or("")
    }

    /// 遍历某个目录节点的全部直接子节点。
    #[inline]
    pub fn children(&self, parent: NodeId) -> ChildIter<'_> {
        let next = self
            .get(parent)
            .map(|n| n.first_child)
            .unwrap_or(NodeId::NONE);
        ChildIter { tree: self, next }
    }

    /// 沿父链还原任意节点的完整绝对路径。
    pub fn full_path(&self, id: NodeId) -> PathBuf {
        if id == self.root() {
            return self.root_path.clone();
        }
        let mut parts: Vec<&str> = Vec::with_capacity(16);
        let mut cur = id;
        while cur.is_valid() && cur != self.root() {
            let Some(node) = self.get(cur) else {
                break;
            };
            parts.push(self.name(cur));
            cur = node.parent;
        }
        let mut path = self.root_path.clone();
        for seg in parts.into_iter().rev() {
            path.push(seg);
        }
        path
    }

    /// 返回从根到目标节点的祖先路径链（包含根与目标自身），供面包屑导航栏直接渲染。
    pub fn ancestor_chain(&self, id: NodeId) -> Vec<NodeId> {
        let mut chain = Vec::with_capacity(16);
        let mut cur = id;
        while cur.is_valid() {
            let Some(node) = self.get(cur) else {
                break;
            };
            chain.push(cur);
            if cur == self.root() {
                break;
            }
            cur = node.parent;
        }
        chain.reverse();
        chain
    }

    /// 吸收来自多线程扫描器的单个目录批次。
    ///
    /// 若该批次的父目录尚未登记（兄弟线程窃取并先跑完了），则先暂存在 `pending_batches`；
    /// 一旦父目录落座，便立即迭代冲刷整串挂起子批次，确保整趟扫描零丢失、零栈溢出。
    pub fn ingest_scan_batch(
        &mut self,
        parent_scan_id: u64,
        entries: Vec<ScannedEntry>,
        active_filter: Option<&FilterQuery>,
        size_mode: SizeMode,
        include_cloud_overlay: bool,
    ) {
        let Some(&parent_node) = self.scan_id_to_node.get(&parent_scan_id) else {
            self.pending_batches.insert(parent_scan_id, entries);
            return;
        };

        let mut queue: VecDeque<(NodeId, Vec<ScannedEntry>)> = VecDeque::new();
        queue.push_back((parent_node, entries));

        while let Some((dir_node, dir_entries)) = queue.pop_front() {
            if !self.is_alive(dir_node) {
                continue;
            }

            // 检查当前目录链路是否已被排除（仅在过滤激活时判断）
            let parent_excluded = active_filter
                .map(|f| self.is_ancestor_excluded(dir_node, f))
                .unwrap_or(false);

            let mut sum_alloc: i64 = 0;
            let mut sum_logical: i64 = 0;
            let mut sum_cloud: i64 = 0;
            let mut sum_filtered: i64 = 0;
            let mut sum_files: i64 = 0;
            let mut sum_dirs: i64 = 0;

            for entry in dir_entries {
                let (node_alloc, node_logical, node_cloud) = if entry.is_cloud_only {
                    (0, 0, entry.logical_size)
                } else {
                    (entry.allocated_size, entry.logical_size, 0)
                };

                let child_id = self.alloc_node(
                    &entry.name,
                    entry.kind,
                    node_alloc,
                    node_logical,
                    node_cloud,
                    entry.mtime_secs,
                    entry.is_hardlink_dup,
                    entry.is_cloud_only,
                    entry.is_hidden,
                    dir_node,
                );
                self.link_child(dir_node, child_id);

                match entry.kind {
                    NodeKind::Dir => {
                        sum_dirs += 1;
                        if entry.child_scan_id != 0 {
                            self.scan_id_to_node.insert(entry.child_scan_id, child_id);
                            if let Some(parked) = self.pending_batches.remove(&entry.child_scan_id)
                            {
                                queue.push_back((child_id, parked));
                            }
                        }
                    }
                    NodeKind::File | NodeKind::Symlink | NodeKind::Other => {
                        sum_files += 1;
                        sum_alloc += node_alloc as i64;
                        sum_logical += node_logical as i64;
                        sum_cloud += node_cloud as i64;

                        if let Some(filter) = active_filter
                            && !parent_excluded
                        {
                            let node = &mut self.nodes[child_id.index()];
                            let raw = node.raw_display_size(size_mode, include_cloud_overlay);
                            let match_name = display_node_name(&entry.name, entry.is_cloud_only);
                            if filter.matches_file(
                                match_name,
                                raw,
                                entry.mtime_secs,
                                node.category,
                                entry.is_cloud_only,
                            ) {
                                node.flags |= FLAG_FILTER_MATCH;
                                node.filtered_size = raw;
                                sum_filtered += raw as i64;
                            }
                        }
                    }
                }
            }

            // 整个目录的所有文件合并成一次向上传播，极大减少父链遍历次数
            self.propagate_deltas(
                dir_node,
                sum_alloc,
                sum_logical,
                sum_cloud,
                sum_filtered,
                sum_files,
                sum_dirs,
            );
        }

        self.generation = self.generation.wrapping_add(1);
    }

    /// 初始扫描完成后释放临时映射表内存。
    pub fn finalize_scan(&mut self) {
        self.scan_id_to_node.clear();
        self.scan_id_to_node.shrink_to_fit();
        self.pending_batches.clear();
        self.pending_batches.shrink_to_fit();
    }

    /// 根据绝对路径在内存树中定位对应节点。
    pub fn resolve_path(&self, abs_path: &Path) -> Option<NodeId> {
        let rel = abs_path.strip_prefix(&self.root_path).ok()?;
        let mut cur = self.root();
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    let name = seg.to_string_lossy();
                    cur = self.find_child_by_name(cur, &name)?;
                }
                Component::CurDir => continue,
                _ => return None,
            }
        }
        Some(cur)
    }

    /// 实时同步单个普通文件/符号链接（来自 FSEvents `stat-reconcile`）。
    ///
    /// - 若节点不存在，自动补全缺失父目录链并插入新文件；
    /// - 若节点已存在，精确计算体积差值并向上传播；
    /// - 为变动节点及祖先路径点亮 SpaceSniffer 脉冲边框并写入实时活动流。
    pub fn upsert_file_by_path(
        &mut self,
        abs_path: &Path,
        meta: &SingleEntryMeta,
        active_filter: Option<&FilterQuery>,
        size_mode: SizeMode,
        include_cloud_overlay: bool,
        now: Instant,
    ) -> bool {
        let Ok(rel) = abs_path.strip_prefix(&self.root_path) else {
            return false;
        };
        let components: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if components.is_empty() {
            return false;
        }

        let (parent_segs, file_name) = components.split_at(components.len() - 1);
        let file_name = &file_name[0];
        let parent_id = self.ensure_dir_chain(parent_segs, meta.mtime_secs);

        let (new_alloc, new_logical, new_cloud) = if meta.is_cloud_only {
            (0, 0, meta.logical_size)
        } else {
            (meta.allocated_size, meta.logical_size, 0)
        };

        if let Some(existing_id) = self.find_child_by_name(parent_id, file_name) {
            let existing_kind = self.nodes[existing_id.index()].kind;
            // 若旧节点原本是目录而现在被同名文件替换，先拆掉旧目录子树
            if existing_kind == NodeKind::Dir && meta.kind != NodeKind::Dir {
                self.remove_node_internal(existing_id);
            } else {
                let old_alloc = self.nodes[existing_id.index()].allocated_size;
                let old_logical = self.nodes[existing_id.index()].logical_size;
                let old_cloud = self.nodes[existing_id.index()].cloud_size;
                let old_filtered = self.nodes[existing_id.index()].filtered_size;
                let cat = self.nodes[existing_id.index()].category;

                let d_alloc = new_alloc as i64 - old_alloc as i64;
                let d_logical = new_logical as i64 - old_logical as i64;
                let d_cloud = new_cloud as i64 - old_cloud as i64;

                let (new_filtered, matched) = match active_filter {
                    Some(f) if !self.is_ancestor_excluded(parent_id, f) => {
                        let raw = match size_mode {
                            SizeMode::Allocated => {
                                if include_cloud_overlay {
                                    new_alloc.saturating_add(new_cloud)
                                } else {
                                    new_alloc
                                }
                            }
                            SizeMode::Logical => {
                                if include_cloud_overlay {
                                    new_logical.saturating_add(new_cloud)
                                } else {
                                    new_logical
                                }
                            }
                            SizeMode::CloudOnly => new_cloud,
                        };
                        let match_name = display_node_name(file_name, meta.is_cloud_only);
                        if f.matches_file(match_name, raw, meta.mtime_secs, cat, meta.is_cloud_only)
                        {
                            (raw, true)
                        } else {
                            (0, false)
                        }
                    }
                    _ => (0, false),
                };
                let d_filtered = new_filtered as i64 - old_filtered as i64;

                {
                    let n = &mut self.nodes[existing_id.index()];
                    n.allocated_size = new_alloc;
                    n.logical_size = new_logical;
                    n.cloud_size = new_cloud;
                    n.filtered_size = new_filtered;
                    n.mtime_secs = meta.mtime_secs;
                    n.kind = meta.kind;
                    if meta.is_cloud_only {
                        n.flags |= FLAG_CLOUD_ONLY;
                    } else {
                        n.flags &= !FLAG_CLOUD_ONLY;
                    }
                    if matched {
                        n.flags |= FLAG_FILTER_MATCH;
                    } else {
                        n.flags &= !FLAG_FILTER_MATCH;
                    }
                }

                if d_alloc != 0 || d_logical != 0 || d_cloud != 0 || d_filtered != 0 {
                    self.propagate_deltas(parent_id, d_alloc, d_logical, d_cloud, d_filtered, 0, 0);
                }

                let flash_kind = if d_alloc >= 0 && d_logical >= 0 {
                    FlashKind::Grow
                } else {
                    FlashKind::Shrink
                };
                self.mark_flash_chain(existing_id, flash_kind, now);
                if d_alloc != 0 || d_logical != 0 || d_cloud != 0 {
                    let summary = if meta.is_cloud_only && d_alloc < 0 {
                        "已释放本地副本（保留云端）"
                    } else if !meta.is_cloud_only && d_cloud < 0 {
                        "云文件已下载到本地"
                    } else if d_alloc >= 0 {
                        "文件写入/增大"
                    } else {
                        "文件截断/缩小"
                    };
                    self.push_activity(TreeActivity {
                        timestamp: now,
                        path: abs_path.to_path_buf(),
                        node_id: Some(existing_id),
                        kind: flash_kind,
                        delta_allocated: d_alloc,
                        delta_logical: d_logical,
                        summary: summary.to_string(),
                    });
                }
                self.generation = self.generation.wrapping_add(1);
                return true;
            }
        }

        // 全新文件插入
        let child_id = self.alloc_node(
            file_name,
            meta.kind,
            new_alloc,
            new_logical,
            new_cloud,
            meta.mtime_secs,
            false,
            meta.is_cloud_only,
            meta.is_hidden,
            parent_id,
        );
        self.link_child(parent_id, child_id);

        let mut d_filtered: i64 = 0;
        if let Some(f) = active_filter
            && !self.is_ancestor_excluded(parent_id, f)
        {
            let node = &mut self.nodes[child_id.index()];
            let raw = node.raw_display_size(size_mode, include_cloud_overlay);
            let match_name = display_node_name(file_name, meta.is_cloud_only);
            if f.matches_file(
                match_name,
                raw,
                meta.mtime_secs,
                node.category,
                meta.is_cloud_only,
            ) {
                node.flags |= FLAG_FILTER_MATCH;
                node.filtered_size = raw;
                d_filtered = raw as i64;
            }
        }

        self.propagate_deltas(
            parent_id,
            new_alloc as i64,
            new_logical as i64,
            new_cloud as i64,
            d_filtered,
            1,
            0,
        );
        self.mark_flash_chain(child_id, FlashKind::Grow, now);
        self.push_activity(TreeActivity {
            timestamp: now,
            path: abs_path.to_path_buf(),
            node_id: Some(child_id),
            kind: FlashKind::Grow,
            delta_allocated: new_alloc as i64,
            delta_logical: new_logical as i64,
            summary: if meta.is_cloud_only {
                "新建云端占位文件".to_string()
            } else {
                "新建文件".to_string()
            },
        });
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// 实时删除指定路径对应的节点及其整棵子树（来自 FSEvents `ENOENT` 对账或用户移入废纸篓）。
    pub fn remove_by_path(&mut self, abs_path: &Path, now: Instant) -> bool {
        let Some(target_id) = self.resolve_path(abs_path) else {
            return false;
        };
        if target_id == self.root() {
            return false;
        }

        let parent_id = self.nodes[target_id.index()].parent;
        let old_alloc = self.nodes[target_id.index()].allocated_size as i64;
        let old_logical = self.nodes[target_id.index()].logical_size as i64;
        let was_dir = self.nodes[target_id.index()].kind == NodeKind::Dir;

        self.remove_node_internal(target_id);
        self.mark_flash_chain(parent_id, FlashKind::Remove, now);
        self.push_activity(TreeActivity {
            timestamp: now,
            path: abs_path.to_path_buf(),
            node_id: Some(parent_id),
            kind: FlashKind::Remove,
            delta_allocated: -old_alloc,
            delta_logical: -old_logical,
            summary: if was_dir {
                "移除目录".to_string()
            } else {
                "移除文件".to_string()
            },
        });
        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// 用最新抓取的子树快照替换指定目录的内容（用于 FSEvents 目录创建/移入与手动重扫子树）。
    pub fn replace_dir_subtree(
        &mut self,
        abs_path: &Path,
        snapshots: Vec<SubtreeSnapshot>,
        active_filter: Option<&FilterQuery>,
        size_mode: SizeMode,
        include_cloud_overlay: bool,
        now: Instant,
    ) -> bool {
        let Ok(rel) = abs_path.strip_prefix(&self.root_path) else {
            return false;
        };
        let segs: Vec<String> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();

        let dir_id = if segs.is_empty() {
            self.root()
        } else {
            self.ensure_dir_chain(&segs, crate::model::now_unix_secs())
        };

        let before_alloc = self.nodes[dir_id.index()].allocated_size as i64;
        let before_logical = self.nodes[dir_id.index()].logical_size as i64;

        // 先回收旧的直接与间接子节点
        let mut old_children = Vec::new();
        let mut c = self.nodes[dir_id.index()].first_child;
        while c.is_valid() {
            let next = self.nodes[c.index()].next_sibling;
            old_children.push(c);
            c = next;
        }
        for child in old_children {
            self.remove_node_internal(child);
        }

        // 再把最新快照挂进当前目录并汇总差值
        self.insert_snapshot_children(
            dir_id,
            snapshots,
            active_filter,
            size_mode,
            include_cloud_overlay,
        );

        let after_alloc = self.nodes[dir_id.index()].allocated_size as i64;
        let after_logical = self.nodes[dir_id.index()].logical_size as i64;
        let d_alloc = after_alloc - before_alloc;
        let d_logical = after_logical - before_logical;

        let flash_kind = if d_alloc > 0 || d_logical > 0 {
            FlashKind::Grow
        } else if d_alloc < 0 || d_logical < 0 {
            FlashKind::Shrink
        } else {
            FlashKind::Grow
        };
        self.mark_flash_chain(dir_id, flash_kind, now);

        if d_alloc != 0 || d_logical != 0 {
            self.push_activity(TreeActivity {
                timestamp: now,
                path: abs_path.to_path_buf(),
                node_id: Some(dir_id),
                kind: flash_kind,
                delta_allocated: d_alloc,
                delta_logical: d_logical,
                summary: "目录同步更新".to_string(),
            });
        }

        self.generation = self.generation.wrapping_add(1);
        true
    }

    /// 按当前 SpaceSniffer 过滤表达式全树重算 `filtered_size`（迭代后序遍历，零递归溢出风险）。
    pub fn recompute_filter(
        &mut self,
        filter: &FilterQuery,
        size_mode: SizeMode,
        include_cloud_overlay: bool,
    ) {
        if !filter.is_active() {
            self.generation = self.generation.wrapping_add(1);
            return;
        }

        // 第一段：显式栈做先序下钻，同时把访问顺序记入 post_order 以便逆序汇总
        // 携带 (node_id, excluded_by_ancestor) 两个状态，被排除目录整棵跳过
        let mut stack: Vec<(NodeId, bool)> = Vec::with_capacity(1024);
        let mut post_order: Vec<NodeId> = Vec::with_capacity(self.alive_nodes.min(65536));
        stack.push((self.root(), false));

        while let Some((id, parent_excluded)) = stack.pop() {
            if !self.is_alive(id) {
                continue;
            }
            let kind = self.nodes[id.index()].kind;
            match kind {
                NodeKind::Dir => {
                    let excluded = parent_excluded
                        || (id != self.root() && filter.is_dir_excluded(self.name(id)));
                    {
                        let n = &mut self.nodes[id.index()];
                        n.filtered_size = 0;
                        n.flags &= !FLAG_FILTER_MATCH;
                    }
                    if !excluded {
                        post_order.push(id);
                        let mut child = self.nodes[id.index()].first_child;
                        while child.is_valid() {
                            stack.push((child, false));
                            child = self.nodes[child.index()].next_sibling;
                        }
                    } else {
                        // 被排除目录下的子节点也顺手清零 filtered_size，防止旧缓存残留
                        let mut clear_stack = vec![self.nodes[id.index()].first_child];
                        while let Some(mut c) = clear_stack.pop() {
                            while c.is_valid() {
                                let n = &mut self.nodes[c.index()];
                                n.filtered_size = 0;
                                n.flags &= !FLAG_FILTER_MATCH;
                                if n.kind == NodeKind::Dir && n.first_child.is_valid() {
                                    clear_stack.push(n.first_child);
                                }
                                c = n.next_sibling;
                            }
                        }
                    }
                }
                NodeKind::File | NodeKind::Symlink | NodeKind::Other => {
                    let name_start = self.nodes[id.index()].name_offset as usize;
                    let name_end = name_start + self.nodes[id.index()].name_len as usize;
                    let name =
                        std::str::from_utf8(&self.name_slab[name_start..name_end]).unwrap_or("");
                    let raw =
                        self.nodes[id.index()].raw_display_size(size_mode, include_cloud_overlay);
                    let mtime = self.nodes[id.index()].mtime_secs;
                    let cat = self.nodes[id.index()].category;
                    let is_cloud = self.nodes[id.index()].is_cloud_only();
                    let match_name = display_node_name(name, is_cloud);

                    let matched = !parent_excluded
                        && filter.matches_file(match_name, raw, mtime, cat, is_cloud);
                    let n = &mut self.nodes[id.index()];
                    if matched {
                        n.flags |= FLAG_FILTER_MATCH;
                        n.filtered_size = raw;
                    } else {
                        n.flags &= !FLAG_FILTER_MATCH;
                        n.filtered_size = 0;
                    }
                }
            }
        }

        // 第二段：逆序把子节点 filtered_size 累回目录节点
        for id in post_order.into_iter().rev() {
            let mut sum = 0u64;
            let mut child = self.nodes[id.index()].first_child;
            while child.is_valid() {
                sum = sum.saturating_add(self.nodes[child.index()].filtered_size);
                child = self.nodes[child.index()].next_sibling;
            }
            let n = &mut self.nodes[id.index()];
            n.filtered_size = sum;
            if sum > 0 {
                n.flags |= FLAG_FILTER_MATCH;
            }
        }

        self.generation = self.generation.wrapping_add(1);
    }

    /// 统计当前作用域内体积排名前 `limit` 的最大文件或目录（基于定长最小堆，低内存零全排序）。
    pub fn top_largest(
        &self,
        scope: NodeId,
        size_mode: SizeMode,
        filter_active: bool,
        include_cloud_overlay: bool,
        only_files: bool,
        limit: usize,
    ) -> Vec<(NodeId, u64)> {
        if limit == 0 || !self.is_alive(scope) {
            return Vec::new();
        }

        let mut heap: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::with_capacity(limit + 1);
        let mut stack: Vec<NodeId> = Vec::with_capacity(256);

        let mut c = self.nodes[scope.index()].first_child;
        while c.is_valid() {
            stack.push(c);
            c = self.nodes[c.index()].next_sibling;
        }

        while let Some(id) = stack.pop() {
            let Some(node) = self.get(id) else {
                continue;
            };
            let size = node.effective_size(size_mode, filter_active, include_cloud_overlay);
            if size == 0 {
                continue;
            }

            let is_dir = node.kind == NodeKind::Dir;
            if is_dir {
                // 如果整棵子树总体积都比堆顶门槛还小，直接剪枝不用再往下钻！
                if heap.len() == limit && heap.peek().is_some_and(|top| size <= top.0.0) {
                    continue;
                }
                let mut child = node.first_child;
                while child.is_valid() {
                    stack.push(child);
                    child = self.nodes[child.index()].next_sibling;
                }
            }

            let eligible = if only_files { !is_dir } else { is_dir };
            if eligible {
                if heap.len() < limit {
                    heap.push(Reverse((size, id.0)));
                } else if let Some(&Reverse((min_sz, _))) = heap.peek()
                    && size > min_sz
                {
                    heap.pop();
                    heap.push(Reverse((size, id.0)));
                }
            }
        }

        let mut res: Vec<(NodeId, u64)> = heap
            .into_iter()
            .map(|Reverse((sz, raw_id))| (NodeId(raw_id), sz))
            .collect();
        res.sort_by_key(|item| Reverse(item.1));
        res
    }

    /// 查询节点当前是否处于脉冲闪烁期，返回强度 `(0.0..=1.0, FlashKind)`。
    pub fn flash_intensity(
        &self,
        id: NodeId,
        now: Instant,
        duration: Duration,
    ) -> Option<(f32, FlashKind)> {
        let state = self.flashes.get(&id)?;
        let elapsed = now.saturating_duration_since(state.started_at);
        if elapsed >= duration {
            return None;
        }
        let ratio = 1.0 - (elapsed.as_secs_f32() / duration.as_secs_f32());
        Some((ratio.clamp(0.0, 1.0), state.kind))
    }

    /// 清理已经褪色的脉冲状态，返回是否仍有正在播放的动画（决定 UI 是否继续高帧率重绘）。
    pub fn prune_flashes(&mut self, now: Instant, duration: Duration) -> bool {
        self.flashes
            .retain(|_, st| now.saturating_duration_since(st.started_at) < duration);
        !self.flashes.is_empty()
    }

    /// 估算当前内存树本体占用的内存字节数，供状态栏透明展示底层的低内存优势。
    pub fn estimated_memory_bytes(&self) -> usize {
        self.nodes.capacity() * std::mem::size_of::<Node>()
            + self.name_slab.capacity()
            + self.free_list.capacity() * std::mem::size_of::<NodeId>()
    }

    // ========================================================================
    // 内部私有辅助方法
    // ========================================================================

    #[inline]
    fn is_alive(&self, id: NodeId) -> bool {
        id.is_valid() && self.nodes.get(id.index()).is_some_and(|n| n.is_alive())
    }

    #[allow(clippy::too_many_arguments)]
    fn alloc_node(
        &mut self,
        name: &str,
        kind: NodeKind,
        allocated_size: u64,
        logical_size: u64,
        cloud_size: u64,
        mtime_secs: i64,
        is_hardlink_dup: bool,
        is_cloud_only: bool,
        is_hidden: bool,
        parent: NodeId,
    ) -> NodeId {
        let name_bytes = name.as_bytes();
        let clipped_len = name_bytes.len().min(u16::MAX as usize);
        let name_offset = self.name_slab.len() as u32;
        self.name_slab.extend_from_slice(&name_bytes[..clipped_len]);

        let category = if kind == NodeKind::Dir {
            FileCategory::Directory
        } else {
            FileCategory::from_filename(display_node_name(name, is_cloud_only))
        };

        let mut flags = FLAG_ALIVE;
        if is_hardlink_dup {
            flags |= FLAG_HARDLINK_DUP;
        }
        if is_hidden {
            flags |= FLAG_HIDDEN;
        }
        if is_cloud_only {
            flags |= FLAG_CLOUD_ONLY;
        }

        let file_count = if kind == NodeKind::Dir { 0 } else { 1 };

        let node = Node {
            allocated_size,
            logical_size,
            cloud_size,
            filtered_size: 0,
            mtime_secs,
            name_offset,
            parent,
            first_child: NodeId::NONE,
            next_sibling: NodeId::NONE,
            prev_sibling: NodeId::NONE,
            file_count,
            dir_count: 0,
            name_len: clipped_len as u16,
            kind,
            category,
            flags,
        };

        self.alive_nodes += 1;
        if let Some(slot) = self.free_list.pop() {
            self.nodes[slot.index()] = node;
            slot
        } else {
            let id = NodeId(self.nodes.len() as u32);
            self.nodes.push(node);
            id
        }
    }

    /// 头插法将子节点挂入父目录的侵入式双向链表（O(1)）。
    #[inline]
    fn link_child(&mut self, parent: NodeId, child: NodeId) {
        let old_first = self.nodes[parent.index()].first_child;
        self.nodes[child.index()].parent = parent;
        self.nodes[child.index()].prev_sibling = NodeId::NONE;
        self.nodes[child.index()].next_sibling = old_first;
        if old_first.is_valid() {
            self.nodes[old_first.index()].prev_sibling = child;
        }
        self.nodes[parent.index()].first_child = child;
    }

    /// 将节点从父目录双向链表摘除（O(1)）。
    #[inline]
    fn unlink_from_parent(&mut self, id: NodeId) {
        let parent = self.nodes[id.index()].parent;
        let prev = self.nodes[id.index()].prev_sibling;
        let next = self.nodes[id.index()].next_sibling;

        if prev.is_valid() {
            self.nodes[prev.index()].next_sibling = next;
        } else if parent.is_valid() {
            self.nodes[parent.index()].first_child = next;
        }
        if next.is_valid() {
            self.nodes[next.index()].prev_sibling = prev;
        }

        self.nodes[id.index()].parent = NodeId::NONE;
        self.nodes[id.index()].prev_sibling = NodeId::NONE;
        self.nodes[id.index()].next_sibling = NodeId::NONE;
    }

    /// 沿父指针链向上逐层累加坡度变化量（字节与文件/目录计数）。
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn propagate_deltas(
        &mut self,
        start_dir: NodeId,
        d_alloc: i64,
        d_logical: i64,
        d_cloud: i64,
        d_filtered: i64,
        d_files: i64,
        d_dirs: i64,
    ) {
        let mut cur = start_dir;
        while cur.is_valid() {
            let node = &mut self.nodes[cur.index()];
            node.allocated_size = apply_signed_u64(node.allocated_size, d_alloc);
            node.logical_size = apply_signed_u64(node.logical_size, d_logical);
            node.cloud_size = apply_signed_u64(node.cloud_size, d_cloud);
            node.filtered_size = apply_signed_u64(node.filtered_size, d_filtered);
            node.file_count = apply_signed_u32(node.file_count, d_files);
            node.dir_count = apply_signed_u32(node.dir_count, d_dirs);
            cur = node.parent;
        }
    }

    /// 删除指定节点及其所有后代，并将差值从父链扣除、把槽位全部归还 `free_list`。
    fn remove_node_internal(&mut self, target_id: NodeId) {
        if !self.is_alive(target_id) || target_id == self.root() {
            return;
        }

        let parent = self.nodes[target_id.index()].parent;
        let d_alloc = -(self.nodes[target_id.index()].allocated_size as i64);
        let d_logical = -(self.nodes[target_id.index()].logical_size as i64);
        let d_cloud = -(self.nodes[target_id.index()].cloud_size as i64);
        let d_filtered = -(self.nodes[target_id.index()].filtered_size as i64);
        let d_files = -(self.nodes[target_id.index()].file_count as i64);
        let is_dir = self.nodes[target_id.index()].kind == NodeKind::Dir;
        let d_dirs = -(self.nodes[target_id.index()].dir_count as i64 + i64::from(is_dir));

        self.unlink_from_parent(target_id);
        self.propagate_deltas(
            parent, d_alloc, d_logical, d_cloud, d_filtered, d_files, d_dirs,
        );

        // 迭代回收整棵被删子树的所有 Arena 槽位
        let mut stack = vec![target_id];
        while let Some(id) = stack.pop() {
            if !self.is_alive(id) {
                continue;
            }
            let mut child = self.nodes[id.index()].first_child;
            while child.is_valid() {
                let next = self.nodes[child.index()].next_sibling;
                stack.push(child);
                child = next;
            }
            let n = &mut self.nodes[id.index()];
            n.flags = 0;
            n.first_child = NodeId::NONE;
            n.next_sibling = NodeId::NONE;
            n.prev_sibling = NodeId::NONE;
            n.parent = NodeId::NONE;
            self.alive_nodes = self.alive_nodes.saturating_sub(1);
            self.free_list.push(id);
            self.flashes.remove(&id);
        }
    }

    /// 在某目录下按名称查找直接子节点。
    fn find_child_by_name(&self, parent: NodeId, target_name: &str) -> Option<NodeId> {
        let mut cur = self.get(parent)?.first_child;
        while cur.is_valid() {
            if self.name(cur) == target_name {
                return Some(cur);
            }
            cur = self.nodes[cur.index()].next_sibling;
        }
        None
    }

    /// 确保一系列相对路径目录段在树中均已存在，缺失的按目录节点现场补齐。
    fn ensure_dir_chain(&mut self, segments: &[String], mtime_secs: i64) -> NodeId {
        let mut cur = self.root();
        for seg in segments {
            if let Some(existing) = self.find_child_by_name(cur, seg) {
                if self.nodes[existing.index()].kind == NodeKind::Dir {
                    cur = existing;
                    continue;
                }
                // 极少见场景：同名普通文件被删除后换成了同名目录
                self.remove_node_internal(existing);
            }
            let dir_id = self.alloc_node(
                seg,
                NodeKind::Dir,
                0,
                0,
                0,
                mtime_secs,
                false,
                false,
                seg.starts_with('.'),
                cur,
            );
            self.link_child(cur, dir_id);
            self.propagate_deltas(cur, 0, 0, 0, 0, 0, 1);
            cur = dir_id;
        }
        cur
    }

    /// 将 `scan_subtree_snapshot` 抓到的子树迭代写入指定目录节点并聚合传播统计。
    fn insert_snapshot_children(
        &mut self,
        root_dir: NodeId,
        snapshots: Vec<SubtreeSnapshot>,
        active_filter: Option<&FilterQuery>,
        size_mode: SizeMode,
        include_cloud_overlay: bool,
    ) {
        let mut queue: VecDeque<(NodeId, Vec<SubtreeSnapshot>)> = VecDeque::new();
        queue.push_back((root_dir, snapshots));

        while let Some((dir_node, children)) = queue.pop_front() {
            let parent_excluded = active_filter
                .map(|f| self.is_ancestor_excluded(dir_node, f))
                .unwrap_or(false);

            let mut sum_alloc: i64 = 0;
            let mut sum_logical: i64 = 0;
            let mut sum_cloud: i64 = 0;
            let mut sum_filtered: i64 = 0;
            let mut sum_files: i64 = 0;
            let mut sum_dirs: i64 = 0;

            for item in children {
                let (node_alloc, node_logical, node_cloud) = if item.is_cloud_only {
                    (0, 0, item.logical_size)
                } else {
                    (item.allocated_size, item.logical_size, 0)
                };

                let child_id = self.alloc_node(
                    &item.name,
                    item.kind,
                    node_alloc,
                    node_logical,
                    node_cloud,
                    item.mtime_secs,
                    false,
                    item.is_cloud_only,
                    item.is_hidden,
                    dir_node,
                );
                self.link_child(dir_node, child_id);

                if item.kind == NodeKind::Dir {
                    sum_dirs += 1;
                    if !item.children.is_empty() {
                        queue.push_back((child_id, item.children));
                    }
                } else {
                    sum_files += 1;
                    sum_alloc += node_alloc as i64;
                    sum_logical += node_logical as i64;
                    sum_cloud += node_cloud as i64;

                    if let Some(f) = active_filter
                        && !parent_excluded
                    {
                        let node = &mut self.nodes[child_id.index()];
                        let raw = node.raw_display_size(size_mode, include_cloud_overlay);
                        let match_name = display_node_name(&item.name, item.is_cloud_only);
                        if f.matches_file(
                            match_name,
                            raw,
                            item.mtime_secs,
                            node.category,
                            item.is_cloud_only,
                        ) {
                            node.flags |= FLAG_FILTER_MATCH;
                            node.filtered_size = raw;
                            sum_filtered += raw as i64;
                        }
                    }
                }
            }

            self.propagate_deltas(
                dir_node,
                sum_alloc,
                sum_logical,
                sum_cloud,
                sum_filtered,
                sum_files,
                sum_dirs,
            );
        }
    }

    /// 检查给定节点或其任意祖先目录是否被过滤器排除。
    fn is_ancestor_excluded(&self, mut id: NodeId, filter: &FilterQuery) -> bool {
        while id.is_valid() && id != self.root() {
            if filter.is_dir_excluded(self.name(id)) {
                return true;
            }
            id = self.nodes[id.index()].parent;
        }
        false
    }

    /// 沿祖先链点亮脉冲高亮（即使当前界面缩放视角在父目录层级，也能看到子目录在闪烁！）。
    fn mark_flash_chain(&mut self, mut id: NodeId, kind: FlashKind, now: Instant) {
        let mut hops = 0;
        while id.is_valid() && hops < 64 {
            self.flashes.insert(
                id,
                FlashState {
                    started_at: now,
                    kind,
                },
            );
            if id == self.root() {
                break;
            }
            id = self.nodes[id.index()].parent;
            hops += 1;
        }
    }

    /// 将实时变动记录压入有界活动流。
    fn push_activity(&mut self, act: TreeActivity) {
        const MAX_ACTIVITIES: usize = 200;
        if self.activities.len() >= MAX_ACTIVITIES {
            self.activities.pop_back();
        }
        self.activities.push_front(act);
    }
}

/// 侵入式子节点迭代器。
pub struct ChildIter<'a> {
    tree: &'a DiskTree,
    next: NodeId,
}

impl<'a> Iterator for ChildIter<'a> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let cur = self.next;
        if !cur.is_valid() {
            return None;
        }
        let node = self.tree.nodes.get(cur.index())?;
        self.next = node.next_sibling;
        if node.is_alive() {
            Some(cur)
        } else {
            self.next()
        }
    }
}

#[inline]
fn apply_signed_u64(base: u64, delta: i64) -> u64 {
    if delta >= 0 {
        base.saturating_add(delta as u64)
    } else {
        base.saturating_sub(delta.unsigned_abs())
    }
}

#[inline]
fn apply_signed_u32(base: u32, delta: i64) -> u32 {
    if delta >= 0 {
        base.saturating_add(delta as u32)
    } else {
        base.saturating_sub(delta.unsigned_abs() as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_out_of_order_batch_and_live_mutation() {
        let mut tree = DiskTree::new(PathBuf::from("/tmp/demo"));

        // 模拟子目录 (scan_id=1) 比根目录 (scan_id=0) 更早到达
        tree.ingest_scan_batch(
            1,
            vec![ScannedEntry {
                name: "big.bin".to_string(),
                kind: NodeKind::File,
                child_scan_id: 0,
                allocated_size: 4096,
                logical_size: 3000,
                mtime_secs: 1000,
                file_id: 2,
                dev_id: 1,
                is_hardlink_dup: false,
                is_cloud_only: false,
                is_hidden: false,
            }],
            None,
            SizeMode::Allocated,
            true,
        );

        tree.ingest_scan_batch(
            ROOT_SCAN_ID,
            vec![ScannedEntry {
                name: "sub".to_string(),
                kind: NodeKind::Dir,
                child_scan_id: 1,
                allocated_size: 0,
                logical_size: 0,
                mtime_secs: 1000,
                file_id: 1,
                dev_id: 1,
                is_hardlink_dup: false,
                is_cloud_only: false,
                is_hidden: false,
            }],
            None,
            SizeMode::Allocated,
            true,
        );

        let root = tree.get(tree.root()).unwrap();
        assert_eq!(root.allocated_size, 4096);
        assert_eq!(root.logical_size, 3000);
        assert_eq!(root.file_count, 1);
        assert_eq!(root.dir_count, 1);

        // 测试实时 FSEvents 删除
        let now = Instant::now();
        assert!(tree.remove_by_path(Path::new("/tmp/demo/sub/big.bin"), now));
        let root_after = tree.get(tree.root()).unwrap();
        assert_eq!(root_after.allocated_size, 0);
        assert_eq!(root_after.file_count, 0);
    }
}
