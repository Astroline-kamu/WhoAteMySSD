/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:11 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! macOS Darwin `getattrlistbulk(2)` 与 `getattrlist(2)` 底层原生封装。
//!
//! 传统 `readdir + lstat` 遍历一个含 500 个文件的目录需要 501 次系统调用；
//! 而 `getattrlistbulk(2)` 一次内核调用就能把一整批目录项连同 APFS 物理块占用、
//! 逻辑长度、资源分叉、inode、硬链接计数、挂载点标志和 firmlink 标志打包塞进
//! 线程局部的 64 KiB 复用缓冲区，把 VFS 锁争用和内核态切换压缩到极致。

use std::ffi::{CString, OsStr, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use crate::model::NodeKind;

// ============================================================================
// CoreFoundation 原生 Plist FFI（仅用于读取旧版 `.xxx.icloud` 本地存根中的真实云端大小）
// ============================================================================

type CFAllocatorRef = *const c_void;
type CFDataRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFNumberRef = *const c_void;
type CFPropertyListRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFTypeID = usize;
type CFIndex = isize;
type CFOptionFlags = usize;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;
const MAX_ICLOUD_STUB_BYTES: u64 = 8 * 1024;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
    fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        num_bytes: CFIndex,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFStringRef;
    fn CFPropertyListCreateWithData(
        alloc: CFAllocatorRef,
        data: CFDataRef,
        options: CFOptionFlags,
        format: *mut isize,
        error: *mut CFTypeRef,
    ) -> CFPropertyListRef;
    fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    fn CFDictionaryGetTypeID() -> CFTypeID;
    fn CFNumberGetTypeID() -> CFTypeID;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: CFNumberRef, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFRelease(cf: CFTypeRef);
}

// ============================================================================
// Darwin <sys/attr.h> / <sys/vnode.h> / <sys/stat.h> 常量精确镜像
// ============================================================================

const ATTR_BIT_MAP_COUNT: u16 = 5;

const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_DEVID: u32 = 0x0000_0002;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;

const ATTR_DIR_MOUNTSTATUS: u32 = 0x0000_0004;
const DIR_MNTSTATUS_MNTPOINT: u32 = 0x0000_0001;
const DIR_MNTSTATUS_TRIGGER: u32 = 0x0000_0002;

const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
const ATTR_FILE_DATAALLOCSIZE: u32 = 0x0000_0400;
const ATTR_FILE_RSRCLENGTH: u32 = 0x0000_1000;
const ATTR_FILE_RSRCALLOCSIZE: u32 = 0x0000_2000;

const FSOPT_NOFOLLOW: u32 = 0x0000_0001;

/// Darwin `SF_FIRMLINK`：标识 macOS APFS 根卷指向数据卷的固件链接目录（如 `/Users`）。
pub const SF_FIRMLINK: u32 = 0x0080_0000;
/// Darwin `SF_DATALESS`：标识 macOS FileProvider / iCloud Drive 纯云端占位对象（本地不占数据块）。
pub const SF_DATALESS: u32 = 0x4000_0000;
/// Darwin `UF_HIDDEN`：隐藏文件/目录标志。
pub const UF_HIDDEN: u32 = 0x0000_8000;

/// Darwin `enum vtype` 节点类型常量。
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;

/// 每个工作线程复用的 `getattrlistbulk` 缓冲区大小（64 KiB）。
pub const BULK_BUFFER_SIZE: usize = 64 * 1024;

