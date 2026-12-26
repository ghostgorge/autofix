//! 文件整理：先生成计划供用户确认，再执行，并记录日志以便撤销。
//!
//! 安全原则：
//! - 从不覆盖文件，重名时自动加 `(1)`；从不删除原文件，重复的也只是集中放到一起。
//! - 动手之前先写日志，即使中途断电也能撤销已完成的部分。
//! - 软件和代码项目只能整个移动或保持不动，绝不拆开。
//! - 聊天记录里的文件默认复制，原件留在原处，聊天窗口里仍能打开。

use crate::category::{Category, extension};
use crate::chat::{self, Verdict as ChatFile};
use crate::content;
use crate::dedup;
use crate::index::{Entry, Id, Index, NONE, NewEntry, flag, fold};
use crate::naming::{self, FileDate};
use crate::platform::{self, move_no_replace};
use crate::query::Query;
use crate::scan::{Options, Progress, read_dir, scan_tree};
use crate::software::{self, Environment, Verdict};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, TimeZone};
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

/// 自定义规则：匹配搜索条件的文件放进 `target`。
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Rule {
    pub enabled: bool,
    pub query: String,
    pub target: String,
}

/// 目标文件夹模板可用的变量。
pub const VARIABLES: &[(&str, &str)] = &[
    ("{类型}", "图片、视频、文档……"),
    (
        "{细分}",
        "Word、PDF、截图、相机照片、影视……按名称、类型和大小判断",
    ),
    (
        "{名称}",
        "同一份文件的多个版本归到一个文件夹；只有一个文件时不单独建",
    ),
    ("{大小}", "1MB以下、1-10MB、10-100MB……"),
    ("{扩展名}", "pdf、jpg……"),
    ("{年}", "修改时间；聊天文件为收到的时间"),
    ("{月}", ""),
    ("{日}", ""),
];

pub const PRESETS: &[(&str, &str)] = &[
    ("智能分类：类型 → 细分", "{类型}/{细分}"),
    ("智能归纳：类型 → 细分 → 同名归组", "{类型}/{细分}/{名称}"),
    ("类型 → 月份", "{类型}/{年}-{月}"),
    ("类型 → 大小", "{类型}/{大小}"),
    ("年 → 月", "{年}/{月}"),
    ("扩展名", "{扩展名}"),
];

/// 按名称里的关键词归类，新用户默认启用。
pub fn default_rules() -> Vec<Rule> {
    [
        ("合同|协议", "合同协议"),
        ("发票|收据|行程单|报销", "发票票据"),
        ("简历|求职", "简历"),
        ("报价|询价|订单|采购|送货单", "报价订单"),
        ("身份证|护照|营业执照|证书|毕业证|驾驶证|户口本", "证件证书"),
        ("工资|考勤|财务|对账|报表|预算", "财务报表"),
        ("会议|纪要", "会议资料"),
        ("通知|公告|公函", "通知公告"),
        ("课件|作业|试卷|教案|论文|习题", "学习资料"),
        ("方案|计划|总结|报告|汇报", "方案报告"),
    ]
    .into_iter()
    .map(|(words, folder)| Rule {
        enabled: true,
        query: format!("{words} type:文档;图片"),
        target: format!("文档/{folder}"),
    })
    .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Naming {
    #[default]
    Keep,
    /// 去掉“(1)”“副本”，没有意义的随机名改成“类型_日期”。
    Clean,
    /// 在规范名称前再加上日期。
    Dated,
}

#[derive(Clone, Debug, Default)]
pub struct Job {
    pub sources: Vec<PathBuf>,
    /// 来源是聊天软件的数据目录：只取用户文件，忽略数据库、缩略图和加密图片。
    pub chat: bool,
    pub dest: PathBuf,
    /// 没有命中任何规则的文件使用的模板；`None` 表示留在原处。
    pub template: Option<String>,
    pub rules: Vec<Rule>,
    pub recurse: bool,
    /// 复制而不是移动。
    pub copy: bool,
    pub naming: Naming,
    /// 内容相同的文件只整理一份。
    pub dedup: bool,
    /// 识别软件文件夹并整个移动。为 `None` 时软件文件夹保持不动。
    pub software: Option<Arc<Environment>>,
    /// 给分类文件夹换上对应图标。
    pub icons: bool,
    /// 名字看不出内容的文档读取开头的标题，照片读取拍摄时间。
    pub content: bool,
    /// 只规范文件名，文件留在原来的文件夹。
    pub in_place: bool,
    /// 只整理这几个文件，来源里的其他文件不动。
    pub only: Option<HashSet<PathBuf>>,
    /// 后台自动归类，记录按天合并。
    pub auto: bool,
}

#[derive(Clone, Debug)]
pub struct Move {
    pub src: PathBuf,
    /// 相对目标根目录的文件夹，用于分组显示。
    pub folder: String,
    pub dest: PathBuf,
    pub size: u64,
    pub category: Category,
    pub is_dir: bool,
    pub enabled: bool,
    /// 需要用户留意的提示。
    pub tip: Option<String>,
}

/// 保持不动的文件夹及原因。
#[derive(Clone, Debug)]
pub struct Kept {
    pub path: PathBuf,
    pub verdict: Verdict,
    pub reason: String,
    pub tip: String,
}

#[derive(Default, Debug)]
pub struct Plan {
    pub moves: Vec<Move>,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    pub copy: bool,
    pub icons: bool,
    pub kept: Vec<Kept>,
    /// 隐藏文件、快捷方式、临时文件等，不需要整理。
    pub ignored: usize,
    /// 已经在正确的位置，或目标里已有内容相同的文件。
    pub in_place: usize,
    /// 没有匹配的规则。
    pub unmatched: usize,
    /// 与其他文件内容相同，不再重复整理。
    pub duplicates: usize,
    pub duplicate_bytes: u64,
    /// 微信加密保存的聊天图片。
    pub encrypted: usize,
    /// 根据内容里的标题归类或命名的文件。
    pub by_content: usize,
    pub in_place_only: bool,
    /// 批量改名：结果必须和预览一模一样，有同名文件时不自动编号。
    pub exact: bool,
    pub auto: bool,
}

const DUPLICATE_FOLDER: &str = "重复文件";
const PORTABLE_FOLDER: &str = "程序/绿色软件";

/// 检查并拆分目标模板，保证结果一定落在目标根目录之内。
fn parse_target(target: &str) -> Result<Vec<String>> {
    let parts: Vec<String> = target
        .split(['/', '\\'])
        .map(|p| p.trim().trim_end_matches('.').trim_end().to_owned())
        .collect();
    if target.trim().is_empty() || parts.iter().any(|p| p.is_empty()) {
        bail!("目标文件夹“{target}”无效，应为类似 图片/旅行 的相对路径");
    }
    for p in &parts {
        if p.contains(['<', '>', ':', '"', '|', '?', '*']) || p.contains(char::is_control) {
            bail!("目标文件夹“{target}”含有不能用于文件夹名的字符");
        }
        let mut rest = p.clone();
        for (v, _) in VARIABLES {
            rest = rest.replace(v, "");
        }
        if rest.contains(['{', '}']) {
            let names: Vec<_> = VARIABLES.iter().map(|v| v.0).collect();
            bail!(
                "目标文件夹“{target}”里有不认识的变量，可用：{}",
                names.join(" ")
            );
        }
    }
    Ok(parts)
}

struct Facts<'a> {
    name: &'a str,
    size: u64,
    category: Category,
    date: Option<FileDate>,
    /// 归组后的主题；没有同伴时为空。
    topic: &'a str,
}

/// 代入变量。展开后为空的层级直接省略。
fn expand(parts: &[String], f: &Facts<'_>) -> Vec<String> {
    let year = f
        .date
        .map_or_else(|| "未知".into(), |d| format!("{:04}", d.year));
    let month = f
        .date
        .map_or_else(|| "未知".into(), |d| format!("{:02}", d.month));
    let day = f
        .date
        .and_then(|d| d.day)
        .map_or_else(|| "未知".into(), |d: u32| format!("{d:02}"));
    let ext = extension(f.name).map_or_else(|| "无扩展名".into(), |x| x.trim().to_lowercase());
    parts
        .iter()
        .map(|p| {
            if !p.contains('{') {
                return p.clone();
            }
            let s = p
                .replace("{类型}", f.category.label())
                .replace("{细分}", naming::subtype(f.category, f.name, f.size))
                .replace("{大小}", naming::size_tier(f.size))
                .replace("{年}", &year)
                .replace("{月}", &month)
                .replace("{日}", &day)
                .replace("{扩展名}", &ext)
                .replace("{名称}", f.topic);
            // 主题来自文件名，去掉不能出现在文件夹名首尾的字符。
            avoid_reserved(s.trim().trim_end_matches(['.', ' ', '-', '_']).to_owned())
        })
        .filter(|p| !p.is_empty())
        .collect()
}

