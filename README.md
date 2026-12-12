# WhoAteMySSD

**A blazing-fast, multithreaded, real-time macOS disk space analyzer — a native macOS tribute to the interaction and treemap view of the classic SpaceSniffer.**

[![Platform](https://img.shields.io/badge/platform-macOS%20(Apple%20Silicon%20%7C%20Intel)-black?logo=apple)](https://github.com/Astroline-kamu/WhoAteMySSD)
[![Rust](https://img.shields.io/badge/built%20with-Rust%20%2B%20Metal-orange?logo=rust)](https://www.rust-lang.org/)
[![CI](https://github.com/Astroline-kamu/WhoAteMySSD/actions/workflows/ci.yml/badge.svg)](https://github.com/Astroline-kamu/WhoAteMySSD/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

English | [简体中文](README_CN.md)

---

Every macOS user eventually stares at the *"Your disk is almost full"* alert wondering what silently swallowed 200 GB of their SSD. **WhoAteMySSD** brings the iconic **SpaceSniffer** experience natively to macOS — built from the ground up on Darwin's `getattrlistbulk(2)`, `FSEvents`, a compact flat-arena tree, and Apple Metal GPU rendering.

Watch blocks grow and subdivide **while the scan is running**, then leave the window open and watch files pulse in real time as apps write, grow, or delete data on disk.

## Highlights

- **Darwin `getattrlistbulk(2)` Native Scanner**: Pulls hundreds of directory entries plus APFS physical allocation size, logical size, resource forks, inode, hardlink count, `DIR_MNTSTATUS_MNTPOINT`, and `SF_FIRMLINK` in a **single kernel syscall** into a thread-local 64 KiB buffer — eliminating per-file `lstat` overhead.
- **Lock-Free Work-Stealing Multithreading**: Per-worker Chase-Lev deques (`crossbeam-deque`) with atomic `scan_id` dispatch. Worker threads never acquire tree locks; directory batches stream asynchronously to the UI so the treemap grows live from millisecond 1.
- **APFS-Aware Accounting**:
  - Accurately separates **Allocated** (actual physical disk blocks, reflecting APFS compression & sparse files) from **Logical** byte size.
  - Traverses APFS **Firmlinks** (`/Users`, `/Applications`, `/Library`) when scanning `/` while cleanly skipping `/System/Volumes/Data`, `/Volumes/*`, `devfs`, and `autofs` triggers — zero double-counting.
  - **Cloud-File Dashed Footprint (`SF_DATALESS` & `.icloud`)**: Metadata-only `getattrlistbulk(2)` + local `.icloud` plist parsing (`NSURLFileSizeKey`) reads exact cloud sizes with **zero downloads** across iCloud Drive, OneDrive, Dropbox, and Google Drive. Un-downloaded cloud files never inflate local SSD totals and render right inside the main treemap as **translucent sky-blue dashed blocks** (toggleable via `☁ 虚线云端`, or inspect exclusively via **☁ Cloud Only** / `@cloud`).
  - 64-shard hardlink deduplication touched **only** when `link_count > 1`.
- **Ultra-Compact Flat Arena Memory Tree**: ~64 bytes/node + contiguous UTF-8 string slab + intrusive child/sibling linked lists + `FreeList` slot recycling. Zero per-file heap fragmentation.
- **Real-Time macOS `FSEvents` Watcher**: Monitors an entire directory tree or APFS volume with **O(1) file descriptors** on a dedicated GCD serial queue. Performs background `getattrlist(2)` stat-reconciliation and triggers glowing pulse animations (green = grow/create, amber = shrink, red = remove) plus a live activity feed.
- **SpaceSniffer Interactive Treemap (Apple Metal / `wgpu`)**:
  - Bruls–Huizing–van Wijk Squarified nested folder framing with adjustable **Detail Level** (`-` / `+`).
  - Automatic sub-pixel small-file folding (*"remaining N items"*) so even a folder with 100,000 tiny files lays out in `< 1 ms`.
  - Three color modes (**Classic Hierarchy**, **File Category**, **Modification Age Heatmap**) and two themes (**Dark**, **Classic Light**).
  - Native macOS context menu: **Reveal in Finder**, **Open**, **Open in Terminal**, **Copy Path**, **Rescan Subtree**, and safe **Move to Trash** (`NSFileManager`).

## Real-World Benchmark

Measured on an Apple Silicon MacBook Air (APFS NVMe SSD, `--release --bench` on a 10.3 GB multi-repo engineering workspace):

| Metric | Result |
| --- | --- |
| Total items scanned | **146,723 files** + **15,907 dirs** (162,631 nodes) |
| Total elapsed time (scan + Arena build) | **0.421 s** |
| Scan throughput | **~348,800 files/sec** · **~37,800 dirs/sec** |
| Arena memory footprint | **22.0 MB** |
| Binary size (GUI + CLI combined) | **~11 MB** |

Run it on your own disk:

```bash
who-ate-my-ssd --bench ~
```

## Architecture

```text
  Work-Stealing Workers (4~12 threads)           macOS CoreServices FSEvents
  ┌──────────────────────────────────┐          ┌────────────────────────────┐
  │ thread-local 64 KiB buffer       │          │ Single kernel event stream │
  │ getattrlistbulk(2) + sharded     │          │ Dedicated GCD serial queue │
  │ hardlink/mount/firmlink guards   │          │ Background stat-reconcile  │
  └───────────────┬──────────────────┘          └─────────────┬──────────────┘
                  │ lock-free bounded channel                 │ live updates + repaint wake
                  ▼                                           ▼
         ┌─────────────────────────────────────────────────────────────┐
         │      Single-Writer Flat Arena DiskTree (~64 B / node)       │
         │   Contiguous Name Slab · Intrusive Lists · Flash Pulses     │
         └─────────────────────────────┬───────────────────────────────┘
                                       │ dirty-checked generation
                                       ▼
         ┌─────────────────────────────────────────────────────────────┐
         │    Squarified Nested Treemap Cache -> egui / wgpu (Metal)   │
         └─────────────────────────────────────────────────────────────┘
```

## SpaceSniffer Filter Syntax

Type directly into the top filter bar (space = `AND`, `;` or `|` = `OR`):

| Expression | Meaning |
| --- | --- |
| `*.dmg;*.iso` | Match `.dmg` or `.iso` files |
| `>100mb` / `<50kb` | Files larger than 100 MB / smaller than 50 KB (`b`, `kb`, `mb`, `gb`, `tb`) |
| `<24h` / `>30d` / `>1y` | Modified within 24 hours / older than 30 days / older than 1 year (`min`, `h`, `d`, `w`, `mon`, `y`) |
| `-node_modules -.git` | Exclude matching files or prune entire subtrees (`-` or `!`) |
| `@media` `@disk` `@archive` `@cloud` | Category & cloud shortcuts (`@image`, `@code`, `@doc`, `@bin`, `@other`, `-@cloud`) |
| `*.mp4;*.mov >200mb <30d -cache` | Combine freely in real time |

## Quick Start

### Download Prebuilt macOS App (`.dmg`)

Grab the latest Apple Silicon (`aarch64`) or Intel (`x86_64`) installer from [GitHub Releases](https://github.com/Astroline-kamu/WhoAteMySSD/releases), drag `WhoAteMySSD.app` into `/Applications`, and run once if macOS Gatekeeper warns about an ad-hoc signed open-source binary:

```bash
xattr -cr /Applications/WhoAteMySSD.app
```

### Build from Source

Requires macOS 13+ and Rust 1.95+ (with Xcode Command Line Tools):

```bash
git clone https://github.com/Astroline-kamu/WhoAteMySSD.git
cd WhoAteMySSD
cargo build --release

# Launch GUI (defaults to ~)
./target/release/who-ate-my-ssd

# Launch GUI targeting a specific folder or /
./target/release/who-ate-my-ssd /

# Headless throughput benchmark
./target/release/who-ate-my-ssd --bench ~/Downloads
```

### Package as Native macOS `.app` & `.dmg`

```bash
./scripts/bundle-macos.sh          # creates dist/WhoAteMySSD.app
./scripts/bundle-macos.sh --dmg    # also creates dist/WhoAteMySSD-macos-<arch>.dmg
```

> **Tip — Full Disk Access on macOS:**
> When scanning `/` or protected folders under `~/Library`, macOS TCC will block unauthorized reads (`EPERM`). WhoAteMySSD detects skipped directories and displays a one-click banner opening **System Settings → Privacy & Security → Full Disk Access**, where you can grant access to `WhoAteMySSD.app` (or your Terminal app).

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| Double-click folder | Zoom in / drill down |
| `Backspace` / `Cmd+↑` / `Alt+↑` | Zoom out to parent directory |
| Right-click any tile | Native macOS menu (Reveal in Finder, Terminal, Rescan, Move to Trash) |
| `+` / `-` | Increase / decrease nested detail level |
| `Cmd+F` | Focus SpaceSniffer filter bar |
| `Esc` | Clear active filter or selection |
| `Cmd+R` / `F5` | Rescan current root |
| `Space` | Pause / resume active scan |

## Tribute & Acknowledgements

This project's visual design and interactive workflow are a heartfelt tribute to **[SpaceSniffer](https://www.uderzo.it/main_products/space_sniffer/)** by **Uderzo Software** — a timeless Windows classic that proved disk analysis doesn't have to be a static pie chart or an endless waiting bar. Its nested folder treemap, live-growing scan feedback, detail-level zoom, real-time change pulsing, and expressive filter bar directly inspired WhoAteMySSD's native macOS reimagining.

## License

MIT License © 2026 [Niyredra](https://niyredra.com). See [LICENSE](LICENSE) for details.
