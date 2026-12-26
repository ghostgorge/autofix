//! 用户设置，保存在 `%APPDATA%\autofix\config.json`。

use crate::autosort;
use crate::organize::{self, Naming, Rule};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 要索引的盘符或文件夹。`None` 表示使用默认值：全部固定磁盘。
    pub roots: Option<Vec<String>>,
    pub theme: Theme,
    pub rules: Vec<Rule>,
    /// 整理页上次使用的选项。
    pub organize: Preferences,
    /// 清理时始终保留的文件和文件夹。
    pub keep: Vec<PathBuf>,
    /// 启动时自动取得管理员权限。
    pub elevate: bool,
    /// 在资源管理器的右键菜单里显示。
    pub context_menu: bool,
    /// 新下载的文件自动归类。
    pub auto: autosort::Settings,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            roots: None,
            theme: Theme::System,
            rules: organize::default_rules(),
            organize: Preferences::default(),
            keep: Vec::new(),
            elevate: true,
            context_menu: false,
            auto: autosort::Settings::default(),
        }
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub template: String,
    /// 只按规则整理，其余留在原处。
    pub rules_only: bool,
    pub naming: Naming,
    pub dedup: bool,
    pub software: bool,
    pub icons: bool,
    /// 看不出内容的文件读取标题和拍摄时间来判断。
    pub content: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Preferences {
            template: organize::PRESETS[1].1.into(),
            rules_only: false,
            naming: Naming::Clean,
            dedup: true,
            software: true,
            icons: true,
            content: true,
        }
    }
}

pub fn data_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("autofix"))
}

pub fn cache_file() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("autofix").join("index.bin"))
}

/// 先写临时文件再改名，避免中途退出留下半个文件。
pub fn write_atomic(path: &Path, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let dir = path.parent().context("路径无效")?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    let mut out = std::io::BufWriter::with_capacity(1 << 20, fs::File::create(&tmp)?);
    write(&mut out)?;
    out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

impl Config {
    fn path() -> Option<PathBuf> {
        data_dir().map(|d| d.join("config.json"))
    }

    pub fn load() -> Config {
        Self::path()
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path().context("找不到用户配置目录")?;
        write_atomic(&path, |w| Ok(serde_json::to_writer_pretty(w, self)?))
    }

    /// 实际要扫描的根路径，已去掉重复和被包含的。
    pub fn effective_roots(&self) -> Vec<String> {
        let roots = self
            .roots
            .clone()
            .unwrap_or_else(crate::platform::default_roots);
        dedup_roots(roots)
    }
}

fn dedup_roots(mut roots: Vec<String>) -> Vec<String> {
    roots.sort_by_key(|r| r.len());
    let mut out: Vec<String> = Vec::new();
    for r in roots {
        if !out
            .iter()
            .any(|kept| crate::platform::is_within(Path::new(&r), Path::new(kept)))
        {
            out.push(r);
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_roots_are_dropped() {
        let r = |v: &[&str]| dedup_roots(v.iter().map(|s| s.to_string()).collect());
        if cfg!(windows) {
            assert_eq!(
                r(&["C:\\Users", "C:\\", "D:\\x", "d:\\X"]),
                ["C:\\", "D:\\x"]
            );
        } else {
            assert_eq!(r(&["/a/b", "/a", "/ab", "/a"]), ["/a", "/ab"]);
        }
    }

    #[test]
    fn unknown_or_missing_fields_are_tolerated() {
        let c: Config = serde_json::from_str(r#"{"theme":"Dark","later":1}"#).unwrap();
        assert_eq!(c.theme, Theme::Dark);
        assert!(c.roots.is_none());
    }
}
