//! 文件名的规范化和归纳：去掉“(1)”“副本”之类的标记、识别没有意义的随机名、
//! 从多个版本的名字里提取共同的主题。

use crate::category::{Category, extension};
use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone, Timelike};
use regex::Regex;
use std::sync::LazyLock;

/// 文件的日期。只知道月份时 `day` 为空。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileDate {
    pub year: i32,
    pub month: u32,
    pub day: Option<u32>,
    pub time: Option<(u32, u32, u32)>,
}

impl FileDate {
    fn from_local(t: DateTime<Local>) -> FileDate {
        FileDate {
            year: t.year(),
            month: t.month(),
            day: Some(t.day()),
            time: Some((t.hour(), t.minute(), t.second())),
        }
    }

    pub fn from_mtime(secs: u32) -> Option<FileDate> {
        if secs == 0 {
            return None;
        }
        Local
            .timestamp_opt(secs as i64, 0)
            .earliest()
            .map(Self::from_local)
    }

    /// 聊天软件按月份建文件夹，名字就是收到文件的月份。
    pub fn from_month_folder(name: &str) -> Option<FileDate> {
        let (y, m) = name.split_once('-')?;
        if y.len() != 4 || m.len() != 2 {
            return None;
        }
        let (year, month) = (y.parse().ok()?, m.parse().ok()?);
        ((2005..=2100).contains(&year) && (1..=12).contains(&month)).then_some(FileDate {
            year,
            month,
            day: None,
            time: None,
        })
    }

    fn stamp(&self) -> String {
        let mut s = format!("{:04}-{:02}", self.year, self.month);
        if let Some(d) = self.day {
            s.push_str(&format!("-{d:02}"));
            if let Some((h, m, sec)) = self.time {
                s.push_str(&format!("_{h:02}{m:02}{sec:02}"));
            }
        }
        s
    }

    pub fn day_text(&self) -> String {
        match self.day {
            Some(d) => format!("{:04}-{:02}-{d:02}", self.year, self.month),
            None => format!("{:04}-{:02}", self.year, self.month),
        }
    }
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}

// 重复下载、复制时系统或软件自动加上的后缀。编号限制在两位以内，避免误伤“(2024)”。
re!(
    COPY_MARK,
    r"(?i)[\s_\-—]*(?:[(（\[【]\s*\d{1,2}\s*[)）\]】]|副本|拷贝|\bcopy)$"
);
// 表示同一份文件不同版本的后缀。
re!(
    VERSION,
    r"(?ix)[\s_\-—.]*[(（\[【]?\s*(?:
        (?:v|ver\.?|version|版本)\s*\d+(?:\.\d+)*
        | 第?[\d一二三四五六七八九十]+[版稿] | rev\s*\d+
        | (?:最终|最新|终|定|初|草|新|修改|修订|更新|正式|盖章|签字|已签|送审|审核|打印)(?:确认)?[版稿件]
        | 最终 | 最新 | 已签字 | 已盖章 | 已修改 | 扫描件 | final | draft
    )\s*[)）\]】]?$"
);
re!(
    DATE_TAIL,
    r"(?x)[\s_\-—.]*[(（\[【]?\s*(?:
        (?:19|20)\d{2}\s*[-_./年]\s*\d{1,2}(?:\s*[-_./月]\s*\d{1,2})?\s*[月日号]?
        | (?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:[0-3]\d)?
        | (?:19|20)\d{2}\s*年?
        | \d{1,2}月(?:\d{1,2}[日号])? | \d{1,2}\.\d{1,2}
    )\s*[)）\]】]?$"
);
re!(
    DATE_HEAD,
    r"(?x)^[(（\[【]?(?:
        (?:19|20)\d{2}\s*[-_./年]\s*\d{1,2}(?:\s*[-_./月]\s*\d{1,2})?\s*[月日号]?
        | (?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:[0-3]\d)?
        | (?:19|20)\d{2}\s*年
    )[)）\]】]?[\s_\-—.]*"
);
re!(
    EPOCH_NAME,
    r"^(?:mmexport|wx_camera_|weixin|micromsg|wechat)[_\-.]?(\d{13})$"
);
re!(
    STAMP_NAME,
    r"^(?:微信|企业微信|WeChat|QQ)(?:图片|视频|截图|录音)?[_\- ]?(\d{14})"
);
re!(SPACES, r"\s+");

