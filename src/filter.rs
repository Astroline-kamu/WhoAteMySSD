/*
 * Copyright (c) 2026 Niyredra All rights reserved.
 *
 * @date: 12/12/2026, 03:17 PM
 * @author: Niyredra <Astroline_kamu@outlook.com>
 *
 * https://niyredra.com
 *
 * 在下Niyredra，全宇宙最凶狠的龙！
 * 嗷～
 *
 */

//! SpaceSniffer 风格实时过滤器解析与求值引擎。
//!
//! 支持直接敲入组合表达式实时筛选磁盘视图：
//! - 扩展名/通配符（分号或竖线表「或」）：`*.mp4;*.mov`、`*.dmg|*.iso`、`cache*`
//! - 体积条件：`>100mb`、`>=1gb`、`<50kb`、`>500m`
//! - 修改时间（距今）：`<24h`（24 小时内改过）、`>30d`（超过 30 天未动）、`>1y`
//! - 排除规则：`-node_modules`、`-.git`、`!*.log`（命中目录时会直接排除整棵子树）
//! - 分类快捷词：`@media`、`@image`、`@archive`、`@disk`、`@code`、`@doc`、`@bin`
//! - 空格分隔的多条件之间默认取「且」（AND），普通词组做大小写不敏感子串或通配符匹配。

use crate::model::{FileCategory, now_unix_secs};

/// 数值比较算子。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Gt,
    Ge,
    Lt,
    Le,
}

impl CmpOp {
    #[inline]
    fn eval_u64(self, lhs: u64, rhs: u64) -> bool {
        match self {
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
        }
    }

    #[inline]
    fn eval_i64(self, lhs: i64, rhs: i64) -> bool {
        match self {
            Self::Gt => lhs > rhs,
            Self::Ge => lhs >= rhs,
            Self::Lt => lhs < rhs,
            Self::Le => lhs <= rhs,
        }
    }
}

/// 单条名称匹配模式（已预处理为小写，支持通配符 `*`/`?` 或普通子串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamePattern {
    pattern_lower: String,
    has_wildcard: bool,
}

impl NamePattern {
    /// 构造名称匹配模式。
    pub fn new(raw: &str) -> Self {
        let lower = raw.to_ascii_lowercase();
        let has_wildcard = lower.contains('*') || lower.contains('?');
        Self {
            pattern_lower: lower,
            has_wildcard,
        }
    }

    /// 判断文件名或目录名是否命中该模式（ASCII 大小写不敏感，中文原样匹配）。
    #[inline]
    pub fn matches(&self, name: &str) -> bool {
        if self.pattern_lower.is_empty() {
            return true;
        }
        let target = name.to_ascii_lowercase();
        if self.has_wildcard {
            wildcard_match(self.pattern_lower.as_bytes(), target.as_bytes())
        } else {
            target.contains(&self.pattern_lower)
        }
    }
}

/// 单个筛选条件项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterTerm {
    /// 文件名需命中任意一个备选模式（用于 `*.mp4;*.mkv` 写法）。
    IncludeAnyName(Vec<NamePattern>),
    /// 排除规则：文件或目录名命中任意一个模式即排除。
    ExcludeAnyName(Vec<NamePattern>),
    /// 文件体积比较（单位：字节）。
    Size(CmpOp, u64),
    /// 文件年龄（距今秒数）比较：例如 `>30d` 表示距今超过 30 天，`<24h` 表示 24 小时内修改。
    AgeSecs(CmpOp, i64),
    /// 文件分类快捷匹配。
    Category(FileCategory),
    /// 仅匹配纯云端占位文件（`@cloud` / `@icloud`）或排除云端占位文件（`-@cloud`）。
    CloudOnly(bool),
}

/// 解析后的完整过滤查询。
#[derive(Debug, Clone, Default)]
pub struct FilterQuery {
    /// 原始输入字符串。
    pub raw: String,
    /// 解析出的 AND 条件列表。
    pub terms: Vec<FilterTerm>,
    /// 本次求值使用的参考当前时间戳（Unix 秒）。
    pub reference_now: i64,
}

impl FilterQuery {
    /// 解析 SpaceSniffer 风格过滤器表达式。
    ///
    /// 任何非法的局部片段都会降级为普通名称匹配，绝不抛错或阻断用户实时输入。
    pub fn parse(input: &str) -> Self {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Self {
                raw: String::new(),
                terms: Vec::new(),
                reference_now: now_unix_secs(),
            };
        }

        let mut terms = Vec::new();