/// `con`、`aux` 等是 Windows 保留的设备名，不能作为文件夹名。
pub(crate) fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.as_bytes()[3].is_ascii_digit())
}

fn avoid_reserved(s: String) -> String {
    if is_reserved(&s) { format!("{s}_") } else { s }
}

/// 还没下载完的文件。
pub(crate) fn is_partial(name: &str) -> bool {
    let ext = extension(name).unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "tmp"
            | "part"
            | "partial"
            | "crdownload"
            | "download"
            | "downloading"
            | "aria2"
            | "!ut"
            | "bc!"
            | "xltd"
            | "td"
            | "opdownload"
    )
}

fn should_ignore(name: &str, e: &Entry) -> bool {
    if e.flags & (flag::HIDDEN | flag::SYSTEM | flag::LINK) != 0 || name.starts_with("~$") {
        return true;
    }
    let ext = extension(name).unwrap_or("").to_ascii_lowercase();
    is_partial(name)
        || matches!(ext.as_str(), "lnk" | "url")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("thumbs.db")
}

fn in_hidden_dir(ix: &Index, e: &Entry) -> bool {
    let mut cur = e.parent;
    while cur != NONE {
        let d = ix.get(cur);
        if d.flags & flag::ROOT != 0 {
            break;
        }
        if d.flags & (flag::HIDDEN | flag::SYSTEM) != 0 {
            return true;
        }
        cur = d.parent;
    }
    false
}

/// 目标文件夹中已被占用的名字，按需读取。
#[derive(Default)]
struct Names(HashMap<PathBuf, HashSet<Vec<u8>>>);

