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
pub const BINARY: u32 = 3;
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

    pub fn dword(name: &str, n: u32) -> RawValue {
        RawValue {
            name: name.into(),
            kind: DWORD,
            data: n.to_le_bytes().to_vec(),
        }
    }

    pub fn number(&self) -> Option<u32> {
        let data = self.data.as_slice().try_into().ok()?;
        (self.kind == DWORD).then(|| u32::from_le_bytes(data))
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
#[derive(Clone, Debug, Default)]
pub struct Scheduled {
    /// 例如 `\Foo\Update`。
    pub name: String,
    pub command: String,
    pub args: String,
    /// 开机或登录时运行。
    pub at_start: bool,
    pub enabled: bool,
}

impl Scheduled {
    /// 读取计划任务的定义。不运行程序的任务返回 `None`。
    pub fn parse(name: String, xml: &[u8]) -> Option<Scheduled> {
        let text = match xml.strip_prefix(&[0xFF, 0xFE]) {
            Some(rest) => {
                let units = rest.chunks_exact(2);
                let units = units.map(|c| u16::from_le_bytes([c[0], c[1]]));
                String::from_utf16_lossy(&units.collect::<Vec<_>>())
            }
            None => String::from_utf8_lossy(xml).into_owned(),
        };
        let off = |block: &str| inside(block, "Enabled").is_some_and(|v| v.trim() == "false");
        let mut at_start = false;
        for tag in ["LogonTrigger", "BootTrigger"] {
            let mut rest = text.as_str();
            while let Some((_, after)) = rest.split_once(&format!("<{tag}")) {
                // 没有内容的写成 <LogonTrigger />。
                let empty = after.trim_start().starts_with("/>");
                let block = inside(rest, tag).unwrap_or("");
                at_start |= empty || !off(block);
                rest = after;
            }
        }
        let field = |tag| {
            let v = inside(&text, tag)?.trim();
            // &amp; 放在最后，否则 &amp;lt; 会被还原两次。
            let pairs = [
                ("&quot;", "\""),
                ("&lt;", "<"),
                ("&gt;", ">"),
                ("&amp;", "&"),
            ];
            Some(pairs.iter().fold(v.to_owned(), |v, (a, b)| v.replace(a, b)))
        };
        Some(Scheduled {
            name,
            command: field("Command")?,
            args: field("Arguments").unwrap_or_default(),
            at_start,
            enabled: !inside(&text, "Settings").is_some_and(off),
        })
    }
}

/// 第一个 `<tag>` 里面的内容。
fn inside<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let mut rest = text;
    loop {
        let after = rest.split_once(&format!("<{tag}"))?.1;
        // 名字更长的不算，例如 <Command 和 <CommandLine。
        if after.starts_with(['>', ' ', '\t', '\r', '\n']) {
            let body = after.split_once('>')?.1;
            return Some(body.split_once(&format!("</{tag}>"))?.0);
        }
        rest = after;
    }
}

/// 服务怎样启动。数值与注册表里的 `Start` 相同。
pub const START_AUTO: u32 = 2;
pub const START_MANUAL: u32 = 3;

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
    /// 写入一个值，所在的项不存在时会创建。
    fn set_value(&self, key: &Key, value: &RawValue) -> io::Result<()>;
    fn enable_task(&self, name: &str, on: bool) -> io::Result<()>;
    /// `delayed` 只在自动启动时有意义：开机后过一会儿再启动。
    fn set_service_start(&self, name: &str, start: u32, delayed: bool) -> io::Result<()>;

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

        fn set_value(&self, key: &Key, value: &RawValue) -> io::Result<()> {
            let mut values = self.values(key).unwrap_or_default();
            values.retain(|v| !v.name.eq_ignore_ascii_case(&value.name));
            values.push(value.clone());
            self.put(key, values);
            Ok(())
        }

        fn enable_task(&self, name: &str, on: bool) -> io::Result<()> {
            let mut tasks = self.tasks.lock();
            let t = tasks.iter_mut().find(|t| t.name == name);
            t.ok_or_else(missing)?.enabled = on;
            Ok(())
        }

        fn set_service_start(&self, name: &str, start: u32, delayed: bool) -> io::Result<()> {
            let key = Key::new(Hive::Machine, r"SYSTEM\CurrentControlSet\Services").child(name);
            self.values(&key)?;
            self.set_value(&key, &RawValue::dword("Start", start))?;
            self.set_value(&key, &RawValue::dword("DelayedAutostart", delayed as u32))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_task_definitions() {
        let parse = |body: &str| {
            let xml = format!("<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task>{body}</Task>");
            let wide = xml.encode_utf16().flat_map(u16::to_le_bytes);
            let bytes: Vec<u8> = [0xFF, 0xFE].into_iter().chain(wide).collect();
            Scheduled::parse(r"\A\更新".into(), &bytes)
        };
        let run = "<Actions><Exec><Command>\"C:\\a &amp; b\\x.exe\"</Command><Arguments>/s &quot;1&quot;</Arguments></Exec></Actions>";
        let t = parse(&format!(
            "<Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Settings><Enabled>true</Enabled></Settings>{run}"
        ))
        .unwrap();
        assert_eq!(t.command, "\"C:\\a & b\\x.exe\"");
        assert_eq!(t.args, "/s \"1\"");
        assert!(t.at_start && t.enabled);
        // 停用的是触发器，还是整个任务。
        let t = parse(&format!(
            "<Triggers><LogonTrigger><Enabled>false</Enabled></LogonTrigger><CalendarTrigger/></Triggers>{run}"
        ))
        .unwrap();
        assert!(!t.at_start && t.enabled);
        let t = parse(&format!(
            "<Triggers><LogonTrigger><Enabled>false</Enabled></LogonTrigger><BootTrigger /></Triggers><Settings><Hidden>false</Hidden><Enabled>false</Enabled></Settings>{run}"
        ))
        .unwrap();
        assert!(t.at_start && !t.enabled);
        assert!(parse("<Actions><ComHandler/></Actions>").is_none());
    }
}