/// 镜像 Darwin `attribute_set_t`，表示当前条目实际返回了哪些属性位。
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AttributeSet {
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

/// 单条由 `getattrlistbulk(2)` 解析出的目录项原始元数据。
#[derive(Debug, Clone)]
pub struct BulkEntry {
    /// 目录项名（UTF-8，遇到极少数非法字节序列时做 lossy 保留）。
    pub name: String,
    /// 原始字节名（用于拼接精确子路径而不丢字节）。
    pub raw_name: Vec<u8>,
    /// 设备号 `st_dev`。
    pub dev_id: i32,
    /// APFS/文件系统 inode 编号 `st_ino`。
    pub file_id: u64,
    /// 节点类型。
    pub kind: NodeKind,
    /// 最后修改时间（Unix 秒）。
    pub mtime_secs: i64,
    /// 实际磁盘物理分配字节数（数据分叉 + 资源分叉）。
    pub allocated_size: u64,
    /// 逻辑字节数（数据分叉 + 资源分叉）。
    pub logical_size: u64,
    /// 硬链接计数（仅文件有效，>1 时需参与 inode 去重）。
    pub link_count: u32,
    /// 是否为其他文件系统的挂载点或 autofs 触发挂载点。
    pub is_mount_point: bool,
    /// 是否为 APFS Firmlink（如 `/` 下的 `/Users`、`/Applications`）。
    pub is_firmlink: bool,
    /// 是否为未下载到本地的纯云端占位文件（`SF_DATALESS` 或旧版 `.icloud` 占位存根）。
    pub is_cloud_only: bool,
    /// 是否带有 macOS 隐藏标记或点前缀。
    pub is_hidden: bool,
}

/// 单路径 `getattrlist(2)` 返回的元数据，用于 FSEvents 实时校准，与批量扫描口径完全一致。
#[derive(Debug, Clone)]
pub struct SingleEntryMeta {
    pub dev_id: i32,
    pub file_id: u64,
    pub kind: NodeKind,
    pub mtime_secs: i64,
    pub allocated_size: u64,
    pub logical_size: u64,
    pub link_count: u32,
    pub is_mount_point: bool,
    pub is_firmlink: bool,
    pub is_cloud_only: bool,
    pub is_hidden: bool,
}

/// 构造 `getattrlistbulk` 的统一属性请求掩码。
///
/// 之所以把 `ATTR_CMN_RETURNED_ATTRS`、`ATTR_CMN_ERROR`、`ATTR_DIR_MOUNTSTATUS`
/// 一次全要齐，是为了在不补发任何 `lstat` 的前提下同时拿到文件大小、硬链接数
/// 以及挂载点边界信息。
#[inline]
fn build_bulk_attrlist() -> libc::attrlist {
    libc::attrlist {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_ERROR
            | ATTR_CMN_NAME
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_FLAGS
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: ATTR_DIR_MOUNTSTATUS,
        fileattr: ATTR_FILE_LINKCOUNT
            | ATTR_FILE_DATALENGTH
            | ATTR_FILE_DATAALLOCSIZE
            | ATTR_FILE_RSRCLENGTH
            | ATTR_FILE_RSRCALLOCSIZE,
        forkattr: 0,
    }
}

/// 使用 `getattrlistbulk(2)` 一次性批量读取整个目录下的全部子项及其 APFS 元数据。
///
/// - `dir_path`: 待读取目录的绝对路径
/// - `buf`: 调用方线程复用的字节缓冲区（建议 64 KiB）
/// - `out`: 输出向量（函数开始前会清空复用容量）
/// - 返回 `Ok(entry_errors)`，其中 `entry_errors` 表示目录内单条属性读取失败的个数；
///   若目录本身无法打开或读失败（例如 TCC 权限不足 `EACCES`/`EPERM`），返回 `Err`。
pub fn read_dir_bulk(dir_path: &Path, buf: &mut [u8], out: &mut Vec<BulkEntry>) -> io::Result<u64> {
    out.clear();

    // 第一段：以 O_NOFOLLOW 打开目录，绝不沿着符号链接误入外部目录树。
    // 每个工作线程同时只持有一个 dirfd，读完立刻关闭，就算几百万个目录也不会撞穿文件描述符上限。
    let c_path = CString::new(dir_path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "路径包含空字节"))?;

    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    // RAII 守卫确保任意路径退出都立刻关闭目录句柄
    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _guard = FdGuard(fd);

    let mut attr_list = build_bulk_attrlist();
    let mut entry_errors: u64 = 0;

    // 第二段：循环调用 getattrlistbulk 直到内核返回 0 表示该目录已全部读完
    loop {
        let ret = unsafe {
            libc::getattrlistbulk(
                fd,
                (&mut attr_list as *mut libc::attrlist).cast::<libc::c_void>(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
                0,
            )
        };

        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if ret == 0 {
            break;
        }

        // 第三段：按 Darwin 4 字节打包规则逐条解包缓冲区中的属性记录。
        //
        // 字段打包顺序严格遵守 <sys/attr.h> 与 man 2 getattrlistbulk：
        //   [length: u32]
        //   [returned: AttributeSet (20B)]
        //   [error: u32]                (若 ATTR_CMN_ERROR)
        //   [name_ref: attrreference_t] (若 ATTR_CMN_NAME)
        //   [dev_id: i32]               (若 ATTR_CMN_DEVID)
        //   [obj_type: u32]             (若 ATTR_CMN_OBJTYPE)
        //   [mod_time: timespec (16B)]  (若 ATTR_CMN_MODTIME)
        //   [flags: u32]                (若 ATTR_CMN_FLAGS)
        //   [file_id: u64]              (若 ATTR_CMN_FILEID)
        //   [mount_status: u32]         (若 ATTR_DIR_MOUNTSTATUS)
        //   [link_count: u32]           (若 ATTR_FILE_LINKCOUNT)
        //   [data_len: i64]             (若 ATTR_FILE_DATALENGTH)
        //   [data_alloc: i64]           (若 ATTR_FILE_DATAALLOCSIZE)
        //   [rsrc_len: i64]             (若 ATTR_FILE_RSRCLENGTH)
        //   [rsrc_alloc: i64]           (若 ATTR_FILE_RSRCALLOCSIZE)
        //
        // mark: 所有多字节标量统一用 read_unaligned 读取，因为 Darwin 在 64 位架构上
        // 依然只保证属性字段 4 字节对齐，直接强转引用在 Rust 里会触发 UB。
        let mut cursor = 0usize;
        for _ in 0..ret {
            if cursor + 4 > buf.len() {
                break;
            }
            let entry_len = read_u32(buf, cursor) as usize;
            if entry_len < 4 || cursor + entry_len > buf.len() {
                break;
            }
            let entry_end = cursor + entry_len;
            let mut off = cursor + 4;

            // 前移 cursor 指向下一条记录，这样中途 continue 也不会丢偏移
            cursor = entry_end;

            if off + std::mem::size_of::<AttributeSet>() > entry_end {
                continue;
            }
            let returned =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const AttributeSet) };
            off += std::mem::size_of::<AttributeSet>();

            let cmn = returned.commonattr;

            // 先检查单条错误码：即便报错，ATTR_CMN_NAME 仍可能紧跟其后
            let mut item_err: u32 = 0;
            if (cmn & ATTR_CMN_ERROR) != 0 {
                if off + 4 > entry_end {
                    continue;
                }
                item_err = read_u32(buf, off);
                off += 4;
            }

            // 解析目录项名称（attrreference_t 的 dataoffset 相对于自身字段起始位置）
            let mut raw_name: Vec<u8> = Vec::new();
            if (cmn & ATTR_CMN_NAME) != 0 {
                if off + std::mem::size_of::<libc::attrreference_t>() > entry_end {
                    continue;
                }
                let name_ref_pos = off;
                let name_ref = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::attrreference_t)
                };
                off += std::mem::size_of::<libc::attrreference_t>();

                let str_start =
                    name_ref_pos.wrapping_add(name_ref.attr_dataoffset as isize as usize);
                let str_len = name_ref.attr_length as usize;
                if str_start <= entry_end && str_len <= entry_end - str_start {
                    let mut slice = &buf[str_start..str_start + str_len];
                    // Darwin ATTR_CMN_NAME 包含末尾 NUL 字节，需要剥离
                    while slice.last() == Some(&0) {
                        slice = &slice[..slice.len() - 1];
                    }
                    raw_name.extend_from_slice(slice);
                }
            }

            if item_err != 0 {
                entry_errors += 1;
                continue;
            }

            // 忽略 `.` 和 `..`（通常 getattrlistbulk 不会返回，但防御性过滤无代价）
            if raw_name.is_empty() || raw_name == b"." || raw_name == b".." {
                continue;
            }

            let mut dev_id: i32 = 0;
            if (cmn & ATTR_CMN_DEVID) != 0 && off + 4 <= entry_end {
                dev_id = read_i32(buf, off);
                off += 4;
            }

            let mut obj_type: u32 = 0;
            if (cmn & ATTR_CMN_OBJTYPE) != 0 && off + 4 <= entry_end {
                obj_type = read_u32(buf, off);
                off += 4;
            }

            let mut mtime_secs: i64 = 0;
            if (cmn & ATTR_CMN_MODTIME) != 0 && off + 16 <= entry_end {
                mtime_secs = read_i64(buf, off);
                off += 16; // tv_sec (8B) + tv_nsec (8B)
            }

            let mut flags: u32 = 0;
            if (cmn & ATTR_CMN_FLAGS) != 0 && off + 4 <= entry_end {
                flags = read_u32(buf, off);
                off += 4;
            }

            let mut file_id: u64 = 0;
            if (cmn & ATTR_CMN_FILEID) != 0 && off + 8 <= entry_end {
                file_id = read_u64(buf, off);
                off += 8;
            }

            let mut mount_status: u32 = 0;
            if (returned.dirattr & ATTR_DIR_MOUNTSTATUS) != 0 && off + 4 <= entry_end {
                mount_status = read_u32(buf, off);
                off += 4;
            }

            let mut link_count: u32 = 1;
            let mut data_len: u64 = 0;
            let mut data_alloc: u64 = 0;
            let mut rsrc_len: u64 = 0;
            let mut rsrc_alloc: u64 = 0;

            let fa = returned.fileattr;
            if (fa & ATTR_FILE_LINKCOUNT) != 0 && off + 4 <= entry_end {
                link_count = read_u32(buf, off);
                off += 4;
            }
            if (fa & ATTR_FILE_DATALENGTH) != 0 && off + 8 <= entry_end {
                data_len = read_i64(buf, off).max(0) as u64;
                off += 8;
            }
            if (fa & ATTR_FILE_DATAALLOCSIZE) != 0 && off + 8 <= entry_end {
                data_alloc = read_i64(buf, off).max(0) as u64;
                off += 8;
            }
            if (fa & ATTR_FILE_RSRCLENGTH) != 0 && off + 8 <= entry_end {
                rsrc_len = read_i64(buf, off).max(0) as u64;
                off += 8;
            }
            if (fa & ATTR_FILE_RSRCALLOCSIZE) != 0 && off + 8 <= entry_end {
                rsrc_alloc = read_i64(buf, off).max(0) as u64;
                let _ = off + 8;
            }

            let kind = vtype_to_node_kind(obj_type);
            let is_mount_point =
                (mount_status & (DIR_MNTSTATUS_MNTPOINT | DIR_MNTSTATUS_TRIGGER)) != 0;
            let is_firmlink = (flags & SF_FIRMLINK) != 0;
            let is_hidden = (flags & UF_HIDDEN) != 0 || raw_name.first() == Some(&b'.');
            let name = String::from_utf8_lossy(&raw_name).into_owned();
            // 识别现代 macOS FileProvider 的 SF_DATALESS 云端无数据对象，以及旧版 iCloud `.xxx.icloud` 存根
            let is_sf_dataless = (flags & SF_DATALESS) != 0;
            let is_legacy_icloud =
                kind == NodeKind::File && name.starts_with('.') && name.ends_with(".icloud");
            let is_cloud_only = is_sf_dataless || is_legacy_icloud;

            // 只有普通文件计入数据/资源分叉体积；纯云端占位文件物理占用强制归零，避免污染本地 SSD 统计
            let (allocated_size, logical_size) = match kind {
                NodeKind::File => {
                    if is_cloud_only {
                        // 现代 SF_DATALESS 的 data_len 本身就是云端真实字节数；
                        // 旧版 `.xxx.icloud` 存根（不带 SF_DATALESS 且体积极小）则从本地 plist 读 NSURLFileSizeKey
                        let cloud_len = if is_legacy_icloud
                            && !is_sf_dataless
                            && data_len <= MAX_ICLOUD_STUB_BYTES
                        {
                            let mut stub_path = dir_path.to_path_buf();
                            stub_path.push(OsStr::from_bytes(&raw_name));
                            read_legacy_icloud_cloud_size(&stub_path)
                                .unwrap_or_else(|| data_len.saturating_add(rsrc_len))
                        } else {
                            data_len.saturating_add(rsrc_len)
                        };
                        (0, cloud_len)
                    } else {
                        (
                            data_alloc.saturating_add(rsrc_alloc),
                            data_len.saturating_add(rsrc_len),
                        )
                    }
                }
                NodeKind::Dir | NodeKind::Symlink | NodeKind::Other => (0, 0),
            };

            out.push(BulkEntry {
                name,
                raw_name,
                dev_id,
                file_id,
                kind,
                mtime_secs,
                allocated_size,
                logical_size,
                link_count,
                is_mount_point,
                is_firmlink,
                is_cloud_only,
                is_hidden,
            });
        }
    }

    Ok(entry_errors)
}