impl Names {
    fn used(&mut self, dir: &Path) -> &mut HashSet<Vec<u8>> {
        self.0.entry(dir.to_owned()).or_insert_with(|| {
            fs::read_dir(dir)
                .map(|list| {
                    list.flatten()
                        .map(|e| fold(&e.file_name().to_string_lossy()))
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    fn claim(&mut self, dir: &Path, name: &str, is_dir: bool) -> String {
        let used = self.used(dir);
        for n in 0.. {
            let candidate = numbered(name, n, is_dir);
            if used.insert(fold(&candidate)) {
                return candidate;
            }
        }
        unreachable!()
    }
}

fn numbered(name: &str, n: u32, is_dir: bool) -> String {
    if n == 0 {
        return name.to_owned();
    }
    match extension(name) {
        Some(ext) if !is_dir => format!("{} ({n}).{ext}", &name[..name.len() - ext.len() - 1]),
        _ => format!("{name} ({n})"),
    }
}

pub(crate) fn split_name(name: &str) -> (&str, &str) {
    let ext = extension(name).unwrap_or("");
    (
        if ext.is_empty() {
            name
        } else {
            &name[..name.len() - ext.len() - 1]
        },
        ext,
    )
}

struct Candidate<'a> {
    src: PathBuf,
    name: &'a str,
    size: u64,
    category: Category,
    date: Option<FileDate>,
    /// 命中的规则或默认模板。
    target: &'a [String],
    duplicate: bool,
    /// 从内容里读到的标题。
    title: Option<String>,
    /// 归类依据的是标题而不是文件名。
    by_title: bool,
}

impl Candidate<'_> {
    fn facts<'b>(&'b self, topic: &'b str) -> Facts<'b> {
        Facts {
            name: self.name,
            size: self.size,
            category: self.category,
            date: self.date,
            topic,
        }
    }

    fn final_name(&self, naming: Naming) -> String {
        let (stem, ext) = split_name(self.name);
        if naming == Naming::Keep {
            return self.name.to_owned();
        }
        let mut stem = match &self.title {
            Some(t) if naming::is_vague(stem) => t.clone(),
            _ => naming::clean_stem(stem, self.category, self.date),
        };
        if naming == Naming::Dated
            && let Some(d) = self.date
            && !stem.contains(&d.day_text())
        {
            stem = format!("{}_{stem}", d.day_text());
        }
        if ext.is_empty() {
            stem
        } else {
            format!("{stem}.{}", ext.to_lowercase())
        }
    }
}

fn check_locations(job: &Job) -> Result<()> {
    if job.sources.is_empty() {
        bail!("请先选择要整理的文件夹");
    }
    for s in &job.sources {
        if !s.is_absolute() || !s.is_dir() {
            bail!("找不到文件夹 {}", s.display());
        }
        if let Some(reason) = platform::protected_reason(s) {
            bail!("{}：{reason}", s.display());
        }
        if !job.chat
            && let Some(root) = chat::data_root(s)
        {
            bail!(
                "{} 是聊天软件的数据目录，直接整理会损坏聊天记录。请在“来源”里选择对应的聊天账号。",
                root.display()
            );
        }
    }
    if job.in_place {
        if job.chat {
            bail!("聊天软件里的文件不能直接改名，否则聊天记录里会打不开。请选择整理到其他文件夹。");
        }
        return Ok(());
    }
    if !job.dest.is_absolute() {
        bail!("“整理到”需要填写完整路径，例如 D:\\整理好的文件");
    }
    if chat::data_root(&job.dest).is_some() {
        bail!("不能整理到聊天软件的数据目录里，请换一个位置");
    }
    // 目标可以是磁盘根目录（例如整理到 D:\），其余受保护的位置不行。
    if job.dest.parent().is_some()
        && let Some(reason) = platform::protected_reason(&job.dest)
    {
        bail!("{}：{reason}", job.dest.display());
    }
    Ok(())
}

/// 来源里遇到的特殊文件夹，扫描时不进入。
enum Special {
    App,
    Kept(Kept),
}

fn special_dir(job: &Job, dir: &Path, entries: &[NewEntry]) -> Option<Special> {
    let kept = |reason: &str, tip: &str| {
        Some(Special::Kept(Kept {
            path: dir.to_owned(),
            verdict: Verdict::Fixed,
            reason: reason.into(),
            tip: tip.into(),
        }))
    };
    if job.sources.iter().any(|s| s == dir) {
        return None;
    }
    if job.chat {
        let cache = dir
            .file_name()
            .is_some_and(|n| chat::is_cache_dir(&n.to_string_lossy()));
        return cache.then_some(Special::Kept(Kept {
            path: dir.to_owned(),
            verdict: Verdict::Fixed,
            reason: String::new(),
            tip: String::new(),
        }));
    }
    if chat::data_root(dir).is_some() {
        return kept(
            "聊天软件的数据目录",
            "请在“来源”里选择对应的聊天账号来整理。",
        );
    }
    if software::is_project(entries) {
        return kept("代码项目，拆开后无法使用", "需要时请整个文件夹一起移动。");
    }
    software::is_app_folder(entries).then_some(Special::App)
}

fn folder_size(path: &Path, progress: &Progress) -> u64 {
    let index = RwLock::new(Index::new());
    let root = index.write().add_root("/");
    let own = Progress::default();
    own.cancel.store(progress.cancel.load(Relaxed), Relaxed);
    scan_tree(&index, root, path.to_owned(), &own, &Options::default());
    index.into_inner().get(root).size
}

fn same_volume(a: &Path, b: &Path) -> bool {
    !cfg!(windows)
        || a.components()
            .next()
            .map(|c| c.as_os_str().to_ascii_lowercase())
            == b.components()
                .next()
                .map(|c| c.as_os_str().to_ascii_lowercase())
}

/// 决定一个软件文件夹是整个移动还是保持不动。
fn plan_app(job: &Job, dir: PathBuf, names: &mut Names, progress: &Progress) -> Result<Move, Kept> {
    let advice = match &job.software {
        Some(env) => software::judge(&dir, env),
        None => software::Advice {
            verdict: Verdict::Careful,
            reason: "软件文件夹".into(),
            tip: if job.in_place {
                "里面的文件互相引用，不能改名。".into()
            } else {
                "软件要整个移动，不能拆开。".into()
            },
        },
    };
    let mut kept = Kept {
        path: dir.clone(),
        verdict: advice.verdict,
        reason: advice.reason,
        tip: advice.tip,
    };
    let stay = job.copy || job.in_place;
    if job.software.is_none() || kept.verdict == Verdict::Fixed || stay {
        return Err(kept);
    }
    let folders = parse_target(PORTABLE_FOLDER).expect("内置路径有效");
    let target = folders.iter().fold(job.dest.clone(), |d, f| d.join(f));
    if platform::is_within(&target, &dir) || platform::is_within(&dir, &target) {
        kept.reason = "已经在软件文件夹里".into();
        return Err(kept);
    }
    if !same_volume(&dir, &target) {
        kept.tip = "目标在另一个磁盘。请手动复制过去，确认能正常运行后再删除原来的。".into();
        return Err(kept);
    }
    let Some(name) = dir.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return Err(kept);
    };
    let final_name = names.claim(&target, &name, true);
    Ok(Move {
        dest: target.join(final_name),
        folder: folders.join(std::path::MAIN_SEPARATOR_STR),
        size: folder_size(&dir, progress),
        category: Category::Program,
        is_dir: true,
        // 有快捷方式等引用的，提示后由用户自己决定要不要勾选。
        enabled: kept.verdict == Verdict::Movable,
        tip: Some(format!(
            "{}：{}。{}",
            kept.verdict.label(),
            kept.reason,
            kept.tip
        )),
        src: dir,
    })
}

/// 扫描来源文件夹并算出每个文件应该去哪里，不改动任何文件。
pub fn plan(job: &Job, progress: &Progress) -> Result<Plan> {
    check_locations(job)?;
    let template = job.template.as_deref().map(parse_target).transpose()?;
    let mut rules = Vec::new();
    for r in job.rules.iter().filter(|r| r.enabled) {
        let q =
            Query::parse(&r.query).map_err(|e| anyhow::anyhow!("规则“{}”有误：{e}", r.query))?;
        if q.is_empty() {
            bail!("规则的条件不能为空（目标：{}）", r.target);
        }
        rules.push((q, parse_target(&r.target)?));
    }
    if job.in_place && job.naming == Naming::Keep {
        bail!("请先选择一种命名方式");
    }
    if template.is_none() && rules.is_empty() && !job.in_place {
        bail!("请选择整理方式，或至少启用一条规则");
    }

    let mut plan = Plan {
        sources: job.sources.clone(),
        dest: if job.in_place {
            job.sources[0].clone()
        } else {
            job.dest.clone()
        },
        copy: job.copy,
        icons: job.icons && !job.in_place,
        in_place_only: job.in_place,
        auto: job.auto,
        ..Plan::default()
    };
    let mut names = Names::default();
    let ix = scan_sources(job, progress, &mut plan, &mut names)?;

    let mut ids: Vec<Id> = (0..ix.len() as Id)
        .filter(|&i| !ix.get(i).is_dir())
        .collect();
    // 顺序固定，重名时谁加编号就不会随扫描线程变化。
    ids.sort_by_cached_key(|&i| ix.path_string(i));

    let own_exe = std::env::current_exe().ok();
    let mut scratch = Vec::new();
    let mut found: Vec<(Id, PathBuf, Option<&[String]>)> = Vec::new();
    for id in ids {
        let e = ix.get(id);
        let name = ix.name(id);
        let src = ix.path(id);
        if job.only.as_ref().is_some_and(|o| !o.contains(&src)) {
            continue;
        }
        let judged = if job.chat {
            chat::judge(&src, name)
        } else {
            ChatFile::Keep
        };
        if judged == ChatFile::Encrypted {
            plan.encrypted += 1;
            continue;
        }
        // 程序和代码靠文件名互相引用，不能单独改名。
        let referenced = matches!(
            e.category(),
            Category::Code | Category::Program | Category::Other
        );
        if judged == ChatFile::Ignore
            || should_ignore(name, e)
            || in_hidden_dir(&ix, e)
            || own_exe.as_deref() == Some(&src)
            || (job.in_place && referenced)
        {
            plan.ignored += 1;
            continue;
        }
        let rule = rules
            .iter()
            .find(|(q, _)| q.matches(&ix, id, e, &mut scratch))
            .map(|(_, t)| &t[..]);
        found.push((id, src, rule));
    }

    let peeks = peek(job, &ix, &found, progress);
    if progress.cancel.load(Relaxed) {
        bail!("已取消");
    }
    let mut files = Vec::new();
    for ((id, src, rule), peeked) in found.into_iter().zip(peeks) {
        let (e, name) = (ix.get(id), ix.name(id));
        // 名字没有命中规则的，再用标题试一次。
        let by_title = match (&peeked.title, rule) {
            (Some(t), None) => {
                let shown = format!("{t}.{}", split_name(name).1);
                let folder = src.parent().unwrap_or(&src).to_string_lossy();
                rules
                    .iter()
                    .find(|(q, _)| q.matches_as(&folder, &shown, e.size, e.mtime))
                    .map(|(_, t)| &t[..])
            }
            _ => None,
        };
        let Some(target) = (if job.in_place {
            Some(&[][..])
        } else {
            rule.or(by_title).or(template.as_deref())
        }) else {
            plan.unmatched += 1;
            continue;
        };
        files.push(Candidate {
            date: if job.chat {
                chat::received(&src, e.mtime)
            } else {
                peeked.taken.or_else(|| FileDate::from_mtime(e.mtime))
            },
            src,
            name,
            size: e.size,
            category: e.category(),
            target,
            duplicate: false,
            title: peeked.title,
            by_title: by_title.is_some(),
        });
    }

    if (job.dedup || job.copy) && !job.in_place {
        drop_duplicates(job, &mut files, &mut plan, progress);
    }
    if progress.cancel.load(Relaxed) {
        bail!("已取消");
    }

    // 同一层级下主题相同的文件达到两个，才值得单独建一个文件夹。
    let topics: Vec<Option<(Vec<String>, Vec<u8>, String)>> = files
        .iter()
        .map(|f| {
            if f.duplicate || !f.target.iter().any(|t| t.contains("{名称}")) {
                return None;
            }
            let stem = split_name(f.name).0;
            let topic = naming::topic(match &f.title {
                Some(t) if naming::is_vague(stem) => t,
                _ => stem,
            })?;
            Some((expand(f.target, &f.facts("")), fold(&topic), topic))
        })
        .collect();
    let mut sizes: HashMap<(&[String], &[u8]), (usize, &str)> = HashMap::new();
    for (folders, key, topic) in topics.iter().flatten() {
        sizes.entry((folders, key)).or_insert((0, topic)).0 += 1;
    }

    for (f, topic) in files.iter().zip(&topics) {
        // 上次已经建好的归组文件夹，之后即使只来一个新版本也放进去。
        let exists = |t: &str| {
            let dir = expand(f.target, &f.facts(t));
            dir.iter().fold(job.dest.clone(), |d, x| d.join(x)).is_dir()
        };
        let topic = topic
            .as_ref()
            .and_then(|(folders, key, _)| sizes.get(&(&folders[..], &key[..])))
            .filter(|(n, t)| *n > 1 || exists(t))
            .map_or("", |(_, t)| *t);
        let folders = if f.duplicate {
            vec![DUPLICATE_FOLDER.to_owned()]
        } else {
            expand(f.target, &f.facts(topic))
        };
        let mut name = f.final_name(job.naming);
        let (dir, folder) = if job.in_place {
            let Some(dir) = f.src.parent() else { continue };
            // 只差大小写时不值得改名。
            if fold(&name) == fold(f.name) {
                plan.in_place += 1;
                continue;
            }
            (dir.to_owned(), shown_folder(&job.sources, dir))
        } else {
            let dir = folders.iter().fold(job.dest.clone(), |d, x| d.join(x));
            if f.src.parent().is_some_and(|p| platform::is_within(p, &dir)) {
                plan.in_place += 1;
                continue;
            }
            (dir, folders.join(std::path::MAIN_SEPARATOR_STR))
        };
        // 名字相同而内容不同的，用日期区分比 (1)、(2) 更清楚。
        if job.naming != Naming::Keep
            && let Some(d) = f.date.map(|d| d.day_text())
            && !name.contains(&d)
            && names.used(&dir).contains(&fold(&name))
        {
            let (stem, ext) = split_name(&name);
            name = if ext.is_empty() {
                format!("{stem}_{d}")
            } else {
                format!("{stem}_{d}.{ext}")
            };
        }
        let name = names.claim(&dir, &name, false);
        let renamed = job.naming != Naming::Keep && naming::is_vague(split_name(f.name).0);
        let by_content = f.title.as_ref().filter(|_| f.by_title || renamed);
        plan.by_content += by_content.is_some() as usize;
        plan.moves.push(Move {
            dest: dir.join(name),
            folder,
            src: f.src.clone(),
            size: f.size,
            category: f.category,
            is_dir: false,
            enabled: true,
            tip: if f.duplicate {
                Some("与另一个文件内容完全相同，确认后可以自行删除。".into())
            } else {
                by_content.map(|t| format!("根据内容判断，文件里的标题是“{t}”。"))
            },
        });
    }
    plan.moves
        .sort_by(|a, b| a.folder.cmp(&b.folder).then_with(|| a.dest.cmp(&b.dest)));
    plan.kept.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(plan)
}

/// 从文件内容里读到的信息。
#[derive(Default)]
struct Peek {
    title: Option<String>,
    taken: Option<FileDate>,
}

/// 只读取有必要读的文件：名字没有命中规则或看不出内容的文档，以及照片。
fn peek(
    job: &Job,
    ix: &Index,
    files: &[(Id, PathBuf, Option<&[String]>)],
    progress: &Progress,
) -> Vec<Peek> {
    files
        .par_iter()
        .map(|(id, path, rule)| {
            let (e, name) = (ix.get(*id), ix.name(*id));
            let mut out = Peek::default();
            // 仅在云端的文件一读取就会触发下载。
            if !job.content || e.flags & flag::NOSPACE != 0 || progress.cancel.load(Relaxed) {
                return out;
            }
            let vague = || job.naming != Naming::Keep && naming::is_vague(split_name(name).0);
            if content::is_readable(name) {
                if (rule.is_none() && !job.in_place) || vague() {
                    out.title = content::title(path);
                }
            } else if !job.chat && content::has_taken_date(name) {
                out.taken = content::taken(path);
            }
            out
        })
        .collect()
}

/// 原地改名时用来分组显示的文件夹，从来源文件夹的名字开始。
fn shown_folder(sources: &[PathBuf], dir: &Path) -> String {
    let base = sources
        .iter()
        .find(|s| dir.starts_with(s))
        .and_then(|s| s.parent());
    let rel = base.and_then(|b| dir.strip_prefix(b).ok()).unwrap_or(dir);
    rel.to_string_lossy().into_owned()
}

fn scan_sources(
    job: &Job,
    progress: &Progress,
    plan: &mut Plan,
    names: &mut Names,
) -> Result<Index> {
    let apps = Mutex::new(Vec::new());
    let kept = Mutex::new(Vec::new());
    let index = RwLock::new(Index::new());
    for source in &job.sources {
        let text = source.to_str().context("文件夹路径含有无法识别的字符")?;
        let root = index.write().add_root(text);
        let keep_dir = |dir: &Path, entries: &[NewEntry]| match special_dir(job, dir, entries) {
            None => true,
            Some(Special::App) => {
                apps.lock().push(dir.to_owned());
                false
            }
            Some(Special::Kept(k)) => {
                kept.lock().push(k);
                false
            }
        };
        let opts = Options {
            recurse: job.recurse || job.chat,
            keep_dir: Some(&keep_dir),
        };
        if !scan_tree(&index, root, source.clone(), progress, &opts) {
            bail!("已取消");
        }
        let ix = index.read();
        if progress.unreadable.load(Relaxed) > 0 && ix.get(root).first_child == NONE {
            bail!("无法读取 {}，可能没有权限", source.display());
        }
        // 不进入子文件夹时，仍要认出直接放在这里的软件文件夹。
        if !opts.recurse {
            for c in ix.children(root) {
                let e = ix.get(c);
                if e.flags & (flag::DIR | flag::LINK | flag::HIDDEN | flag::SYSTEM) == flag::DIR {
                    let dir = ix.path(c);
                    if let Ok(list) = read_dir(&dir) {
                        keep_dir(&dir, &list);
                    }
                }
            }
        }
    }
    plan.kept.extend(
        kept.into_inner()
            .into_iter()
            .filter(|k| !k.reason.is_empty()),
    );
    let mut apps = apps.into_inner();
    apps.sort();
    for dir in apps {
        match plan_app(job, dir, names, progress) {
            Ok(m) => plan.moves.push(m),
            Err(k) => plan.kept.push(k),
        }
    }
    Ok(index.into_inner())
}

/// 一个文件夹里可以改名的文件或文件夹。
pub(crate) struct Renamable {
    pub paths: Vec<PathBuf>,
    pub kept: Vec<Kept>,
    pub ignored: usize,
}

/// 供批量改名使用：不进入软件、代码和聊天软件的文件夹，也不碰隐藏文件。
pub(crate) fn renamable(job: &Job, folders: bool, progress: &Progress) -> Result<Renamable> {
    check_locations(job)?;
    let mut plan = Plan::default();
    let ix = scan_sources(job, progress, &mut plan, &mut Names::default())?;
    let kept: HashSet<PathBuf> = plan.kept.iter().map(|k| k.path.clone()).collect();
    let mut out = Renamable {
        paths: Vec::new(),
        kept: std::mem::take(&mut plan.kept),
        ignored: 0,
    };
    for id in 0..ix.len() as Id {
        let e = ix.get(id);
        if e.is_dir() != folders || e.flags & flag::ROOT != 0 {
            continue;
        }
        let path = ix.path(id);
        if folders && kept.contains(&path) {
            continue;
        }
        if should_ignore(ix.name(id), e) || in_hidden_dir(&ix, e) {
            out.ignored += 1;
        } else {
            out.paths.push(path);
        }
    }
    Ok(out)
}

/// 找出内容重复的文件。每组留下名字最像原件的一份；目标里已经有的则一份都不需要。
fn drop_duplicates(
    job: &Job,
    files: &mut Vec<Candidate<'_>>,
    plan: &mut Plan,
    progress: &Progress,
) {
    let own: HashSet<&Path> = files.iter().map(|f| f.src.as_path()).collect();
    let mut all: Vec<(PathBuf, u64)> = files.iter().map(|f| (f.src.clone(), f.size)).collect();
    if job.dest.is_dir() {
        let sizes: HashSet<u64> = files.iter().map(|f| f.size).collect();
        let index = RwLock::new(Index::new());
        let root = index.write().add_root(&job.dest.to_string_lossy());
        let skip_chat = |d: &Path, _: &[NewEntry]| chat::data_root(d).is_none();
        let opts = Options {
            recurse: true,
            keep_dir: Some(&skip_chat),
        };
        scan_tree(&index, root, job.dest.clone(), progress, &opts);
        let ix = index.into_inner();
        for id in 0..ix.len() as Id {
            let e = ix.get(id);
            // 仅在云端的文件一读取就会触发下载，不参与比较。
            if !e.is_dir() && e.flags & flag::NOSPACE == 0 && sizes.contains(&e.size) {
                let path = ix.path(id);
                if !own.contains(path.as_path()) {
                    all.push((path, e.size));
                }
            }
        }
    }
    let mut already = HashSet::new();
    let mut duplicate = HashSet::new();
    for group in dedup::groups(&all, progress) {
        let (mine, existing): (Vec<usize>, Vec<usize>) =
            group.into_iter().partition(|&i| i < files.len());
        if !existing.is_empty() {
            already.extend(mine);
        } else if job.dedup {
            let best = mine.iter().copied().min_by_key(|&i| {
                let f = &files[i];
                let (stem, _) = split_name(f.name);
                let marked = naming::clean_stem(stem, f.category, None) != stem;
                (naming::is_random(stem), marked, f.name.len(), i)
            });
            duplicate.extend(mine.into_iter().filter(|i| Some(*i) != best));
        }
    }
    let mut i = 0;
    files.retain_mut(|f| {
        let (have, dup) = (already.contains(&i), duplicate.contains(&i));
        i += 1;
        if dup || (have && !job.copy) {
            plan.duplicates += 1;
            plan.duplicate_bytes += f.size;
            // 移动时把多余的集中起来由用户处理；复制时原件本来就在，不必再复制一份。
            f.duplicate = true;
            return !job.copy && job.dedup;
        }
        if have {
            plan.in_place += 1;
        }
        !have
    });
}

/// 把指定的软件和安装包收进 `dest` 下的对应文件夹，用于软件页。
pub fn plan_software(items: &[software::Item], dest: &Path) -> Result<Plan> {
    let mut plan = Plan {
        dest: dest.to_owned(),
        icons: true,
        ..Plan::default()
    };
    check_software_dest(dest)?;
    let mut names = Names::default();
    for it in items {
        let Some(src) = &it.path else { continue };
        let is_dir = it.kind == software::Kind::Portable;
        let target = dest.join(it.kind.label());
        let mut keep = |reason: String, tip: String| {
            plan.kept.push(Kept {
                path: src.clone(),
                verdict: it.advice.verdict,
                reason,
                tip,
            });
        };
        if it.advice.verdict == Verdict::Fixed || it.kind == software::Kind::Installed {
            keep(it.advice.reason.clone(), it.advice.tip.clone());
        } else if src
            .parent()
            .is_some_and(|p| platform::is_within(p, &target))
        {
            plan.in_place += 1;
        } else if platform::is_within(&target, src) {
            keep("目标在它自己里面".into(), "请换一个目标位置。".into());
        } else if is_dir && !same_volume(src, dest) {
            keep(
                "目标在另一个磁盘".into(),
                "请手动复制过去，确认能正常运行后再删除原来的。".into(),
            );
        } else if let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) {
            let name = names.claim(&target, &name, is_dir);
            plan.moves.push(Move {
                src: src.clone(),
                folder: it.kind.label().into(),
                dest: target.join(name),
                size: it.size,
                category: Category::Program,
                is_dir,
                enabled: true,
                tip: Some(format!(
                    "{}：{}。{}",
                    it.advice.verdict.label(),
                    it.advice.reason,
                    it.advice.tip
                )),
            });
        }
    }
    plan.moves
        .sort_by(|a, b| a.folder.cmp(&b.folder).then_with(|| a.dest.cmp(&b.dest)));
    Ok(plan)
}

fn check_software_dest(dest: &Path) -> Result<()> {
    if !dest.is_absolute() {
        bail!("请填写完整的目标路径，例如 D:\\软件");
    }
    if dest.parent().is_some()
        && let Some(reason) = platform::protected_reason(dest)
    {
        bail!("{}：{reason}", dest.display());
    }
    Ok(())
}

// ---- 执行与撤销 ----

#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum Log {
    Start {
        time: i64,
        sources: Vec<PathBuf>,
        dest: PathBuf,
        /// 只改了文件名。
        #[serde(default)]
        renamed: bool,
        /// 后台自动归类。
        #[serde(default)]
        auto: bool,
    },
    Mkdir(PathBuf),
    /// 给这个文件夹换过图标。
    Icon(PathBuf),
    Move {
        from: PathBuf,
        to: PathBuf,
    },
    Copy {
        from: PathBuf,
        to: PathBuf,
    },
    /// 上一条移动或复制没有成功。
    Failed,
}

