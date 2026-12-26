//! autofix 的核心：索引、搜索、空间图布局与文件整理。界面在 `ui` 模块。

pub mod autosort;
pub mod category;
pub mod chat;
pub mod clean;
pub mod config;
pub mod content;
pub mod dedup;
pub mod engine;
pub mod index;
pub mod launch;
pub mod locks;
pub mod naming;
pub mod ntfs;
pub mod organize;
pub mod overview;
pub mod platform;
pub mod query;
pub mod rename;
pub mod scan;
pub mod search;
pub mod software;
pub mod startup;
pub mod treemap;
pub mod ui;
pub mod uninstall;
