//! 搜索语法。
//!
//! 空格表示“并且”，`|` 表示“或者”（优先级高于空格，与 Everything 一致），`!` 表示排除，
//! 双引号内的空格按原样匹配，`*` `?` 为通配符。支持的前缀见 [`HELP`]。

use crate::category::{Category, extension};
use crate::index::{Entry, Id, Index, NewEntry, flag, fold};
use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, TimeZone};
use memchr::memmem::Finder;
use regex::bytes::{Regex, RegexBuilder};

pub const HELP: &[(&str, &str)] = &[
    ("报告 2026", "名称同时包含两个词"),
    ("jpg | png", "包含任意一个"),
    ("!临时", "排除包含“临时”的"),
    ("\"我的 文档\"", "带空格的词"),
    ("*.pdf", "通配符：* 任意多个字符，? 单个字符"),
    ("ext:docx;xlsx", "按扩展名"),
    ("type:视频", "图片 视频 音频 文档 压缩包 代码 程序 设计"),
    ("size:>100mb", "大小，也可写 size:1mb..1gb、size:0"),
    (
        "dm:今天",
        "修改时间，也可写 本周、30d、2026-12、>2026-01-01",
    ),
    ("path:下载", "在完整路径里查找；含 \\ 的词自动按路径匹配"),
    ("file:  folder:", "只看文件 / 只看文件夹"),
    ("regex:^IMG_\\d+", "正则表达式"),
];