#[derive(Default, Debug)]
pub struct Outcome {
    pub moved: usize,
    pub bytes: u64,
    pub failed: Vec<(PathBuf, String)>,
    pub cancelled: bool,
}

/// 今天已有的记录可以接着写。
fn continues(journal: &Path, plan: &Plan) -> bool {
    // 断电留下的半行后面不能再写。
    let whole = fs::read(journal).is_ok_and(|d| d.ends_with(b"\n"));
    let same = |r: Record| r.session.dest == plan.dest && r.session.sources == plan.sources;
    whole && read_journal(journal).is_ok_and(same)
}

pub(crate) struct Journal {
    file: File,
    path: PathBuf,
    /// 这次新建的，否则是接着写今天的记录。
    fresh: bool,
}

impl Journal {
    fn create(dir: &Path, plan: &Plan) -> Result<Journal> {
        fs::create_dir_all(dir)?;
        let now = Local::now();
        let stamp = if plan.auto {
            now.format("%Y%m%d-auto")
        } else {
            now.format("%Y%m%d-%H%M%S")
        };
        for n in 0..1000 {
            let path = dir.join(format!("{stamp}-{n:03}.jsonl"));
            // 一天的合并成一条记录，不然每下载一个文件就多一条。
            if plan.auto && continues(&path, plan) {
                let file = fs::OpenOptions::new().append(true).open(&path)?;
                let fresh = false;
                return Ok(Journal { file, path, fresh });
            }
            match File::create_new(&path) {
                Ok(file) => {
                    let fresh = true;
                    let mut j = Journal { file, path, fresh };
                    j.write(&Log::Start {
                        time: now.timestamp(),
                        sources: plan.sources.clone(),
                        dest: plan.dest.clone(),
                        renamed: plan.in_place_only,
                        auto: plan.auto,
                    })?;
                    return Ok(j);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("无法创建整理记录"),
            }
        }
        bail!("无法创建整理记录")
    }

    pub(crate) fn write(&mut self, line: &Log) -> Result<()> {
        let mut text = serde_json::to_string(line)?;
        text.push('\n');
        self.file
            .write_all(text.as_bytes())
            .context("无法写入整理记录")
    }

    /// 创建文件夹并记下新建了哪些，撤销时可以清理。
    fn create_dirs(&mut self, dir: &Path) -> Result<()> {
        let missing: Vec<&Path> = dir.ancestors().take_while(|d| !d.exists()).collect();
        for d in missing.into_iter().rev() {
            self.write(&Log::Mkdir(d.to_owned()))?;
            match fs::create_dir(d) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }
}

pub fn execute(plan: &Plan, progress: &Progress, history: &Path) -> Result<Outcome> {
    let mut journal = Journal::create(history, plan)?;
    let mut out = Outcome::default();
    if plan.exact {
        out = crate::rename::execute(plan, progress, &mut journal)?;
    }
    let moves = plan.moves.iter().filter(|m| m.enabled && !plan.exact);
    for m in moves {
        if progress.cancel.load(Relaxed) {
            out.cancelled = true;
            break;
        }
        match place(&mut journal, m, plan.copy) {
            Ok(()) => {
                out.moved += 1;
                out.bytes += m.size;
            }
            Err(e) => out.failed.push((m.src.clone(), explain(&e))),
        }
        progress.items.fetch_add(1, Relaxed);
    }
    if plan.icons && out.moved > 0 {
        add_icons(&mut journal, plan)?;
    }
    if out.moved == 0 && journal.fresh {
        let path = journal.path.clone();
        drop(journal);
        undo(&path)?;
    }
    Ok(out)
}

/// 给第一层的分类文件夹换上对应图标，在资源管理器里一眼就能认出来。
fn add_icons(journal: &mut Journal, plan: &Plan) -> Result<()> {
    let mut done = HashSet::new();
    for m in plan.moves.iter().filter(|m| m.enabled) {
        let Some(first) = Path::new(&m.folder).iter().next().and_then(|f| f.to_str()) else {
            continue;
        };
        let Some(cat) = Category::ALL.into_iter().find(|c| c.label() == first) else {
            continue;
        };
        if done.insert(first) {
            let dir = plan.dest.join(first);
            if dir.is_dir() && platform::set_folder_icon(&dir, cat) {
                journal.write(&Log::Icon(dir))?;
            }
        }
    }
    Ok(())
}

fn place(journal: &mut Journal, m: &Move, copy: bool) -> Result<()> {
    let dir = m.dest.parent().context("目标路径无效")?;
    let name = m
        .dest
        .file_name()
        .and_then(|n| n.to_str())
        .context("文件名含有无法识别的字符")?;
    journal.create_dirs(dir)?;
    // 预览之后可能又出现了同名文件，继续往后找空闲的编号。
    for n in 0..1000 {
        let to = dir.join(numbered(name, n, m.is_dir));
        let from = m.src.clone();
        let result = if copy {
            journal.write(&Log::Copy {
                from,
                to: to.clone(),
            })?;
            copy_no_replace(&m.src, &to)
        } else {
            journal.write(&Log::Move {
                from,
                to: to.clone(),
            })?;
            move_no_replace(&m.src, &to)
        };
        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                journal.write(&Log::Failed)?;
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e.into());
                }
            }
        }
    }
    bail!("目标文件夹里同名文件过多")
}