fn strip_all(s: &str, patterns: &[&LazyLock<Regex>]) -> String {
    let mut s = s.trim().to_owned();
    loop {
        let before = s.len();
        for p in patterns {
            if let Some(m) = p.find(&s) {
                // 不能从英文单词中间截断，例如 Dev2 里的 v2。下划线也算分隔，所以不用 \b。
                let letter = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphabetic());
                if letter(m.as_str().chars().next()) && letter(s[..m.start()].chars().last()) {
                    continue;
                }
                let rest = if m.start() == 0 {
                    &s[m.end()..]
                } else {
                    &s[..m.start()]
                };
                // 整个名字都是标记时保留原样，例如“副本.docx”“2024.xlsx”。
                if !rest.trim().is_empty() {
                    s = rest.trim().to_owned();
                }
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

/// `%E6%8A%A5` 这样的网址编码还原成文字；不是合法编码时原样返回。
fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_owned();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |k: usize| b.get(k).and_then(|c| (*c as char).to_digit(16));
        match (b[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    match String::from_utf8(out) {
        // 解码后不能多出路径分隔符等不允许出现在文件名里的字符。
        Ok(t)
            if !t.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
                && !t.contains(char::is_control) =>
        {
            t
        }
        _ => s.to_owned(),
    }
}

/// 看不出含义的名字：哈希值、UUID、一长串数字、随机字母数字。
pub fn is_random(stem: &str) -> bool {
    let core: String = stem.chars().filter(|c| !matches!(c, '-' | '_')).collect();
    let n = core.len();
    if !core.is_ascii() || n < 10 {
        return false;
    }
    let digits = core.bytes().filter(u8::is_ascii_digit).count();
    if digits == n {
        // 14 位的 20240506123456 是有意义的时间。
        return !(DATE_HEAD.is_match(&core) && n <= 14);
    }
    if n >= 16 && core.bytes().all(|c| c.is_ascii_hexdigit()) && digits > 0 {
        return true;
    }
    // 真正的英文名很少在 24 个字符里既没有分隔又混有多个数字。
    !stem.contains(['-', '_', ' ', '.'])
        && n >= 24
        && core.bytes().all(|c| c.is_ascii_alphanumeric())
        && digits >= 4
}

re!(
    PLACEHOLDER,
    r"(?ix)^(?:新建|无标题|未命名|未标题|工作簿|演示文稿|文档|文件|扫描(?:件|文稿)?|附件|下载
        |scan|doc|document|untitled|book|presentation|file|download|image|img)
      [\s_\-\d()（）]*(?:microsoft\s*(?:word|excel|powerpoint)?)?\s*
      (?:文本文档|文档|工作表|演示文稿|幻灯片)?[\s_\-\d()（）]*$"
);

/// 名字看不出文件内容：随机名、纯编号、“新建文档”“扫描件1”之类。
pub fn is_vague(stem: &str) -> bool {
    let digits = stem.bytes().filter(u8::is_ascii_digit).count();
    let letters = stem.chars().filter(|c| c.is_alphabetic()).count();
    topic(stem).is_none()
        || PLACEHOLDER.is_match(stem.trim())
        // 电子发票等由系统导出的文件：dzfp_24312000000012345678。
        || (stem.is_ascii() && digits >= 12 && letters <= 8)
}

fn embedded_time(stem: &str) -> Option<FileDate> {
    if let Some(c) = EPOCH_NAME.captures(&stem.to_ascii_lowercase()) {
        let ms: i64 = c[1].parse().ok()?;
        return Local
            .timestamp_millis_opt(ms)
            .earliest()
            .map(FileDate::from_local);
    }
    let c = STAMP_NAME.captures(stem)?;
    let t = NaiveDateTime::parse_from_str(&c[1], "%Y%m%d%H%M%S").ok()?;
    Local
        .from_local_datetime(&t)
        .earliest()
        .map(FileDate::from_local)
}

/// 规范后的主文件名（不含扩展名）。
pub fn clean_stem(stem: &str, cat: Category, date: Option<FileDate>) -> String {
    let s = percent_decode(stem);
    let s = SPACES.replace_all(s.trim(), " ");
    let s = strip_all(&s, &[&COPY_MARK]);
    let stamp = match embedded_time(&s) {
        Some(d) => Some(d),
        None if is_random(&s) => date,
        None => {
            let s = s.trim_end_matches(['.', ' ', '_', '-']);
            return if s.is_empty() {
                stem.to_owned()
            } else {
                s.to_owned()
            };
        }
    };
    match stamp {
        Some(d) => format!("{}_{}", cat.label(), d.stamp()),
        None => s,
    }
}

/// 名称的主题，用来把同一份文件的多个版本归到一起。没有合适的主题时返回 `None`。
pub fn topic(stem: &str) -> Option<String> {
    let s = percent_decode(stem);
    let s = SPACES.replace_all(s.trim(), " ");
    let s = strip_all(&s, &[&COPY_MARK]);
    if is_random(&s) || embedded_time(&s).is_some() {
        return None;
    }
    let s = strip_all(&s, &[&COPY_MARK, &VERSION, &DATE_TAIL, &DATE_HEAD]);
    let s = s.trim_matches(|c: char| c.is_whitespace() || "-_—.·,，、+&".contains(c));
    let letters = s.chars().filter(|c| c.is_alphabetic()).count();
    // 单个字或纯数字不足以说明是同一类内容；IMG、DSC 这类相机前缀也不是主题。
    let generic = matches!(
        s.to_ascii_lowercase().as_str(),
        "img" | "dsc" | "vid" | "image" | "video" | "photo" | "screenshot" | "file" | "document"
    ) || matches!(
        s,
        "图片" | "视频" | "文件" | "文档" | "新建文档" | "截图" | "照片"
    );
    (letters >= 2 && !generic).then(|| s.to_owned())
}

// 影视文件常见的命名：季集号、清晰度、片源。
re!(
    FILM_NAME,
    r"(?i)s\d{1,2}e\d{1,3}|第\s*[\d一二三四五六七八九十百]+\s*[集季话]|\b(?:720|1080|2160)p\b|\b4k\b|blu-?ray|web-?dl|bdrip|hdtv|x26[45]|hevc"
);
re!(
    CAMERA_NAME,
    r"(?i)^(?:img|dsc[nf]?|pxl|mvimg|p|dji|gopr|gh|gx|mvi|vid|c)[_\-]?\d{4,}|^\d{8}[_\-]\d{6}"
);
re!(OBS_NAME, r"^\d{4}-\d{2}-\d{2} \d{2}-\d{2}-\d{2}$");
re!(
    INSTALLER_NAME,
    r"(?i)setup|install|安装|update|升级|[_\-. ](?:x64|x86|win64|win32|amd64|arm64|windows)|[_\-. ]v?\d+\.\d+"
);

const MB: u64 = 1 << 20;

/// 在大类之下，再按文件名、扩展名和大小细分。
pub fn subtype(cat: Category, name: &str, size: u64) -> &'static str {
    let ext = extension(name).unwrap_or("").to_ascii_lowercase();
    let stem = name[..name.len() - ext.len()]
        .trim_end_matches('.')
        .to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| stem.contains(w));
    let camera = || CAMERA_NAME.is_match(&stem) && !is_random(&stem);
    let from_chat = || has(&["微信", "mmexport", "wx_camera", "wechat"]);
    match cat {
        Category::Document => match ext.as_str() {
            "doc" | "docx" | "wps" | "odt" | "rtf" => "Word",
            "xls" | "xlsx" | "xlsm" | "et" | "ods" | "csv" => "Excel",
            "ppt" | "pptx" | "dps" | "odp" => "PPT",
            "pdf" | "ofd" | "caj" => "PDF",
            "txt" | "md" | "tex" => "文本",
            "epub" | "mobi" | "azw3" | "chm" => "电子书",
            _ => "其他文档",
        },
        Category::Image => match ext.as_str() {
            _ if has(&["截图", "截屏", "screenshot", "snipaste", "screen shot"]) => "截图",
            _ if from_chat() => "微信图片",
            "gif" => "动图",
            "ico" | "svg" => "图标素材",
            "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raw" | "heic" | "heif"
            | "livp" => "相机照片",
            _ if camera() => "相机照片",
            // 手机和相机直出的 JPEG 通常在 2 MB 以上，网图和表情则小得多。
            "jpg" | "jpeg" if size >= 2 * MB => "大图照片",
            _ if size < 100 << 10 => "小图表情",
            _ => "其他图片",
        },
        Category::Video => match ext.as_str() {
            "srt" | "ass" => "字幕",
            _ if has(&[
                "录屏",
                "屏幕录制",
                "screenrecord",
                "screen record",
                "screen_record",
            ]) || OBS_NAME.is_match(&stem) =>
            {
                "录屏"
            }
            _ if FILM_NAME.is_match(&stem) => "影视",
            _ if from_chat() => "微信视频",
            _ if camera() => "相机视频",
            _ if size >= 700 * MB => "长视频",
            _ if size < 50 * MB => "短视频",
            _ => "其他视频",
        },
        Category::Audio => match ext.as_str() {
            "lrc" => "歌词",
            "amr" => "录音",
            _ if has(&["录音", "recording", "voice"]) => "录音",
            _ => "音乐",
        },
        Category::Archive => match ext.as_str() {
            "iso" | "img" | "wim" | "esd" | "vhd" | "vhdx" | "vmdk" => "系统镜像",
            _ => "普通压缩包",
        },
        Category::Program => match ext.as_str() {
            "apk" | "ipa" => "手机应用",
            "msi" | "msix" | "appx" | "dmg" | "deb" | "rpm" => "安装包",
            "exe" if INSTALLER_NAME.is_match(&stem) => "安装包",
            "exe" => "单文件程序",
            _ => "程序组件",
        },
        Category::Design => match ext.as_str() {
            "ttf" | "otf" | "ttc" | "woff" | "woff2" => "字体",
            "dwg" | "dxf" | "skp" | "3ds" | "max" | "obj" | "fbx" | "stl" | "blend" | "step"
            | "stp" => "图纸模型",
            _ => "设计稿",
        },
        Category::Code | Category::Other => "",
    }
}

pub fn size_tier(size: u64) -> &'static str {
    match size {
        s if s < MB => "1MB以下",
        s if s < 10 * MB => "1-10MB",
        s if s < 100 * MB => "10-100MB",
        s if s < 1024 * MB => "100MB-1GB",
        _ => "1GB以上",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: FileDate = FileDate {
        year: 2024,
        month: 5,
        day: Some(6),
        time: Some((9, 8, 7)),
    };

    fn clean(s: &str) -> String {
        clean_stem(s, Category::Video, Some(D))
    }

    #[test]
    fn vague_names() {
        for s in [
            "新建 Microsoft Word 文档 (2)",
            "新建文本文档",
            "扫描件1",
            "document(3)",
            "dzfp_24312000000012345678_20240506",
            "5f4dcc3b5aa765d61d8327deb882cf99",
            "20240506",
        ] {
            assert!(is_vague(s), "{s}");
        }
        for s in [
            "采购合同",
            "文档管理办法",
            "document review",
            "下载说明",
            "项目2024-05",
        ] {
            assert!(!is_vague(s), "{s}");
        }
    }

    #[test]
    fn copy_marks_are_removed() {
        for (from, to) in [
            ("报告(1)", "报告"),
            ("报告（2）", "报告"),
            ("报告 (1)(1)", "报告"),
            ("报告 - 副本", "报告"),
            ("报告 - 副本 (2)", "报告"),
            ("report - Copy", "report"),
            ("预算(2024)", "预算(2024)"),
            ("副本", "副本"),
            ("(1)", "(1)"),
            ("  多  余   空格 ", "多 余 空格"),
            ("%E6%8A%A5%E5%91%8A", "报告"),
            ("100%完成", "100%完成"),
            ("a%2Fb", "a%2Fb"),
            ("photocopy", "photocopy"),
        ] {
            assert_eq!(clean(from), to, "{from}");
        }
    }

    #[test]
    fn meaningless_names_become_dates() {
        for s in [
            "5f4dcc3b5aa765d61d8327deb882cf99",
            "3F2504E0-4F89-11D3-9A0C-0305E82C3301",
            "17149692001234567",
            "a8Fk29dLq0ZpX7mW3nBv5cYt1",
            "5f4dcc3b5aa765d61d8327deb882cf99(1)",
        ] {
            assert_eq!(clean(s), "视频_2024-05-06_090807", "{s}");
        }
        assert_eq!(clean("微信图片_20230102030405"), "视频_2023-01-02_030405");
        assert!(clean("mmexport1714969200000").starts_with("视频_2024-05-0"));
        let month = FileDate::from_month_folder("2024-05");
        assert_eq!(
            clean_stem("5f4dcc3b5aa765d61d8327deb882cf99", Category::Image, month),
            "图片_2024-05"
        );
        for keep in [
            "IMG_20240506_123456",
            "20240506123456",
            "facade",
            "合同20240506",
            "Internationalization-Guide",
        ] {
            assert_eq!(clean(keep), keep);
        }
    }

    #[test]
    fn versions_share_a_topic() {
        for s in [
            "采购报价单",
            "采购报价单(1)",
            "采购报价单V2",
            "采购报价单_v1.3",
            "采购报价单-最终版",
            "采购报价单 最终版(2)",
            "采购报价单20240506",
            "采购报价单 2024-05-06",
            "2024年5月采购报价单",
            "采购报价单（修改稿）",
            "采购报价单第三版",
            "采购报价单-终稿-20240506(1)",
            "采购报价单5月6日",
        ] {
            assert_eq!(topic(s).as_deref(), Some("采购报价单"), "{s}");
        }
        assert_eq!(
            topic("Project Plan v2 final").as_deref(),
            Some("Project Plan")
        );
        for none in [
            "20240506",
            "IMG_20240506",
            "5f4dcc3b5aa765d61d8327deb882cf99",
            "1",
            "图片1.2",
        ] {
            assert_eq!(topic(none), None, "{none}");
        }
        // 不相关的名字不会被归到一起。
        assert_ne!(topic("张三合同"), topic("李四合同"));
        assert_eq!(topic("Rev").as_deref(), Some("Rev"));
        assert_eq!(topic("Dev2").as_deref(), Some("Dev2"));
        assert_eq!(topic("semifinal").as_deref(), Some("semifinal"));
    }

    #[test]
    fn month_folders() {
        assert!(FileDate::from_month_folder("2024-05").is_some());
        for bad in ["2024-13", "2024-5", "202405", "abcd-ef", "24-05"] {
            assert!(FileDate::from_month_folder(bad).is_none());
        }
    }

    #[test]
    fn details_use_name_type_and_size() {
        let sub = |n: &str, mb: u64| subtype(Category::of_name(n), n, mb * MB);
        for (name, mb, want) in [
            ("合同.docx", 0, "Word"),
            ("账单.CSV", 0, "Excel"),
            ("屏幕截图 2024-05-06.png", 1, "截图"),
            ("Screenshot_2024.jpg", 5, "截图"),
            ("IMG_1234.JPG", 0, "相机照片"),
            ("20240506_120000.jpg", 3, "相机照片"),
            ("微信图片_20240506120000.jpg", 3, "微信图片"),
            ("旅行.jpg", 4, "大图照片"),
            ("哈哈.jpg", 0, "小图表情"),
            ("海报.png", 1, "其他图片"),
            ("三体.S01E02.1080p.mkv", 900, "影视"),
            ("第12集.mp4", 300, "影视"),
            ("2024-05-06 12-30-00.mkv", 300, "录屏"),
            ("VID_20240506.mp4", 60, "相机视频"),
            ("年会.mp4", 2000, "长视频"),
            ("a.mp4", 5, "短视频"),
            ("c03719a2b5aa765d61d8327deb882cf9.mp4", 5, "短视频"),
            ("新录音 3.m4a", 1, "录音"),
            ("win11.iso", 5000, "系统镜像"),
            ("WeChatSetup.exe", 200, "安装包"),
            ("node-v20.1.0-x64.msi", 30, "安装包"),
            ("rufus-4.5.exe", 1, "安装包"),
            ("notepad.exe", 1, "单文件程序"),
            ("a.py", 0, ""),
        ] {
            assert_eq!(sub(name, mb), want, "{name}");
        }
        assert_eq!(size_tier(0), "1MB以下");
        assert_eq!(size_tier(1 << 30), "1GB以上");
    }
}
