# WhoAteMySSD（谁吃了我的 SSD）

**一款面向 macOS 的底层、多线程、实时磁盘空间分析工具——向经典 SpaceSniffer 的交互与视图致敬。**

[![Platform](https://img.shields.io/badge/platform-macOS%20(Apple%20Silicon%20%7C%20Intel)-black?logo=apple)](https://github.com/Astroline-kamu/WhoAteMySSD)
[![Rust](https://img.shields.io/badge/built%20with-Rust%20%2B%20Metal-orange?logo=rust)](https://www.rust-lang.org/)
[![CI](https://github.com/Astroline-kamu/WhoAteMySSD/actions/workflows/ci.yml/badge.svg)](https://github.com/Astroline-kamu/WhoAteMySSD/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

[English](README.md) | 简体中文

---

每个用 Mac 的人迟早都会盯着弹窗里的「磁盘几乎已满」发呆，纳闷到底是谁偷偷吃掉了几百 GB 空间。**WhoAteMySSD** 把 Windows 时代让人上瘾的 **SpaceSniffer** 原生带到 macOS —— 底层直接调 Darwin `getattrlistbulk(2)` 与 `FSEvents`，搭配紧凑型扁平 Arena 内存树与 Apple Metal 硬件渲染。

不用等全盘扫完，从第 1 毫秒就能看着方块**边扫边长**；扫完之后把窗口开着，磁盘上哪个程序在偷偷写日志、下缓存、删文件，对应方块会直接闪烁脉冲、实时伸缩。

## 核心特性

- **Darwin `getattrlistbulk(2)` 底层批量扫描**：单次系统调用就把一整批目录项连同 APFS 物理块分配大小、逻辑长度、资源分叉、inode、硬链接计数、`DIR_MNTSTATUS_MNTPOINT` 和 `SF_FIRMLINK` 打包读进线程局部 64 KiB 复用缓冲，彻底告别传统 `readdir + lstat` 逐文件查询。
- **无锁工作窃取多线程**：每个工作线程持独占 Chase-Lev 本地双端队列（`crossbeam-deque`），通过原子 `scan_id` 零树锁派发子目录，按目录合批异步流式推入内存树，一边高速扫盘一边保持 UI 丝滑帧率。
- **严谨的 APFS 空间口径**：
  - 支持一键切换 **物理占用**（真实 APFS 块消耗，准确反映透明压缩与稀疏文件）与 **逻辑大小**。
  - 扫描 `/` 时自动穿透 `/Users`、`/Applications` 等 APFS **Firmlink**，同时跳过 `/System/Volumes/Data`、`/Volumes/*`、`devfs` 和 `autofs` 触发点，杜绝双倍计费。
  - **云文件零下载 + 虚线占位可视化（`SF_DATALESS` / `.icloud`）**：现代 FileProvider 云文件直接从 `ATTR_FILE_DATALENGTH` 读取云端真实大小，旧版 `.xxx.icloud` 存根通过 `CoreFoundation` 本地解析 `NSURLFileSizeKey`，全程**绝不触发任何云端下载**；未下载云文件不计入本地 SSD 占用，并在主视图中默认以**半透明天青色虚线框**按比例同屏呈现（支持顶部 `☁ 虚线云端` 一键开关，也可切到「☁ 云端未下载」口径或 `@cloud` 单独筛查）。
  - 64 分片硬链接去重表仅在 `link_count > 1` 时进入，99.9% 普通文件零锁直通。
- **高密度扁平 Arena 内存树**：单节点约 64 字节 + 连续 UTF-8 字符串池 + 侵入式子/兄弟双向链表 + FreeList 槽位回收，零碎片、极低内存占用。
- **原生 macOS `FSEvents` 实时监控**：以 $O(1)$ 文件描述符监控整棵目录树或整块 APFS 卷，运行在独立串行 GCD 队列；后台自动执行 `getattrlist(2)` 状态对账并唤醒重绘，新建/增大（青绿）、缩小（琥珀）、删除（绯红）即时脉冲闪烁，并在右侧实时活动流列出明细。
- **SpaceSniffer 嵌套视图（Apple Metal / `wgpu`）**：
  - Bruls–Huizing–van Wijk Squarified 嵌套文件夹套框，支持动态调节 **细节深度**（`-` / `+`）。
  - 海量小文件自动按像素门槛折叠为「其余 N 项」聚合块，单目录十万个小文件照样 `< 1 ms` 完成排版。
  - 提供 **经典层级 / 文件类型 / 修改热度** 三套着色方案，以及 **暗夜 / 经典浅色** 双主题。
  - 原生 macOS 右键集成：**在访达中显示**、**默认应用打开**、**终端打开所在目录**、**拷贝完整路径**、**后台重扫子目录**、**安全移入废纸篓**（`NSFileManager`）。

## 实测性能参考

在 Apple Silicon MacBook Air（APFS NVMe SSD）上对一个含多仓库构建产物的 10.3 GB 工程目录执行 `--release --bench` 的实测数据：

| 指标 | 实测结果 |
| --- | --- |
| 扫描条目总数 | **146,723 文件** + **15,907 目录**（162,631 节点） |
| 扫描 + Arena 建树总耗时 | **0.421 s** |
| 吞吐速率 | **~348,800 文件/秒** · **~37,800 目录/秒** |
| Arena 内存树占用 | **22.0 MB** |
| 单文件发布二进制体积 | **~11 MB** |

也可以直接在你自己的机器上跑基准测试：

```bash
who-ate-my-ssd --bench ~
```

## SpaceSniffer 实时过滤语法

在顶部过滤框中直接输入即可即时重算全树占用（空格表「且」，`;` 或 `|` 表「或」）：

| 表达式 | 含义 |
| --- | --- |
| `*.dmg;*.iso` | 匹配 `.dmg` 或 `.iso` 文件 |
| `>100mb` / `<50kb` | 大于 100 MB / 小于 50 KB（支持 `b`、`kb`、`mb`、`gb`、`tb`） |
| `<24h` / `>30d` / `>1y` | 24 小时内修改 / 超过 30 天未动 / 超过 1 年（支持 `min`、`h`、`d`、`w`、`mon`、`y`） |
| `-node_modules -.git` | 排除文件或整棵子目录（`-` 或 `!` 均可） |
| `@media` `@disk` `@archive` `@cloud` | 分类与云文件快捷词（`@image`、`@code`、`@doc`、`@bin`、`@other`、`-@cloud`） |
| `*.mp4;*.mov >200mb <30d -cache` | 任意组合实时联动 |

## 快速开始

### 直接下载预编译安装包（`.dmg`）

前往 [GitHub Releases](https://github.com/Astroline-kamu/WhoAteMySSD/releases) 下载对应芯片架构（Apple Silicon `aarch64` 或 Intel `x86_64`）的 `.dmg`，将 `WhoAteMySSD.app` 拖入「应用程序」文件夹。由于本项目采用开源 ad-hoc 签名未做付费 Apple 公证，如首次打开被 Gatekeeper 拦截，在终端执行一次清除隔离属性即可：

```bash
xattr -cr /Applications/WhoAteMySSD.app
```

### 从源码构建

需要 macOS 13+、Xcode Command Line Tools 与 Rust 1.95+：

```bash
git clone https://github.com/Astroline-kamu/WhoAteMySSD.git
cd WhoAteMySSD
cargo build --release

# 启动图形界面（默认扫描 ~）
./target/release/who-ate-my-ssd

# 直接指定目录或根目录 /
./target/release/who-ate-my-ssd /

# 无头吞吐压测模式
./target/release/who-ate-my-ssd --bench ~/Downloads
```

### 打包为 macOS 原生 `.app` 与 `.dmg`

```bash
./scripts/bundle-macos.sh          # 生成 dist/WhoAteMySSD.app
./scripts/bundle-macos.sh --dmg    # 额外封装 dist/WhoAteMySSD-macos-<arch>.dmg
```

> **关于 macOS「完全磁盘访问权限」**：
> 扫描根目录 `/` 或 `~/Library` 下的受保护目录时，系统 TCC 隐私机制会拦截未授权读取（`EPERM`）。程序检测到权限跳过后会在顶部温和弹出提示条，点击即可直达 **系统设置 → 隐私与安全性 → 完全磁盘访问权限**，勾选 `WhoAteMySSD.app`（或你使用的终端应用）后重新扫描即可覆盖全盘。

## 常用快捷键

| 快捷键 | 功能 |
| --- | --- |
| 双击目录 | 缩放下钻进入该目录 |
| `Backspace` / `Cmd+↑` / `Alt+↑` | 返回上一级目录 |
| 右键任意方块 | 访达定位、默认打开、终端打开、拷贝路径、重扫子树、移入废纸篓 |
| `+` / `-` | 提高 / 降低嵌套细节深度 |
| `Cmd+F` | 聚焦实时过滤框 |
| `Esc` | 清空当前过滤条件或取消选中 |
| `Cmd+R` / `F5` | 重新扫描当前根目录 |
| `Space` | 暂停 / 继续当前扫描 |

## 致敬与鸣谢

本项目的交互体验与视图设计谨向 Uderzo Software 的经典工具 **[SpaceSniffer](https://www.uderzo.it/main_products/space_sniffer/)** 致敬。SpaceSniffer 在 Windows 上开创的嵌套式矩形树图、边扫边长的实时反馈、细节层级缩放、磁盘变动脉冲提示与组合过滤栏，至今依然是磁盘分析软件里极具生命力的标杆设计——WhoAteMySSD 希望把这份直观与爽感以原生方式延续到 macOS 与 APFS 之上。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源 © 2026 [Niyredra](https://niyredra.com)。