        for token in trimmed.split_whitespace() {
            if token.is_empty() {
                continue;
            }

            // 1. 排除项：以 `-` 或 `!` 开头
            if let Some(rest) = token.strip_prefix('-').or_else(|| token.strip_prefix('!')) {
                if matches!(
                    rest.to_ascii_lowercase().as_str(),
                    "@cloud" | "@icloud" | "@云端"
                ) {
                    terms.push(FilterTerm::CloudOnly(false));
                    continue;
                }
                if !rest.is_empty() {
                    let pats = split_or_patterns(rest);
                    if !pats.is_empty() {
                        terms.push(FilterTerm::ExcludeAnyName(pats));
                    }
                }
                continue;
            }

            // 2. 分类快捷词：以 `@` 开头
            if let Some(cat_str) = token.strip_prefix('@') {
                if matches!(
                    cat_str.to_ascii_lowercase().as_str(),
                    "cloud" | "icloud" | "云端"
                ) {
                    terms.push(FilterTerm::CloudOnly(true));
                    continue;
                }
                if let Some(cat) = parse_category_alias(cat_str) {
                    terms.push(FilterTerm::Category(cat));
                    continue;
                }
            }

            // 3. 体积或年龄比较：以 `>`, `>=`, `<`, `<=` 开头
            if let Some((op, val_str)) = split_cmp_prefix(token) {
                if let Some(bytes) = parse_size_bytes(val_str) {
                    terms.push(FilterTerm::Size(op, bytes));
                    continue;
                }
                if let Some(secs) = parse_age_secs(val_str) {
                    terms.push(FilterTerm::AgeSecs(op, secs));
                    continue;
                }
            }

            // 4. 其余一律按名称/通配符匹配（支持 `;` 或 `|` 分隔多扩展名）
            let pats = split_or_patterns(token);
            if !pats.is_empty() {
                terms.push(FilterTerm::IncludeAnyName(pats));
            }
        }

