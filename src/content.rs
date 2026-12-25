//! 读取文档开头的标题和照片的拍摄时间，用来归类和命名那些光看文件名看不出内容的文件。

use crate::category::extension;
use crate::naming::FileDate;
use regex::Regex;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

/// 单个文件最多读取这么多内容，避免被异常文件占满内存。
const LIMIT: u64 = 4 << 20;
const PDF_LIMIT: u64 = 20 << 20;

pub fn is_readable(name: &str) -> bool {
    matches!(
        extension(name).unwrap_or("").to_ascii_lowercase().as_str(),
        "docx" | "docm" | "xlsx" | "xlsm" | "pptx" | "pptm" | "pdf" | "txt" | "md"
    )
}

/// 文档的标题，可以直接用作文件名。找不到像标题的内容时返回 `None`。
pub fn title(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    let lines = match extension(&name)?.to_ascii_lowercase().as_str() {
        "docx" | "docm" => paragraphs(&part(path, "word/document.xml")?, "w:p", "w:t", 6),
        "pptx" | "pptm" => paragraphs(&part(path, "ppt/slides/slide1.xml")?, "a:p", "a:t", 6),
        // 表格的第一段文字通常是标题，后面的都是表头和数据。
        "xlsx" | "xlsm" => paragraphs(&part(path, "xl/sharedStrings.xml")?, "si", "t", 1),
        "pdf" => {
            let text = pdf_text(path)?;
            if let Some(t) = invoice(&text) {
                return Some(t);
            }
            text.lines().map(str::to_owned).collect()
        }
        _ => {
            let mut data = Vec::new();
            File::open(path)
                .ok()?
                .take(8 << 10)
                .read_to_end(&mut data)
                .ok()?;
            let text = decode(&data);
            text.lines()
                .map(|l| l.trim_start_matches(['#', ' ']).to_owned())
                .collect()
        }
    };
    pick(&lines)
}

/// 从开头几行里选出像标题的一行。
fn pick(lines: &[String]) -> Option<String> {
    lines
        .iter()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .take(6)
        .find_map(|l| tidy(&l))
}

fn tidy(line: &str) -> Option<String> {
    let n = line.chars().count();
    let letters = line.chars().filter(|c| c.is_alphabetic()).count();
    // 过短的是编号或表头，过长或带句号的是正文，带冒号的是“编号：”之类的栏目。
    if !(4..=60).contains(&n)
        || letters < 3
        || line.contains(['。', '：', ':', '；', ';', '\u{fffd}'])
    {
        return None;
    }
    // 字体编码无法还原时会得到生僻符号，不能拿来命名。
    let readable = |c: char| {
        c.is_ascii_graphic()
            || c == ' '
            || matches!(c, '\u{4e00}'..='\u{9fff}' | '\u{3000}'..='\u{30ff}' | '\u{ff00}'..='\u{ffef}'
                | '\u{ac00}'..='\u{d7a3}' | '\u{c0}'..='\u{24f}' | '\u{2010}'..='\u{2027}' | '·')
    };
    if !line.chars().all(readable) {
        return None;
    }
    // “房 屋 租 赁 合 同”这样逐字拉开的标题，去掉中间的空格。
    let spaced = line
        .split(' ')
        .all(|w| w.chars().count() == 1 && !w.is_ascii());
    let out: String = line
        .chars()
        .filter(|c| !(spaced && *c == ' '))
        .map(|c| if "<>:\"/\\|?*".contains(c) { ' ' } else { c })
        .collect();
    let out: String = out.trim().chars().take(40).collect();
    let out = out
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_owned();
    (out.chars().count() >= 4).then_some(out)
}

/// 电子发票的版式固定，但文字顺序不一定，按栏目名称识别。
fn invoice(text: &str) -> Option<String> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{20}\b").unwrap());
    let flat: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if !flat.contains("发票号码") || !(flat.contains("价税合计") || flat.contains("税额"))
    {
        return None;
    }
    Some(match NUMBER.find(text) {
        Some(n) => format!("电子发票_{}", n.as_str()),
        None => "电子发票".into(),
    })
}

/// 读取压缩包格式的 Office 文档里的一个部分。
fn part(path: &Path, name: &str) -> Option<String> {
    let mut zip = zip::ZipArchive::new(BufReader::new(File::open(path).ok()?)).ok()?;
    let mut data = Vec::new();
    zip.by_name(name)
        .ok()?
        .take(LIMIT)
        .read_to_end(&mut data)
        .ok()?;
    Some(String::from_utf8_lossy(&data).into_owned())
}