/// 先复制到临时文件，核对大小后再改成正式名字，保证看到的一定是完整的文件。
fn copy_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    if to.try_exists()? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let tmp = to.with_file_name(format!(".autofix-{}.tmp", std::process::id()));
    let result = (|| {
        let meta = fs::metadata(from)?;
        fs::copy(from, &tmp)?;
        let copied = fs::metadata(&tmp)?;
        if copied.len() != meta.len() {
            return Err(io::Error::other("复制不完整"));
        }
        // 只读文件不能设置时间，先去掉只读属性。
        let mut perm = copied.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            fs::set_permissions(&tmp, perm)?;
        }
        let modified = fs::FileTimes::new().set_modified(meta.modified()?);
        fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .set_times(modified)?;
        move_no_replace(&tmp, to)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// 复制出来的文件没有被改动过，并且原件还在。
fn copy_is_redundant(from: &Path, to: &Path) -> bool {
    let (Ok(a), Ok(b)) = (fs::metadata(from), fs::metadata(to)) else {
        return false;
    };
    a.is_file()
        && b.is_file()
        && a.len() == b.len()
        && matches!((a.modified(), b.modified()), (Ok(x), Ok(y)) if x == y)
}

/// 文件被占用时的说明。
pub const IN_USE: &str = "正被其他程序使用";

pub(crate) fn explain(e: &anyhow::Error) -> String {
    let Some(io) = e.downcast_ref::<io::Error>() else {
        return e.to_string();
    };
    // 32 和 33 是 Windows 的“文件被占用”。
    match (io.kind(), io.raw_os_error()) {
        (_, Some(32 | 33)) if cfg!(windows) => IN_USE.into(),
        (io::ErrorKind::NotFound, _) => "文件已不存在".into(),
        (io::ErrorKind::PermissionDenied, _) => "没有权限".into(),
        (io::ErrorKind::StorageFull, _) => "目标磁盘空间不足".into(),
        _ => io.to_string(),
    }
}

/// 一次可以撤销的整理。
#[derive(Clone, Debug)]
pub struct Session {
    pub journal: PathBuf,
    pub time: DateTime<Local>,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    pub moved: usize,
    pub copy: bool,
    pub renamed: bool,
    pub auto: bool,
}

struct Record {
    session: Session,
    /// (原位置, 新位置, 是否为复制)
    moves: Vec<(PathBuf, PathBuf, bool)>,
    created: Vec<PathBuf>,
    icons: Vec<PathBuf>,
}

fn read_journal(path: &Path) -> Result<Record> {
    let mut session = None;
    let (mut moves, mut created, mut icons) = (Vec::new(), Vec::new(), Vec::new());
    for line in io::BufReader::new(File::open(path)?).lines() {
        // 断电可能留下半行，之前的内容仍然有效。
        let Ok(entry) = serde_json::from_str::<Log>(&line?) else {
            break;
        };
        match entry {
            Log::Start {
                time,
                sources,
                dest,
                renamed,
                auto,
            } => {
                session = Some(Session {
                    journal: path.to_owned(),
                    time: Local
                        .timestamp_opt(time, 0)
                        .earliest()
                        .context("时间无效")?,
                    sources,
                    dest,
                    moved: 0,
                    copy: false,
                    renamed,
                    auto,
                });
            }
            Log::Mkdir(d) => created.push(d),
            Log::Icon(d) => icons.push(d),
            Log::Move { from, to } => moves.push((from, to, false)),
            Log::Copy { from, to } => moves.push((from, to, true)),
            Log::Failed => {
                moves.pop();
            }
        }
    }
    let mut session = session.context("整理记录损坏")?;
    session.moved = moves.len();
    session.copy = moves.iter().any(|m| m.2);
    Ok(Record {
        session,
        moves,
        created,
        icons,
    })
}

/// 可撤销的整理记录，最近的在前。
pub fn sessions(history: &Path) -> Vec<Session> {
    let mut list: Vec<Session> = fs::read_dir(history)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| read_journal(&p).ok())
        .map(|r| r.session)
        .filter(|s| s.moved > 0)
        .collect();
    // 自动归类的记录会接着写，按最后一次写入排。
    let time = |s: &Session| fs::metadata(&s.journal).and_then(|m| m.modified()).ok();
    list.sort_by_cached_key(|s| std::cmp::Reverse((time(s), s.journal.clone())));
    list
}