/// 使用 `getattrlist(2)` 查询单个路径的精确 APFS 元数据。
///
/// 用于 FSEvents 实时监听触发后的单文件/单目录状态对账，确保实时更新时的体积统计口径
/// 与初始批量扫描完全一致。
///
/// - `path`: 待探测路径（不跟随末尾符号链接）
/// - 返回 `Ok(None)` 表示文件已不存在（`ENOENT` / `ENOTDIR`）；
///   返回 `Ok(Some(meta))` 表示读取成功；其余系统错误返回 `Err`。
pub fn stat_single_path(path: &Path) -> io::Result<Option<SingleEntryMeta>> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "路径包含空字节"))?;

    let mut attr_list = libc::attrlist {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_FLAGS
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: ATTR_DIR_MOUNTSTATUS,
        fileattr: ATTR_FILE_LINKCOUNT
            | ATTR_FILE_DATALENGTH
            | ATTR_FILE_DATAALLOCSIZE
            | ATTR_FILE_RSRCLENGTH
            | ATTR_FILE_RSRCALLOCSIZE,
        forkattr: 0,
    };

    let mut buf = [0u8; 512];
    let rc = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&mut attr_list as *mut libc::attrlist).cast::<libc::c_void>(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
            FSOPT_NOFOLLOW,
        )
    };

    if rc != 0 {
        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0);
        if raw == libc::ENOENT || raw == libc::ENOTDIR {
            return Ok(None);
        }
        return Err(err);
    }

    let total_len = (read_u32(&buf, 0) as usize).min(buf.len());
    let mut off = 4usize;
    if off + std::mem::size_of::<AttributeSet>() > total_len {
        return Ok(None);
    }
    let returned =
        unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const AttributeSet) };
    off += std::mem::size_of::<AttributeSet>();

    let cmn = returned.commonattr;

    let mut dev_id: i32 = 0;
    if (cmn & ATTR_CMN_DEVID) != 0 && off + 4 <= total_len {
        dev_id = read_i32(&buf, off);
        off += 4;
    }
    let mut obj_type: u32 = 0;
    if (cmn & ATTR_CMN_OBJTYPE) != 0 && off + 4 <= total_len {
        obj_type = read_u32(&buf, off);
        off += 4;
    }
    let mut mtime_secs: i64 = 0;
    if (cmn & ATTR_CMN_MODTIME) != 0 && off + 16 <= total_len {
        mtime_secs = read_i64(&buf, off);
        off += 16;
    }
    let mut flags: u32 = 0;
    if (cmn & ATTR_CMN_FLAGS) != 0 && off + 4 <= total_len {
        flags = read_u32(&buf, off);
        off += 4;
    }
    let mut file_id: u64 = 0;
    if (cmn & ATTR_CMN_FILEID) != 0 && off + 8 <= total_len {
        file_id = read_u64(&buf, off);
        off += 8;
    }

    let mut mount_status: u32 = 0;
    if (returned.dirattr & ATTR_DIR_MOUNTSTATUS) != 0 && off + 4 <= total_len {
        mount_status = read_u32(&buf, off);
        off += 4;
    }

    let mut link_count: u32 = 1;
    let mut data_len: u64 = 0;
    let mut data_alloc: u64 = 0;
    let mut rsrc_len: u64 = 0;
    let mut rsrc_alloc: u64 = 0;

    let fa = returned.fileattr;
    if (fa & ATTR_FILE_LINKCOUNT) != 0 && off + 4 <= total_len {
        link_count = read_u32(&buf, off);
        off += 4;
    }
    if (fa & ATTR_FILE_DATALENGTH) != 0 && off + 8 <= total_len {
        data_len = read_i64(&buf, off).max(0) as u64;
        off += 8;
    }
    if (fa & ATTR_FILE_DATAALLOCSIZE) != 0 && off + 8 <= total_len {
        data_alloc = read_i64(&buf, off).max(0) as u64;
        off += 8;
    }
    if (fa & ATTR_FILE_RSRCLENGTH) != 0 && off + 8 <= total_len {
        rsrc_len = read_i64(&buf, off).max(0) as u64;
        off += 8;
    }
    if (fa & ATTR_FILE_RSRCALLOCSIZE) != 0 && off + 8 <= total_len {
        rsrc_alloc = read_i64(&buf, off).max(0) as u64;
        let _ = off + 8;
    }

    let kind = vtype_to_node_kind(obj_type);
    let is_mount_point = (mount_status & (DIR_MNTSTATUS_MNTPOINT | DIR_MNTSTATUS_TRIGGER)) != 0;
    let is_firmlink = (flags & SF_FIRMLINK) != 0;
    let file_name_str = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let name_hidden = path
        .file_name()
        .map(|n| n.as_bytes().first() == Some(&b'.'))
        .unwrap_or(false);
    let is_hidden = (flags & UF_HIDDEN) != 0 || name_hidden;
    let is_sf_dataless = (flags & SF_DATALESS) != 0;
    let is_legacy_icloud = kind == NodeKind::File
        && file_name_str.starts_with('.')
        && file_name_str.ends_with(".icloud");
    let is_cloud_only = is_sf_dataless || is_legacy_icloud;

    let (allocated_size, logical_size) = match kind {
        NodeKind::File => {
            if is_cloud_only {
                let cloud_len =
                    if is_legacy_icloud && !is_sf_dataless && data_len <= MAX_ICLOUD_STUB_BYTES {
                        read_legacy_icloud_cloud_size(path)
                            .unwrap_or_else(|| data_len.saturating_add(rsrc_len))
                    } else {
                        data_len.saturating_add(rsrc_len)
                    };
                (0, cloud_len)
            } else {
                (
                    data_alloc.saturating_add(rsrc_alloc),
                    data_len.saturating_add(rsrc_len),
                )
            }
        }
        NodeKind::Dir | NodeKind::Symlink | NodeKind::Other => (0, 0),
    };

    Ok(Some(SingleEntryMeta {
        dev_id,
        file_id,
        kind,
        mtime_secs,
        allocated_size,
        logical_size,
        link_count,
        is_mount_point,
        is_firmlink,
        is_cloud_only,
        is_hidden,
    }))
}