#[derive(Debug)]
enum Node {
    All(Vec<Node>),
    Any(Vec<Node>),
    Not(Box<Node>),
    Name(Finder<'static>),
    Path(Finder<'static>),
    NamePattern(Regex),
    PathPattern(Regex),
    Ext(Vec<Vec<u8>>),
    Size(u64, u64),
    Modified(i64, i64),
    Folder(bool),
    Kind(Vec<Category>),
}

#[derive(Debug)]
pub struct Query {
    root: Node,
}

impl Query {
    pub fn parse(text: &str) -> Result<Query, String> {
        Self::parse_at(text, Local::now())
    }

    fn parse_at(text: &str, now: DateTime<Local>) -> Result<Query, String> {
        let mut all: Vec<Node> = Vec::new();
        let mut any: Vec<Node> = Vec::new();
        let mut joining = false;
        for tok in tokenize(text) {
            match tok {
                Token::Or => joining = !any.is_empty(),
                Token::Word {
                    text,
                    quoted,
                    negated,
                } => {
                    let node = term(&text, quoted, now)?;
                    let node = if negated {
                        Node::Not(Box::new(node))
                    } else {
                        node
                    };
                    if !joining {
                        flush(&mut any, &mut all);
                    }
                    any.push(node);
                    joining = false;
                }
            }
        }
        flush(&mut any, &mut all);
        Ok(Query {
            root: Node::All(all),
        })
    }

    /// 空查询匹配一切。
    pub fn is_empty(&self) -> bool {
        matches!(&self.root, Node::All(v) if v.is_empty())
    }

    /// `scratch` 用来拼接路径，由调用方复用以避免反复分配。
    pub fn matches(&self, ix: &Index, id: Id, e: &Entry, scratch: &mut Vec<u8>) -> bool {
        self.root.matches(ix, id, e, scratch)
    }

    /// 假如 `folder` 里的这个文件叫 `name`，是否匹配。
    pub fn matches_as(&self, folder: &str, name: &str, size: u64, mtime: u32) -> bool {
        let mut ix = Index::new();
        let root = ix.add_root(folder);
        let id = ix.add_children(
            root,
            &[NewEntry {
                name: name.to_owned(),
                size,
                mtime,
                flags: 0,
            }],
        );
        self.matches(&ix, id, ix.get(id), &mut Vec::new())
    }
}

fn flush(any: &mut Vec<Node>, all: &mut Vec<Node>) {
    match any.len() {
        0 => {}
        1 => all.push(any.pop().unwrap()),
        _ => all.push(Node::Any(std::mem::take(any))),
    }
}

impl Node {
    fn matches(&self, ix: &Index, id: Id, e: &Entry, buf: &mut Vec<u8>) -> bool {
        match self {
            Node::All(v) => v.iter().all(|n| n.matches(ix, id, e, buf)),
            Node::Any(v) => v.iter().any(|n| n.matches(ix, id, e, buf)),
            Node::Not(n) => !n.matches(ix, id, e, buf),
            Node::Name(f) => f.find(ix.lower_name(e)).is_some(),
            Node::NamePattern(r) => r.is_match(ix.lower_name(e)),
            Node::Path(f) => {
                ix.lower_path_into(id, buf);
                f.find(buf).is_some()
            }
            Node::PathPattern(r) => {
                ix.lower_path_into(id, buf);
                r.is_match(buf)
            }
            Node::Ext(list) => {
                let name = ix.lower_name(e);
                !e.is_dir()
                    && std::str::from_utf8(name)
                        .ok()
                        .and_then(extension)
                        .is_some_and(|x| list.iter().any(|w| w == x.as_bytes()))
            }
            Node::Size(lo, hi) => !e.is_dir() && (*lo..=*hi).contains(&e.size),
            Node::Modified(lo, hi) => e.mtime != 0 && (*lo..*hi).contains(&(e.mtime as i64)),
            Node::Folder(want) => e.is_dir() == *want,
            Node::Kind(list) => {
                !e.is_dir() && e.flags & flag::LINK == 0 && list.contains(&e.category())
            }
        }
    }
}

enum Token {
    Or,
    Word {
        text: String,
        quoted: bool,
        negated: bool,
    },
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let Some(&c) = chars.peek() else { return out };
        if c == '|' {
            chars.next();
            out.push(Token::Or);
            continue;
        }
        let negated = chars.next_if(|&c| c == '!' || c == '！').is_some();
        let (mut word, mut quoted, mut inside) = (String::new(), false, false);
        while let Some(&c) = chars.peek() {
            // 正则里的 | 和空白以外的符号属于表达式本身。
            let in_regex = word.starts_with("regex:");
            match c {
                '"' if !in_regex => {
                    inside = !inside;
                    quoted = true;
                }
                c if c.is_whitespace() && !inside => break,
                '|' if !inside && !in_regex => break,
                c => word.push(c),
            }
            chars.next();
        }
        if !word.is_empty() {
            out.push(Token::Word {
                text: word,
                quoted,
                negated,
            });
        }
    }
}

fn term(word: &str, quoted: bool, now: DateTime<Local>) -> Result<Node, String> {
    // 只认识列出的前缀；`C:\Users` 之类照常当作普通文字。
    if let Some((key, value)) = word.split_once([':', '：']) {
        let v = value.trim();
        match key.to_ascii_lowercase().as_str() {
            "ext" | "扩展名" => {
                let list: Vec<_> = v
                    .split([';', ',', '；', '，'])
                    .map(|x| fold(x.trim().trim_start_matches("*.").trim_start_matches('.')))
                    .filter(|x| !x.is_empty())
                    .collect();
                return if list.is_empty() {
                    Err("ext: 后面需要扩展名，例如 ext:pdf".into())
                } else {
                    Ok(Node::Ext(list))
                };
            }
            "size" | "大小" => {
                let (lo, hi) =
                    parse_size_range(v).ok_or("size: 的写法类似 size:>100mb 或 size:1mb..1gb")?;
                return Ok(Node::Size(lo, hi));
            }
            "dm" | "date" | "datemodified" | "修改时间" | "日期" => {
                let (lo, hi) =
                    parse_date_range(v, now).ok_or("dm: 的写法类似 dm:今天、dm:30d、dm:2026-12")?;
                return Ok(Node::Modified(lo, hi));
            }
            "type" | "类型" => {
                let list: Option<Vec<_>> = v
                    .split([';', ',', '；', '，'])
                    .map(|x| Category::parse(&x.trim().to_lowercase()))
                    .collect();
                return list
                    .map(Node::Kind)
                    .ok_or("type: 可用：图片 视频 音频 文档 压缩包 代码 程序 设计 其他".into());
            }
            "file" | "文件" => return with_kind(false, v, quoted),
            "folder" | "文件夹" => return with_kind(true, v, quoted),
            "path" | "路径" => return text_node(v, quoted, true),
            "regex" | "正则" => {
                return regex(value)
                    .map(Node::NamePattern)
                    .map_err(|_| "正则表达式不完整".into());
            }
            _ => {}
        }
    }
    text_node(word, quoted, word.contains(['\\', '/']))
}

fn with_kind(folder: bool, rest: &str, quoted: bool) -> Result<Node, String> {
    let kind = Node::Folder(folder);
    if rest.is_empty() {
        return Ok(kind);
    }
    Ok(Node::All(vec![
        kind,
        text_node(rest, quoted, rest.contains(['\\', '/']))?,
    ]))
}

fn regex(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(4 << 20)
        .build()
}

fn text_node(text: &str, quoted: bool, path: bool) -> Result<Node, String> {
    let sep = std::path::MAIN_SEPARATOR;
    let text = if path {
        text.replace(['\\', '/'], &sep.to_string())
    } else {
        text.to_owned()
    };
    if !quoted && text.contains(['*', '?']) {
        // 含通配符时要求整个名称匹配，这样 *.doc 不会匹配到 .docx。
        let mut pat = String::from("^");
        for c in text.chars() {
            match c {
                '*' => pat.push_str(".*"),
                '?' => pat.push('.'),
                c => pat.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
            }
        }
        pat.push('$');
        // 路径通配符常省略盘符，允许从任意一级目录开始。
        if path {
            pat = pat.replacen('^', "(?:^|[/\\\\])", 1);
        }
        let r = regex(&format!("(?s){pat}")).map_err(|_| "通配符过长".to_owned())?;
        return Ok(if path {
            Node::PathPattern(r)
        } else {
            Node::NamePattern(r)
        });
    }
    let finder = Finder::new(&fold(&text)).into_owned();
    Ok(if path {
        Node::Path(finder)
    } else {
        Node::Name(finder)
    })
}

/// 拆出比较符，返回 (符号, 其余部分)。
fn split_op(s: &str) -> (&str, &str) {
    for op in [">=", "<=", ">", "<", "="] {
        if let Some(rest) = s.strip_prefix(op) {
            return (op, rest.trim());
        }
    }
    ("", s)
}

fn parse_size(s: &str) -> Option<(u64, u64)> {
    let s = s.trim().to_ascii_lowercase();
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let num: f64 = num.parse().ok()?;
    let unit = match unit.trim() {
        "" | "b" => 1u64,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        "t" | "tb" => 1 << 40,
        _ => return None,
    };
    Some(((num * unit as f64) as u64, unit))
}

fn parse_size_range(s: &str) -> Option<(u64, u64)> {
    if matches!(s, "empty" | "空") {
        return Some((0, 0));
    }
    if let Some((a, b)) = s.split_once("..") {
        return Some((parse_size(a)?.0, parse_size(b)?.0));
    }
    let (op, rest) = split_op(s);
    let (v, unit) = parse_size(rest)?;
    Some(match op {
        ">" => (v.saturating_add(1), u64::MAX),
        ">=" => (v, u64::MAX),
        "<" => (0, v.checked_sub(1)?),
        "<=" => (0, v),
        // size:5mb 指“5 MB 左右”，精确到字节几乎不会命中。
        _ if v > 0 => (v, v + unit - 1),
        _ => (0, 0),
    })
}

fn day_start(d: NaiveDate) -> i64 {
    let midnight = d.and_hms_opt(0, 0, 0).unwrap();
    // 个别时区夏令时切换当天没有 0 点，退回按 UTC 偏移近似。
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map_or_else(|| midnight.and_utc().timestamp(), |t| t.timestamp())
}

/// 单个日期表达式对应的 [开始, 结束) 秒数。
fn parse_date(s: &str, now: DateTime<Local>) -> Option<(i64, i64)> {
    let s = s.trim().to_ascii_lowercase();
    let today = now.date_naive();
    let day = |d: NaiveDate| Some((day_start(d), day_start(d.checked_add_days(Days::new(1))?)));
    let month = |d: NaiveDate| {
        let first = d.with_day(1)?;
        Some((
            day_start(first),
            day_start(first.checked_add_months(Months::new(1))?),
        ))
    };
    let year = |y: i32| {
        let first = |y| NaiveDate::from_ymd_opt(y, 1, 1);
        Some((day_start(first(y)?), day_start(first(y.checked_add(1)?)?)))
    };
    match s.as_str() {
        "today" | "今天" => return day(today),
        "yesterday" | "昨天" => return day(today.pred_opt()?),
        "week" | "thisweek" | "本周" | "这周" => {
            let back = today.weekday().num_days_from_monday() as u64;
            let monday = today.checked_sub_days(Days::new(back))?;
            return Some((
                day_start(monday),
                day_start(monday.checked_add_days(Days::new(7))?),
            ));
        }
        "month" | "thismonth" | "本月" | "这个月" => return month(today),
        "year" | "thisyear" | "今年" => return year(today.year()),
        "lastyear" | "去年" => return year(today.year() - 1),
        "lastmonth" | "上月" | "上个月" => {
            return month(today.with_day(1)?.checked_sub_months(Months::new(1))?);
        }
        _ => {}
    }
    if let Some(n) = s.strip_suffix('d').or_else(|| s.strip_suffix('天')) {
        let n: u64 = n.parse().ok()?;
        let from = today.checked_sub_days(Days::new(n.saturating_sub(1)))?;
        return Some((
            day_start(from),
            day_start(today.checked_add_days(Days::new(1))?),
        ));
    }
    let parts: Vec<u32> = s
        .split(['-', '/', '.'])
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    match parts[..] {
        [y] if (1970..=2106).contains(&y) => year(y as i32),
        [y, m] => month(NaiveDate::from_ymd_opt(y as i32, m, 1)?),
        [y, m, d] => day(NaiveDate::from_ymd_opt(y as i32, m, d)?),
        _ => None,
    }
}

fn parse_date_range(s: &str, now: DateTime<Local>) -> Option<(i64, i64)> {
    if let Some((a, b)) = s.split_once("..") {
        return Some((parse_date(a, now)?.0, parse_date(b, now)?.1));
    }
    let (op, rest) = split_op(s);
    let (start, end) = parse_date(rest, now)?;
    Some(match op {
        ">" => (end, i64::MAX),
        ">=" => (start, i64::MAX),
        "<" => (0, start),
        "<=" => (0, end),
        _ => (start, end),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::NewEntry;
    use std::path::MAIN_SEPARATOR_STR as SEP;

    fn now() -> DateTime<Local> {
        // 2026-12-25 是星期五。
        Local.with_ymd_and_hms(2026, 12, 25, 10, 0, 0).unwrap()
    }

    fn ts(y: i32, m: u32, d: u32) -> u32 {
        Local
            .with_ymd_and_hms(y, m, d, 12, 0, 0)
            .unwrap()
            .timestamp() as u32
    }

    fn hits(q: &str) -> Vec<String> {
        let mut ix = Index::new();
        let root = ix.add_root(if cfg!(windows) { "C:\\" } else { "/" });
        let f = |name: &str, size, mtime| NewEntry {
            name: name.into(),
            size,
            mtime,
            flags: 0,
        };
        let dl = ix.add_children(
            root,
            &[NewEntry {
                name: "下载 Files".into(),
                size: 0,
                mtime: 5,
                flags: flag::DIR,
            }],
        );
        ix.add_children(
            dl,
            &[
                f("年度报告 2026.DOCX", 3 << 20, ts(2026, 12, 25)),
                f("年度报告 2025.pdf", 200 << 20, ts(2025, 11, 3)),
                f("IMG_001.jpg", 5 << 20, ts(2026, 12, 21)),
                f("movie.mkv", 3 << 30, ts(2026, 3, 1)),
                f("empty.tmp", 0, 0),
                f("a.doc", 10, ts(2026, 12, 24)),
            ],
        );
        let q = Query::parse_at(q, now()).unwrap();
        let mut buf = Vec::new();
        let mut out: Vec<String> = (1..ix.len() as Id)
            .filter(|&i| q.matches(&ix, i, ix.get(i), &mut buf))
            .map(|i| ix.name(i).to_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn words() {
        assert_eq!(hits("报告 2026"), ["年度报告 2026.DOCX"]);
        assert_eq!(hits("报告 2026|2025").len(), 2);
        assert_eq!(hits("img | MOVIE"), ["IMG_001.jpg", "movie.mkv"]);
        assert_eq!(hits("报告 !2025"), ["年度报告 2026.DOCX"]);
        assert_eq!(hits("\"报告 2025\""), ["年度报告 2025.pdf"]);
        assert_eq!(hits("").len(), 7);
        assert_eq!(hits("| 报告").len(), 2);
    }

    #[test]
    fn wildcards_match_whole_name() {
        assert_eq!(hits("*.doc"), ["a.doc"]);
        assert_eq!(hits("img_00?.jpg"), ["IMG_001.jpg"]);
        assert_eq!(hits("a?doc"), ["a.doc"]);
    }

    #[test]
    fn filters() {
        assert_eq!(hits("ext:pdf;docx").len(), 2);
        assert_eq!(hits("size:>1gb"), ["movie.mkv"]);
        assert_eq!(hits("size:1mb..10mb").len(), 2);
        assert_eq!(hits("size:0"), ["empty.tmp"]);
        assert_eq!(hits("size:3mb"), ["年度报告 2026.DOCX"]);
        assert_eq!(hits("type:图片"), ["IMG_001.jpg"]);
        assert_eq!(hits("folder:"), ["下载 Files"]);
        assert_eq!(hits("file: 下载").len(), 0);
        assert_eq!(hits("regex:^img_\\d+\\.(jpg|png)$"), ["IMG_001.jpg"]);
    }

    #[test]
    fn dates() {
        assert_eq!(hits("dm:今天"), ["年度报告 2026.DOCX"]);
        assert_eq!(hits("dm:yesterday"), ["a.doc"]);
        assert_eq!(hits("dm:本周").len(), 3);
        assert_eq!(hits("dm:2d").len(), 2);
        assert_eq!(hits("dm:2025"), ["年度报告 2025.pdf"]);
        assert_eq!(hits("dm:2026-03"), ["movie.mkv"]);
        assert_eq!(hits("dm:<2026-01-01 file:"), ["年度报告 2025.pdf"]);
        assert_eq!(hits("dm:2026-12-21..2026-12-24").len(), 2);
    }

    #[test]
    fn paths() {
        assert_eq!(hits("path:下载 mkv"), ["movie.mkv"]);
        assert_eq!(hits("\"files\\mov\""), ["movie.mkv"]);
        assert_eq!(hits("files/img"), ["IMG_001.jpg"]);
        assert_eq!(hits(&format!("\"下载 files\"{SEP}*.mkv")).len(), 0);
        assert_eq!(hits("path:*files/*.mkv"), ["movie.mkv"]);
        assert_eq!(hits("path:*/*.mkv"), ["movie.mkv"]);
    }

    #[test]
    fn incomplete_input_is_an_error_not_a_panic() {
        for q in [
            "size:",
            "size:>",
            "size:<0",
            "dm:",
            "dm:2026-13",
            "ext:",
            "type:x",
            "regex:(",
        ] {
            assert!(Query::parse(q).is_err(), "{q}");
        }
        for q in [
            "!",
            "\"",
            "|",
            "||",
            "a |",
            ":",
            "：",
            "C:\\Users",
            "http://x",
        ] {
            assert!(Query::parse(q).is_ok(), "{q}");
        }
    }
}
