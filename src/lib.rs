/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:48 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! `WhoAteMySSD` (`who-ate-my-ssd`) 核心库模块导出。
//!
//! 暴露底层 macOS `getattrlistbulk` 多线程扫描引擎、Arena 扁平内存树、SpaceSniffer 过滤引擎、
//! 原生 `FSEvents` 实时监听引擎、Squarified Treemap 布局引擎与 GUI 界面，供可执行入口与自动化测试复用。

pub mod actions;
pub mod filter;
pub mod model;
pub mod scanner;
pub mod tree;
pub mod treemap;
pub mod ui;
pub mod volumes;
pub mod watcher;