/// 从旧版 iCloud Drive 本地 `.xxx.icloud` 存根（二进制或 XML plist）解析真实云端体积 `NSURLFileSizeKey`。
///
/// 该存根文件本身就落在本地磁盘（通常 150~400 字节），直接读取不会触发 iCloud 下载；
/// 调用前已确保目标不带 `SF_DATALESS` 标记且体积不超过 8 KiB，双保险杜绝误唤醒云同步。
pub fn read_legacy_icloud_cloud_size(stub_path: &Path) -> Option<u64> {
    let bytes = std::fs::read(stub_path).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_ICLOUD_STUB_BYTES {
        return None;
    }
    parse_plist_file_size(&bytes)
}

/// 使用 macOS CoreFoundation 原生解析 plist 字节流中的 `NSURLFileSizeKey` 整数值。
fn parse_plist_file_size(bytes: &[u8]) -> Option<u64> {
    unsafe {
        let cf_data = CFDataCreate(ptr::null(), bytes.as_ptr(), bytes.len() as CFIndex);
        if cf_data.is_null() {
            return None;
        }

        let plist =
            CFPropertyListCreateWithData(ptr::null(), cf_data, 0, ptr::null_mut(), ptr::null_mut());
        CFRelease(cf_data);
        if plist.is_null() {
            return None;
        }

        let mut result: Option<u64> = None;
        if CFGetTypeID(plist) == CFDictionaryGetTypeID() {
            const KEY: &[u8] = b"NSURLFileSizeKey";
            let cf_key = CFStringCreateWithBytes(
                ptr::null(),
                KEY.as_ptr(),
                KEY.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            if !cf_key.is_null() {
                let val = CFDictionaryGetValue(plist, cf_key);
                if !val.is_null() && CFGetTypeID(val) == CFNumberGetTypeID() {
                    let mut size_i64: i64 = 0;
                    if CFNumberGetValue(
                        val,
                        K_CF_NUMBER_SINT64_TYPE,
                        (&mut size_i64 as *mut i64).cast::<c_void>(),
                    ) != 0
                        && size_i64 >= 0
                    {
                        result = Some(size_i64 as u64);
                    }
                }
                CFRelease(cf_key);
            }
        }

        CFRelease(plist);
        result
    }
}

/// 将 Darwin `vtype` 枚举值映射为内部 `NodeKind`。
#[inline]
const fn vtype_to_node_kind(vtype: u32) -> NodeKind {
    match vtype {
        VREG => NodeKind::File,
        VDIR => NodeKind::Dir,
        VLNK => NodeKind::Symlink,
        _ => NodeKind::Other,
    }
}

/// 从缓冲区任意偏移做非对齐读取 `u32`。
#[inline]
fn read_u32(buf: &[u8], off: usize) -> u32 {
    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const u32) }
}

/// 从缓冲区任意偏移做非对齐读取 `i32`。
#[inline]
fn read_i32(buf: &[u8], off: usize) -> i32 {
    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const i32) }
}

/// 从缓冲区任意偏移做非对齐读取 `u64`。
#[inline]
fn read_u64(buf: &[u8], off: usize) -> u64 {
    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const u64) }
}

/// 从缓冲区任意偏移做非对齐读取 `i64`。
#[inline]
fn read_i64(buf: &[u8], off: usize) -> i64 {
    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const i64) }
}