/// 取出 XML 里前几段不为空的文字。只认固定的标签，不需要完整解析。
fn paragraphs(xml: &str, block: &str, text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    for b in xml.split(&format!("</{block}>")) {
        let mut line = String::new();
        let mut rest = b;
        while let Some(i) = rest.find(&format!("<{text}")) {
            rest = &rest[i + 1 + text.len()..];
            // `<w:t` 也会匹配到 `<w:tab/>`、`<w:tbl>`。
            if !rest.starts_with(['>', ' ']) {
                continue;
            }
            let Some(start) = rest.find('>') else { break };
            if rest[..start].ends_with('/') {
                continue;
            }
            let Some(end) = rest[start..].find("</") else {
                break;
            };
            line.push_str(&unescape(&rest[start + 1..start + end]));
            rest = &rest[start + end..];
        }
        if !line.trim().is_empty() {
            out.push(line);
            if out.len() == max {
                break;
            }
        }
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// PDF 第一页的文字。解析放在单独的线程里，遇到损坏的文件出错或卡住都不影响其他文件。
fn pdf_text(path: &Path) -> Option<String> {
    if path.metadata().ok()?.len() > PDF_LIMIT {
        return None;
    }
    let (tx, rx) = crossbeam_channel::bounded(1);
    let path = path.to_owned();
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || {
            let text = std::panic::catch_unwind(|| {
                let doc = lopdf::Document::load(&path).ok()?;
                let first = *doc.get_pages().keys().next()?;
                doc.extract_text(&[first]).ok()
            });
            let _ = tx.send(text.ok().flatten());
        })
        .ok()?;
    rx.recv_timeout(Duration::from_secs(8)).ok()?
}

fn decode(data: &[u8]) -> String {
    if let Some((enc, _)) = encoding_rs::Encoding::for_bom(data) {
        return enc.decode(data).0.into_owned();
    }
    // 末尾可能正好截断在一个字的中间，不能因此判断成别的编码。
    match std::str::from_utf8(data) {
        Ok(s) => s.to_owned(),
        Err(e) if data.len() - e.valid_up_to() < 4 => {
            String::from_utf8_lossy(&data[..e.valid_up_to()]).into_owned()
        }
        Err(_) => encoding_rs::GB18030.decode(data).0.into_owned(),
    }
}

pub fn has_taken_date(name: &str) -> bool {
    matches!(
        extension(name).unwrap_or("").to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "heic" | "heif" | "png" | "webp"
    )
}

/// 照片的拍摄时间。文件的修改时间在复制、下载、编辑之后会变，拍摄时间不会。
pub fn taken(path: &Path) -> Option<FileDate> {
    let mut file = BufReader::new(File::open(path).ok()?);
    let data = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        exif::Reader::new().read_from_container(&mut file).ok()
    }));
    let data = data.ok()??;
    let field = data.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)?;
    let exif::Value::Ascii(text) = &field.value else {
        return None;
    };
    let t = exif::DateTime::from_ascii(text.first()?).ok()?;
    let ok =
        (1990..=2100).contains(&t.year) && (1..=12).contains(&t.month) && (1..=31).contains(&t.day);
    ok.then_some(FileDate {
        year: t.year as i32,
        month: t.month as u32,
        day: Some(t.day as u32),
        time: Some((t.hour as u32, t.minute as u32, t.second as u32)),
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    pub fn office(path: &Path, part: &str, xml: &str) {
        let mut z = zip::ZipWriter::new(File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        z.start_file(part, opts).unwrap();
        z.write_all(xml.as_bytes()).unwrap();
        z.finish().unwrap();
    }

    #[test]
    fn office_titles() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("a.docx");
        office(
            &p,
            "word/document.xml",
            "<w:body><w:p><w:r><w:t>编号：2024-01</w:t></w:r></w:p><w:p/><w:p><w:pPr><w:tabs/></w:pPr>\
             <w:r><w:t xml:space=\"preserve\">房 屋 租 赁 </w:t><w:tab/></w:r><w:r><w:t>合 同</w:t></w:r></w:p>\
             <w:p><w:r><w:t>甲方：张三。</w:t></w:r></w:p></w:body>",
        );
        assert_eq!(title(&p).unwrap(), "房屋租赁合同");
        let p = t.path().join("a.xlsx");
        office(
            &p,
            "xl/sharedStrings.xml",
            "<sst><si><t>姓名</t></si><si><t>身份证号码</t></si></sst>",
        );
        assert_eq!(title(&p), None);
        office(
            &p,
            "xl/sharedStrings.xml",
            "<sst><si><r><t>5月工资表 A&amp;B</t></r></si></sst>",
        );
        assert_eq!(title(&p).unwrap(), "5月工资表 A&B");
        let p = t.path().join("a.pptx");
        office(
            &p,
            "ppt/slides/slide1.xml",
            "<a:p><a:r><a:t>项目</a:t></a:r><a:r><a:t>总结汇报</a:t></a:r></a:p>",
        );
        assert_eq!(title(&p).unwrap(), "项目总结汇报");
        // 假的、损坏的文件不影响使用。
        for bad in ["b.docx", "b.pdf"] {
            let p = t.path().join(bad);
            std::fs::write(&p, "%PDF-1.7 not really").unwrap();
            assert_eq!(title(&p), None);
        }
    }

    #[test]
    fn plain_text_in_any_encoding() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("a.txt");
        std::fs::write(&p, encoding_rs::GBK.encode("\r\n会议纪要 第3次\r\n正文").0).unwrap();
        assert_eq!(title(&p).unwrap(), "会议纪要 第3次");
        std::fs::write(&p, "# 读书笔记/2024").unwrap();
        assert_eq!(title(&p).unwrap(), "读书笔记 2024");
        std::fs::write(&p, "这是一句完整的话。后面还有。").unwrap();
        assert_eq!(title(&p), None);
    }

    #[test]
    fn pdf_titles() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        assert_eq!(title(&data.join("contract.pdf")).unwrap(), "设备采购合同");
        assert_eq!(
            title(&data.join("invoice.pdf")).unwrap(),
            "电子发票_24312000000012345678"
        );
    }

    #[test]
    fn photo_dates() {
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let d = taken(&data.join("photo.jpg")).unwrap();
        assert_eq!((d.year, d.month, d.day), (2021, 7, Some(9)));
        assert!(taken(&data.join("contract.pdf")).is_none());
    }
}
