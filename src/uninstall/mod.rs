//! 卸载软件：运行自带的卸载程序，找出留下的文件和登记信息，备份后清理。
//!
//! 残留分两种。有确凿证据的（路径就在它的安装位置里）默认勾选；只是名字相同的可能是用户的
//! 设置和存档，也可能属于别的软件，只列出来让用户决定。

pub mod export;
pub mod names;
pub mod remove;
pub mod run;
pub mod scan;
pub mod system;
#[cfg(windows)]
mod windows;

pub use remove::{Outcome, remove};
pub use scan::{Case, Leftover, Thing, scan};
pub use system::{Hive, Key, RawValue, Scheduled, System};
#[cfg(windows)]
pub(crate) use windows::schtasks;
#[cfg(windows)]
pub use windows::{Windows, open_regedit, store_apps};

/// 当前的系统。
#[cfg(windows)]
pub fn system() -> impl System {
    Windows
}

#[cfg(not(windows))]
mod other {
    use super::*;
    use std::io;

    pub struct Nothing;

    fn no<T>() -> io::Result<T> {
        Err(io::ErrorKind::Unsupported.into())
    }

    impl System for Nothing {
        fn keys(&self, _: &Key) -> io::Result<Vec<String>> {
            no()
        }
        fn values(&self, _: &Key) -> io::Result<Vec<RawValue>> {
            no()
        }
        fn tasks(&self) -> Vec<Scheduled> {
            Vec::new()
        }
        fn task_xml(&self, _: &str) -> io::Result<Vec<u8>> {
            no()
        }
        fn delete_key(&self, _: &Key) -> io::Result<()> {
            no()
        }
        fn delete_value(&self, _: &Key, _: &str) -> io::Result<()> {
            no()
        }
        fn delete_service(&self, _: &str) -> io::Result<()> {
            no()
        }
        fn delete_task(&self, _: &str) -> io::Result<()> {
            no()
        }
        fn set_value(&self, _: &Key, _: &RawValue) -> io::Result<()> {
            no()
        }
        fn enable_task(&self, _: &str, _: bool) -> io::Result<()> {
            no()
        }
        fn set_service_start(&self, _: &str, _: u32, _: bool) -> io::Result<()> {
            no()
        }
    }

    pub fn open_regedit(_: &Key) -> Result<(), String> {
        Err("只能在 Windows 上打开注册表".into())
    }
}

#[cfg(not(windows))]
pub use other::open_regedit;

#[cfg(not(windows))]
pub fn system() -> impl System {
    other::Nothing
}