#[derive(Default, Debug)]
pub struct Undone {
    pub restored: usize,
    /// 整理之后又被移走或删除，无从恢复。
    pub missing: usize,
    /// 复制件已被修改，或原件已不在，因此保留。
    pub kept: usize,
    /// 原位置已有同名文件等原因没有恢复，记录会保留以便重试。
    pub failed: Vec<(PathBuf, String)>,
    /// 恢复到原处的文件。
    pub paths: Vec<PathBuf>,
}

pub fn undo(journal: &Path) -> Result<Undone> {
    let record = read_journal(journal)?;
    let mut out = Undone::default();
    let mut remaining = Vec::new();
    for (from, to, copied) in record.moves.iter().rev() {
        if !to.exists() {
            out.missing += 1;
            continue;
        }
        if *copied {
            // 原件不在了，或复制件已被编辑过，就把它留下。
            if copy_is_redundant(from, to) && fs::remove_file(to).is_ok() {
                out.restored += 1;
            } else {
                out.kept += 1;
            }
            continue;
        }
        let result = from
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| move_no_replace(to, from));
        match result {
            Ok(()) => {
                out.restored += 1;
                out.paths.push(from.clone());
            }
            Err(e) => {
                let why = if e.kind() == io::ErrorKind::AlreadyExists {
                    "原位置已有同名文件".into()
                } else {
                    explain(&e.into())
                };
                out.failed.push((to.clone(), why));
                remaining.push((from.clone(), to.clone()));
            }
        }
    }
    if remaining.is_empty() {
        for d in &record.icons {
            platform::clear_folder_icon(d);
        }
    }
    for d in record.created.iter().rev() {
        // 只会删掉空文件夹，里面还有东西时系统会拒绝。
        let _ = fs::remove_dir(d);
    }
    if remaining.is_empty() {
        fs::remove_file(journal)?;
    } else {
        remaining.reverse();
        let s = &record.session;
        let mut lines = vec![Log::Start {
            time: s.time.timestamp(),
            sources: s.sources.clone(),
            dest: s.dest.clone(),
            renamed: s.renamed,
            auto: s.auto,
        }];
        lines.extend(record.created.into_iter().map(Log::Mkdir));
        lines.extend(record.icons.into_iter().map(Log::Icon));
        lines.extend(
            remaining
                .into_iter()
                .map(|(from, to)| Log::Move { from, to }),
        );
        crate::config::write_atomic(journal, |w| {
            for l in &lines {
                serde_json::to_writer(&mut *w, l)?;
                w.write_all(b"\n")?;
            }
            Ok(())
        })?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    fn setup(files: &[&str]) -> TempDir {
        let t = tempfile::tempdir().unwrap();
        for f in files {
            let p = t.path().join("src").join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, f).unwrap();
            // 2024-05-06，避免依赖当前日期。
            let when = Local.with_ymd_and_hms(2024, 5, 6, 12, 0, 0).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&p).unwrap();
            file.set_modified(when.into()).unwrap();
        }
        t
    }

    fn job(t: &TempDir, template: Option<&str>, recurse: bool) -> Job {
        let source = t.path().join("src");
        Job {
            dest: source.clone(),
            sources: vec![source],
            template: template.map(Into::into),
            recurse,
            ..Job::default()
        }
    }

    fn tree(t: &TempDir) -> BTreeMap<String, String> {
        fn walk(base: &Path, d: &Path, out: &mut BTreeMap<String, String>) {
            for e in fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                if p.is_dir() {
                    out.insert(format!("{rel}/"), String::new());
                    walk(base, &p, out);
                } else {
                    out.insert(rel, fs::read_to_string(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&t.path().join("src"), &t.path().join("src"), &mut out);
        out
    }

    fn run(t: &TempDir, j: &Job) -> Outcome {
        let p = plan(j, &Progress::default()).unwrap();
        execute(&p, &Progress::default(), &t.path().join("history")).unwrap()
    }

    #[test]
    fn by_type_then_undo_restores_everything() {
        let t = setup(&[
            "a.jpg",
            "b.PDF",
            "c.mp4",
            "快捷.lnk",
            "未完成.crdownload",
            "keep/x.jpg",
        ]);
        let before = tree(&t);
        let out = run(&t, &job(&t, Some("{类型}"), false));
        assert_eq!((out.moved, out.failed.len()), (3, 0));
        let after = tree(&t);
        for f in [
            "图片/a.jpg",
            "文档/b.PDF",
            "视频/c.mp4",
            "快捷.lnk",
            "未完成.crdownload",
            "keep/x.jpg",
        ] {
            assert!(after.contains_key(f), "{f}");
        }
        // 再整理一次应当无事可做。
        assert!(
            plan(&job(&t, Some("{类型}"), true), &Progress::default())
                .unwrap()
                .moves
                .iter()
                .all(|m| m.src.ends_with("keep/x.jpg"))
        );

        let history = sessions(&t.path().join("history"));
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].moved, 3);
        let u = undo(&history[0].journal).unwrap();
        assert_eq!((u.restored, u.missing, u.failed.len()), (3, 0, 0));
        assert_eq!(tree(&t), before);
        assert!(sessions(&t.path().join("history")).is_empty());
    }

    #[test]
    fn name_clashes_never_lose_a_file() {
        let t = setup(&["a.jpg", "one/a.jpg", "two/A.jpg", "图片/a.jpg"]);
        let out = run(&t, &job(&t, Some("{类型}"), true));
        assert_eq!(out.moved, 3);
        let after = tree(&t);
        let mut contents: Vec<_> = after
            .iter()
            .filter(|(k, _)| !k.ends_with('/'))
            .map(|(_, v)| v.as_str())
            .collect();
        contents.sort();
        assert_eq!(contents, ["a.jpg", "one/a.jpg", "two/A.jpg", "图片/a.jpg"]);
        assert_eq!(after["图片/a.jpg"], "图片/a.jpg");
        assert!(after.contains_key("图片/a (1).jpg"));
    }

    #[test]
    fn clash_appearing_after_preview() {
        let t = setup(&["a.jpg"]);
        let p = plan(&job(&t, Some("{类型}"), false), &Progress::default()).unwrap();
        fs::create_dir(t.path().join("src/图片")).unwrap();
        fs::write(t.path().join("src/图片/a.jpg"), "late").unwrap();
        let out = execute(&p, &Progress::default(), &t.path().join("history")).unwrap();
        assert_eq!(out.moved, 1);
        assert_eq!(tree(&t)["图片/a.jpg"], "late");
        assert_eq!(tree(&t)["图片/a (1).jpg"], "a.jpg");
        // 撤销只动自己移过的文件。
        undo(&sessions(&t.path().join("history"))[0].journal).unwrap();
        assert_eq!(tree(&t)["图片/a.jpg"], "late");
        assert_eq!(tree(&t)["a.jpg"], "a.jpg");
    }

    #[test]
    fn rules_come_first_and_templates_expand() {
        let t = setup(&["发票1.pdf", "b.pdf", "c.jpg", "noext"]);
        let mut j = job(&t, Some("{类型}/{年}-{月}"), false);
        j.rules.push(Rule {
            enabled: true,
            query: "发票 ext:pdf".into(),
            target: "财务\\{年}".into(),
        });
        j.rules.push(Rule {
            enabled: false,
            query: "ext:jpg".into(),
            target: "x".into(),
        });
        run(&t, &j);
        let after = tree(&t);
        for f in [
            "财务/2024/发票1.pdf",
            "文档/2024-05/b.pdf",
            "图片/2024-05/c.jpg",
            "其他/2024-05/noext",
        ] {
            assert!(after.contains_key(f), "{f}: {after:?}");
        }
        let t = setup(&["a.jpg", "b.txt"]);
        let mut j = job(&t, None, false);
        j.rules.push(Rule {
            enabled: true,
            query: "ext:jpg".into(),
            target: "P".into(),
        });
        let p = plan(&j, &Progress::default()).unwrap();
        assert_eq!((p.moves.len(), p.unmatched), (1, 1));
    }

    #[test]
    fn software_moves_as_a_whole_or_not_at_all() {
        let files = [
            "free/run.exe",
            "free/core.dll",
            "free/data/x.jpg",
            "used/used.exe",
            "used/a.dll",
            "installed/i.exe",
            "installed/a.dll",
            "proj/package.json",
            "proj/logo.png",
            "pics/a.jpg",
        ];
        for recurse in [false, true] {
            let t = setup(&files);
            let src = t.path().join("src");
            let mut j = job(&t, Some("{类型}"), recurse);
            // 没有环境信息时全部保持不动。
            let p = plan(&j, &Progress::default()).unwrap();
            assert_eq!((p.moves.len(), p.kept.len()), (recurse as usize, 4));

            j.software = Some(Arc::new(Environment {
                registered: vec![software::Registered {
                    name: "X".into(),
                    location: Some(src.join("installed")),
                    ..Default::default()
                }],
                shortcuts: vec![software::Shortcut {
                    name: "U".into(),
                    target: src.join("used/used.exe"),
                    file: src.join("U.lnk"),
                }],
                ..Default::default()
            }));
            let before = tree(&t);
            let p = plan(&j, &Progress::default()).unwrap();
            assert_eq!(p.kept.len(), 2);
            let apps: Vec<_> = p.moves.iter().filter(|m| m.is_dir).collect();
            assert_eq!(apps.len(), 2);
            assert!(
                apps.iter()
                    .all(|m| m.enabled == m.src.ends_with("free") && m.tip.is_some())
            );
            let out = execute(&p, &Progress::default(), &t.path().join("history")).unwrap();
            assert_eq!(out.moved, 1 + recurse as usize, "{:?}", out.failed);
            let after = tree(&t);
            assert!(after.contains_key("程序/绿色软件/free/data/x.jpg"));
            assert!(after.contains_key("used/used.exe") && after.contains_key("installed/i.exe"));
            undo(&sessions(&t.path().join("history"))[0].journal).unwrap();
            assert_eq!(tree(&t), before);
        }
    }

    #[test]
    fn chat_files_are_copied_grouped_and_deduplicated() {
        let t = tempfile::tempdir().unwrap();
        let account = t.path().join("xwechat_files/wxid_1/msg");
        let put = |rel: &str, data: &str| {
            let p = account.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        };
        put("file/2024-05/采购清单.xlsx", "v1");
        put("file/2024-06/采购清单(1).xlsx", "v1");
        put("file/2024-06/采购清单V2.xlsx", "v2");
        put("file/2024-06/租房合同(2).pdf", "contract");
        put("file/2024-07/手册.pdf", "manual");
        put("file/2024-08/手册(1).pdf", "another manual");
        put(
            "video/2024-05/5f4dcc3b5aa765d61d8327deb882cf99.mp4",
            "movie",
        );
        put(
            "video/2024-05/5f4dcc3b5aa765d61d8327deb882cf99.jpg",
            "cover",
        );
        put("attach/9e107d9d372bb682/2024-05/Img/ab.dat", "secret");
        put(
            "attach/9e107d9d372bb682/2024-05/Rec/77aa/F/0/说明.txt",
            "note",
        );
        let accounts = chat::accounts(&[t.path().join("xwechat_files")]);
        let dest = t.path().join("src");
        let job = Job {
            sources: accounts[0].dirs.clone(),
            chat: true,
            dest: dest.clone(),
            template: Some("{类型}/{细分}/{名称}".into()),
            rules: vec![Rule {
                enabled: true,
                query: "合同|协议 type:文档".into(),
                target: "文档/合同协议".into(),
            }],
            copy: true,
            naming: Naming::Clean,
            dedup: true,
            ..Job::default()
        };
        let p = plan(&job, &Progress::default()).unwrap();
        assert_eq!((p.duplicates, p.encrypted, p.ignored), (1, 1, 1));
        let out = execute(&p, &Progress::default(), &t.path().join("history")).unwrap();
        assert_eq!((out.moved, out.failed.len()), (7, 0), "{:?}", out.failed);
        let files: Vec<_> = tree(&t).into_keys().filter(|k| !k.ends_with('/')).collect();
        assert_eq!(
            files,
            [
                "文档/Excel/采购清单/采购清单.xlsx",
                "文档/Excel/采购清单/采购清单V2.xlsx",
                "文档/PDF/手册/手册.pdf",
                "文档/PDF/手册/手册_2024-08.pdf",
                "文档/合同协议/租房合同.pdf",
                "文档/文本/说明.txt",
                "视频/短视频/视频_2024-05.mp4",
            ]
        );
        // 原件都还在。
        assert!(account.join("file/2024-06/采购清单(1).xlsx").exists());

        // 之后再整理，只复制新收到的，新版本仍放进原来的归组。
        put("file/2024-08/新文件.docx", "new");
        put("file/2024-08/采购清单-最终版.xlsx", "v3");
        let p = plan(&job, &Progress::default()).unwrap();
        let new: Vec<_> = p
            .moves
            .iter()
            .map(|m| m.dest.strip_prefix(&dest).unwrap())
            .collect();
        assert_eq!(
            new,
            [
                Path::new("文档/Excel/采购清单/采购清单-最终版.xlsx"),
                Path::new("文档/Word/新文件.docx"),
            ]
        );

        // 撤销时保留已经编辑过的复制件。
        fs::write(dest.join("文档/PDF/手册/手册.pdf"), "edited").unwrap();
        let u = undo(&sessions(&t.path().join("history"))[0].journal).unwrap();
        assert_eq!((u.restored, u.kept), (6, 1));
        let left: Vec<_> = tree(&t).into_keys().filter(|k| !k.ends_with('/')).collect();
        assert_eq!(left, ["文档/PDF/手册/手册.pdf"]);

        // 把数据目录当普通文件夹整理会损坏聊天记录，必须拒绝。
        let wrong = Job {
            chat: false,
            sources: vec![account.clone()],
            ..job.clone()
        };
        assert!(plan(&wrong, &Progress::default()).is_err());
        let above = Job {
            chat: false,
            sources: vec![t.path().into()],
            recurse: true,
            ..job
        };
        let p = plan(&above, &Progress::default()).unwrap();
        assert!(p.moves.iter().all(|m| chat::data_root(&m.src).is_none()));
        assert_eq!(p.kept.len(), 1);
    }

    #[test]
    fn moved_duplicates_are_collected_not_deleted() {
        let t = setup(&["x"]);
        let src = t.path().join("src");
        for (n, d) in [
            ("照片.jpg", "same"),
            ("照片(1).jpg", "same"),
            ("别的.jpg", "diff"),
        ] {
            fs::write(src.join(n), d).unwrap();
        }
        let j = Job {
            dedup: true,
            ..job(&t, Some("{类型}"), false)
        };
        run(&t, &j);
        let after = tree(&t);
        assert!(after.contains_key("图片/照片.jpg"));
        assert!(after.contains_key("重复文件/照片(1).jpg"));
        assert!(after.contains_key("图片/别的.jpg"));
    }

    #[test]
    fn default_rules_are_valid() {
        for r in default_rules() {
            assert!(Query::parse(&r.query).is_ok());
            assert!(parse_target(&r.target).is_ok());
        }
        for (_, t) in PRESETS {
            assert!(parse_target(t).is_ok());
        }
        assert!(parse_target(PORTABLE_FOLDER).is_ok());
    }

    #[test]
    fn bad_targets_are_rejected() {
        for bad in [
            "", "..", "../x", "a/../b", "C:\\x", "/abs", "a//b", "a*b", "{未知}", "...",
        ] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_target("图片\\{年}").unwrap(), ["图片", "{年}"]);
        assert_eq!(avoid_reserved("con".into()), "con_");
        assert_eq!(avoid_reserved("com1".into()), "com1_");
        assert_eq!(avoid_reserved("comic".into()), "comic");
    }

    #[test]
    fn protected_sources_are_refused() {
        let j = Job {
            sources: vec![dirs::home_dir().unwrap()],
            dest: dirs::home_dir().unwrap(),
            template: Some("{类型}".into()),
            ..Job::default()
        };
        assert!(plan(&j, &Progress::default()).is_err());
    }

    #[test]
    fn undo_keeps_what_it_cannot_restore() {
        let t = setup(&["a.jpg", "b.jpg", "c.jpg"]);
        run(&t, &job(&t, Some("{类型}"), false));
        fs::write(t.path().join("src/a.jpg"), "new").unwrap();
        fs::remove_file(t.path().join("src/图片/b.jpg")).unwrap();
        let history = t.path().join("history");
        let u = undo(&sessions(&history)[0].journal).unwrap();
        assert_eq!((u.restored, u.missing, u.failed.len()), (1, 1, 1));
        assert_eq!(tree(&t)["a.jpg"], "new");
        assert_eq!(tree(&t)["图片/a.jpg"], "a.jpg");
        // 腾出原位置后可以再次撤销。
        fs::remove_file(t.path().join("src/a.jpg")).unwrap();
        let u = undo(&sessions(&history)[0].journal).unwrap();
        assert_eq!(u.restored, 1);
        assert_eq!(tree(&t).len(), 2);
    }

    #[test]
    fn truncated_journal_is_still_usable() {
        let t = setup(&["a.jpg", "b.jpg"]);
        run(&t, &job(&t, Some("{类型}"), false));
        let j = sessions(&t.path().join("history"))[0].journal.clone();
        let mut f = fs::OpenOptions::new().append(true).open(&j).unwrap();
        f.write_all(b"{\"Move\":{\"from\":\"/x").unwrap();
        assert_eq!(undo(&j).unwrap().restored, 2);
    }

    #[test]
    fn documents_are_judged_by_their_title() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("下载");
        fs::create_dir(&dir).unwrap();
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        for (from, to) in [
            ("contract.pdf", "5f4dcc3b5aa765d61d8327deb882cf99.pdf"),
            ("invoice.pdf", "dzfp_24312000000012345678_20240506.pdf"),
            ("contract.pdf", "设备清单.pdf"),
            ("photo.jpg", "IMG_0001.jpg"),
        ] {
            fs::copy(data.join(from), dir.join(to)).unwrap();
        }
        fs::write(dir.join("随便写写.txt"), "这是一份合同。").unwrap();
        let mut job = Job {
            sources: vec![dir.clone()],
            dest: dir.clone(),
            template: Some("{类型}/{年}".into()),
            rules: default_rules(),
            naming: Naming::Clean,
            content: true,
            ..Job::default()
        };
        let go = |job: &Job| -> Vec<String> {
            let p = plan(job, &Progress::default()).unwrap();
            let rel = |m: &Move| {
                m.dest
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            };
            p.moves.iter().map(|m| rel(m).replace('\\', "/")).collect()
        };
        let year = Local::now().format("%Y");
        assert_eq!(
            go(&job),
            [
                "图片/2021/IMG_0001.jpg".to_owned(),
                format!("文档/{year}/随便写写.txt"),
                "文档/发票票据/电子发票_24312000000012345678.pdf".into(),
                // 名字有意义的只用标题归类，不改名。
                "文档/合同协议/设备清单.pdf".into(),
                "文档/合同协议/设备采购合同.pdf".into(),
            ]
        );
        job.content = false;
        assert!(go(&job).iter().all(|p| !p.contains("合同协议")));
    }

    #[test]
    fn renaming_in_place_can_be_undone() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("src");
        for (name, text) in [
            ("子/报告(1).docx", "a"),
            ("子/方案.docx", "b"),
            ("子/方案 - 副本.docx", "c"),
            ("子/main(1).py", "code"),
            ("软件/app.exe", "x"),
            ("软件/core.dll", "x"),
            ("软件/说明(1).txt", "x"),
            ("照片(2).JPG", "p"),
        ] {
            let p = dir.join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        let before = tree(&t);
        let job = Job {
            sources: vec![dir.clone()],
            recurse: true,
            naming: Naming::Clean,
            in_place: true,
            icons: true,
            ..Job::default()
        };
        let p = plan(&job, &Progress::default()).unwrap();
        let day = FileDate::from_mtime(Local::now().timestamp() as u32)
            .unwrap()
            .day_text();
        let mut names: Vec<_> = p
            .moves
            .iter()
            .map(|m| {
                m.dest
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "子/报告.docx".into(),
                format!("子/方案_{day}.docx"),
                "照片.jpg".into()
            ]
        );
        let history = t.path().join("history");
        let out = execute(&p, &Progress::default(), &history).unwrap();
        assert_eq!((out.moved, out.failed.len()), (3, 0));
        assert!(dir.join("子/报告.docx").exists() && !dir.join("子/报告(1).docx").exists());
        assert!(dir.join("软件/说明(1).txt").exists() && dir.join("子/main(1).py").exists());
        // 已经规范的不再出现。
        assert!(plan(&job, &Progress::default()).unwrap().moves.is_empty());
        undo(&sessions(&history)[0].journal).unwrap();
        assert_eq!(tree(&t), before);
    }
}