        Self {
            raw: trimmed.to_string(),
            terms,
            reference_now: now_unix_secs(),
        }
    }

    /// 过滤器是否处于激活状态。
    #[inline]
    pub fn is_active(&self) -> bool {
        !self.terms.is_empty()
    }

    /// 判断某个目录名是否触发了目录级排除（例如 `-node_modules` 或 `-.git`）。
    ///
    /// 目录被排除后，遍历器直接剪枝，整棵子树在过滤视图中归零，性能极快。
    #[inline]
    pub fn is_dir_excluded(&self, dir_name: &str) -> bool {
        for term in &self.terms {
            if let FilterTerm::ExcludeAnyName(pats) = term
                && pats.iter().any(|p| p.matches(dir_name))
            {
                return true;
            }
        }
        false
    }

    /// 判断单个文件是否满足所有过滤条件。
    ///
    /// - `name`: 文件名
    /// - `size`: 当前统计口径下的文件大小（字节）
    /// - `mtime_secs`: 文件最后修改时间戳（Unix 秒）
    /// - `category`: 文件大类
    /// - `is_cloud_only`: 是否为纯云端未下载占位文件（`SF_DATALESS` / `.icloud`）
    pub fn matches_file(
        &self,
        name: &str,
        size: u64,
        mtime_secs: i64,
        category: FileCategory,
        is_cloud_only: bool,
    ) -> bool {
        for term in &self.terms {
            match term {
                FilterTerm::IncludeAnyName(pats) => {
                    if !pats.iter().any(|p| p.matches(name)) {
                        return false;
                    }
                }
                FilterTerm::ExcludeAnyName(pats) => {
                    if pats.iter().any(|p| p.matches(name)) {
                        return false;
                    }
                }
                FilterTerm::Size(op, target) => {
                    if !op.eval_u64(size, *target) {
                        return false;
                    }
                }
                FilterTerm::AgeSecs(op, target_secs) => {
                    let age = self.reference_now.saturating_sub(mtime_secs).max(0);
                    if !op.eval_i64(age, *target_secs) {
                        return false;
                    }
                }
                FilterTerm::Category(expected) => {
                    if category != *expected {
                        return false;
                    }
                }
                FilterTerm::CloudOnly(expected) => {
                    if is_cloud_only != *expected {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// 将 `*.mp4;*.mkv|*.mov` 拆成多个 OR 模式。
fn split_or_patterns(raw: &str) -> Vec<NamePattern> {
    raw.split([';', '|'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(NamePattern::new)
        .collect()
}

/// 提取前导比较符 `>=`、`<=`、`>`、`<`。
fn split_cmp_prefix(token: &str) -> Option<(CmpOp, &str)> {
    if let Some(rest) = token.strip_prefix(">=") {
        Some((CmpOp::Ge, rest))
    } else if let Some(rest) = token.strip_prefix("<=") {
        Some((CmpOp::Le, rest))
    } else if let Some(rest) = token.strip_prefix('>') {
        Some((CmpOp::Gt, rest))
    } else if let Some(rest) = token.strip_prefix('<') {
        Some((CmpOp::Lt, rest))
    } else {
        None
    }
}

/// 解析体积字面量（如 `100mb`、`1.5gb`、`512k`、`1024b`）。
fn parse_size_bytes(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }

    let num_end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    if num_end == 0 {
        return None;
    }

    let number: f64 = s[..num_end].parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }

    let unit = &s[num_end..];
    let mult: f64 = match unit {
        "b" | "byte" | "bytes" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        // 注意：单字母 `m` 留给“分钟”还是“MB”？SpaceSniffer 中 `>100m` 常指 100MB；
        // 我们规定 `min` 表示分钟，`m` 默认当 MB（时间单位有 `min`/`h`/`d`/`w`/`y`）。
        "m" => 1024.0 * 1024.0,
        _ => return None,
    };

    Some((number * mult).round() as u64)
}

/// 解析年龄字面量（如 `30min`、`24h`、`7d`、`2w`、`1y`）。
fn parse_age_secs(raw: &str) -> Option<i64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }

    let num_end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    if num_end == 0 {
        return None;
    }

    let number: f64 = s[..num_end].parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }

    let unit = &s[num_end..];
    let mult: f64 = match unit {
        "s" | "sec" => 1.0,
        "min" | "mins" => 60.0,
        "h" | "hr" | "hour" | "hours" => 3600.0,
        "d" | "day" | "days" => 86_400.0,
        "w" | "wk" | "week" | "weeks" => 86_400.0 * 7.0,
        "mon" | "month" | "months" => 86_400.0 * 30.0,
        "y" | "yr" | "year" | "years" => 86_400.0 * 365.0,
        _ => return None,
    };

    Some((number * mult).round() as i64)
}

/// 解析 `@video`、`@dmg` 等分类快捷词。
fn parse_category_alias(alias: &str) -> Option<FileCategory> {
    match alias.to_ascii_lowercase().as_str() {
        "media" | "video" | "audio" | "音视频" => Some(FileCategory::Media),
        "img" | "image" | "photo" | "图片" => Some(FileCategory::Image),
        "zip" | "archive" | "压缩包" => Some(FileCategory::Archive),
        "disk" | "dmg" | "iso" | "vm" | "镜像" => Some(FileCategory::DiskImage),
        "code" | "src" | "代码" => Some(FileCategory::Code),
        "doc" | "pdf" | "log" | "文档" => Some(FileCategory::Document),
        "bin" | "model" | "lib" | "二进制" => Some(FileCategory::Binary),
        "other" | "其他" => Some(FileCategory::Other),
        _ => None,
    }
}

/// 经典双指针线性通配符匹配（`*` 匹配任意长度、`?` 匹配单字节），无回溯指数爆炸风险。
fn wildcard_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_t: usize = 0;

    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            p += 1;
            star_t = t;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }

    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }

    p == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_parse_and_match() {
        let mut q = FilterQuery::parse("*.mp4;*.mkv >100mb <7d -sample");
        q.reference_now = 10_000_000;

        assert!(q.is_active());
        assert!(q.matches_file(
            "movie.MP4",
            150 * 1024 * 1024,
            10_000_000 - 3600,
            FileCategory::Media,
            false
        ));
        assert!(!q.matches_file(
            "sample_movie.mp4",
            150 * 1024 * 1024,
            10_000_000 - 3600,
            FileCategory::Media,
            false
        ));
        assert!(!q.matches_file(
            "tiny.mp4",
            50 * 1024 * 1024,
            10_000_000 - 3600,
            FileCategory::Media,
            false
        ));
        assert!(!q.matches_file(
            "old.mkv",
            200 * 1024 * 1024,
            10_000_000 - 86_400 * 14,
            FileCategory::Media,
            false
        ));
    }

    #[test]
    fn test_dir_exclusion() {
        let q = FilterQuery::parse("-node_modules !.git");
        assert!(q.is_dir_excluded("node_modules"));
        assert!(q.is_dir_excluded(".git"));
        assert!(!q.is_dir_excluded("src"));
    }
}
