//! 注册表、系统服务和计划任务的统一接口。扫描和清理都通过它，测试时可以换成假的。

use crate::platform;
use std::fmt;
use std::io;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hive {
    Machine,
    User,
}

/// 注册表里的一项。比较时不区分大小写。
#[derive(Clone, Debug)]
pub struct Key {
    pub hive: Hive,
    pub path: String,
}

impl Key {
    pub fn new(hive: Hive, path: impl Into<String>) -> Key {
        let path = path.into();
        Key { hive, path }
    }

    pub fn child(&self, name: &str) -> Key {
        Key::new(self.hive, format!(r"{}\{name}", self.path))
    }

    pub fn name(&self) -> &str {
        self.path.rsplit('\\').next().unwrap_or("")
    }

    /// (上一级, 名称)
    pub fn split(&self) -> Option<(Key, &str)> {
        let (parent, name) = self.path.rsplit_once('\\')?;
        (!name.is_empty()).then(|| (Key::new(self.hive, parent), name))
    }

    pub fn is_within(&self, base: &Key) -> bool {
        let (a, b) = (self.path.to_lowercase(), base.path.to_lowercase());
        self.hive == base.hive
            && a.strip_prefix(&b)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        self.is_within(other) && other.is_within(self)
    }
}

impl Eq for Key {}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hive = match self.hive {
            Hive::Machine => "HKEY_LOCAL_MACHINE",
            Hive::User => "HKEY_CURRENT_USER",
        };
        write!(f, r"{hive}\{}", self.path)
    }
}

pub const SZ: u32 = 1;
pub const EXPAND_SZ: u32 = 2;
pub const DWORD: u32 = 4;

/// 注册表里的一个值，保留原始内容，备份时一个字节都不会变。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RawValue {
    /// 空字符串是“(默认)”。
    pub name: String,
    pub kind: u32,
    pub data: Vec<u8>,
}

impl RawValue {
    pub fn sz(name: &str, text: &str) -> RawValue {
        RawValue {
            name: name.into(),
            kind: SZ,
            data: text
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }

    /// 文字内容，里面的环境变量已经展开。
    pub fn text(&self) -> Option<String> {
        let text = self.raw_text()?;
        Some(if self.kind == EXPAND_SZ {
            platform::expand(&text)
        } else {
            text
        })
    }

    pub fn raw_text(&self) -> Option<String> {
        if !matches!(self.kind, SZ | EXPAND_SZ) {
            return None;
        }
        let units = self
            .data
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0);
        Some(String::from_utf16_lossy(&units.collect::<Vec<_>>()))
    }
}

/// 一个计划任务。
#[derive(Clone, Debug)]
pub struct Scheduled {
    /// 例如 `\Foo\Update`。
    pub name: String,
    pub command: String,
}

pub trait System {
    fn keys(&self, key: &Key) -> io::Result<Vec<String>>;
    fn values(&self, key: &Key) -> io::Result<Vec<RawValue>>;
    fn tasks(&self) -> Vec<Scheduled>;
    /// 计划任务的原始定义，用来备份。
    fn task_xml(&self, name: &str) -> io::Result<Vec<u8>>;
    fn delete_key(&self, key: &Key) -> io::Result<()>;
    fn delete_value(&self, key: &Key, name: &str) -> io::Result<()>;
    fn delete_service(&self, name: &str) -> io::Result<()>;
    fn delete_task(&self, name: &str) -> io::Result<()>;

    fn exists(&self, key: &Key) -> bool {
        self.values(key).is_ok()
    }

    fn value(&self, key: &Key, name: &str) -> Option<RawValue> {
        let values = self.values(key).ok()?;
        values
            .into_iter()
            .find(|v| v.name.eq_ignore_ascii_case(name))
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::BTreeMap;

    /// 假的系统，用来测试。
    #[derive(Default)]
    pub struct Fake {
        pub keys: Mutex<BTreeMap<String, (Key, Vec<RawValue>)>>,
        pub tasks: Mutex<Vec<Scheduled>>,
    }

    impl Fake {
        pub fn put(&self, key: &Key, values: Vec<RawValue>) {
            let mut keys = self.keys.lock();
            let mut k = key.clone();
            while let Some((parent, _)) = k.clone().split() {
                k = parent;
                keys.entry(k.to_string().to_lowercase())
                    .or_insert_with(|| (k.clone(), Vec::new()));
            }
            keys.insert(key.to_string().to_lowercase(), (key.clone(), values));
        }
    }

    fn missing() -> io::Error {
        io::ErrorKind::NotFound.into()
    }

    impl System for Fake {
        fn keys(&self, key: &Key) -> io::Result<Vec<String>> {
            let keys = self.keys.lock();
            let parents = keys.values().filter_map(|(k, _)| k.split());
            let names = parents.filter(|(p, _)| p == key);
            Ok(names.map(|(_, n)| n.to_owned()).collect())
        }

        fn values(&self, key: &Key) -> io::Result<Vec<RawValue>> {
            let keys = self.keys.lock();
            let found = keys.get(&key.to_string().to_lowercase());
            found.map(|(_, v)| v.clone()).ok_or_else(missing)
        }

        fn tasks(&self) -> Vec<Scheduled> {
            self.tasks.lock().clone()
        }

        fn task_xml(&self, name: &str) -> io::Result<Vec<u8>> {
            Ok(format!("<Task>{name}</Task>").into_bytes())
        }

        fn delete_key(&self, key: &Key) -> io::Result<()> {
            let mut keys = self.keys.lock();
            let before = keys.len();
            keys.retain(|_, (k, _)| !k.is_within(key));
            if keys.len() < before {
                Ok(())
            } else {
                Err(missing())
            }
        }

        fn delete_value(&self, key: &Key, name: &str) -> io::Result<()> {
            let mut keys = self.keys.lock();
            let found = keys.get_mut(&key.to_string().to_lowercase());
            found.ok_or_else(missing)?.1.retain(|v| v.name != name);
            Ok(())
        }

        fn delete_service(&self, name: &str) -> io::Result<()> {
            let services = Key::new(Hive::Machine, r"SYSTEM\CurrentControlSet\Services");
            self.delete_key(&services.child(name))
        }

        fn delete_task(&self, name: &str) -> io::Result<()> {
            self.tasks.lock().retain(|t| t.name != name);
            Ok(())
        }
    }
}
