//! 导出软件清单，重装系统或换电脑时照着装回来。

use crate::software::Item;

fn rows(items: &[&Item]) -> Vec<[String; 7]> {
    let row = |it: &&Item| {
        let app = it.app.clone().unwrap_or_default();
        [
            it.name.clone(),
            app.version,
            app.publisher,
            app.installed.map_or(String::new(), |d| d.to_string()),
            if it.size > 0 {
                format!("{:.1}", it.size as f64 / 1048576.0)
            } else {
                String::new()
            },
            it.path
                .as_ref()
                .map_or(String::new(), |p| p.to_string_lossy().into_owned()),
            app.website.unwrap_or_default(),
        ]
    };
    items.iter().map(row).collect()
}

const TITLES: [&str; 7] = [
    "名称",
    "版本",
    "发布者",
    "安装日期",
    "大小（MB）",
    "位置",
    "网站",
];

/// 表格文件，可以用 Excel 或 WPS 打开。
pub fn csv(items: &[&Item]) -> String {
    let cell = |t: &str| {
        // 表格软件会把这些开头的内容当成公式执行。
        let guard = if t.starts_with(['=', '+', '-', '@', '\t', '\r']) {
            "'"
        } else {
            ""
        };
        format!("\"{guard}{}\"", t.replace('"', "\"\""))
    };
    let line = |r: &[String]| r.iter().map(|t| cell(t)).collect::<Vec<_>>().join(",");
    // 开头的标记让 Excel 按 UTF-8 读取，否则中文会乱码。
    let mut out = format!("\u{feff}{}\r\n", line(&TITLES.map(String::from)));
    for r in rows(items) {
        out += &line(&r);
        out += "\r\n";
    }
    out
}

/// 网页，用浏览器打开。
pub fn html(items: &[&Item], date: &str) -> String {
    let esc = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut body = String::new();
    for r in rows(items) {
        body += "<tr>";
        for (i, t) in r.iter().enumerate() {
            let t = esc(t);
            body += &match i {
                6 if t.starts_with("http") => {
                    format!("<td><a href=\"{t}\" rel=\"noreferrer\">{t}</a></td>")
                }
                4 => format!("<td class=\"n\">{t}</td>"),
                _ => format!("<td>{t}</td>"),
            };
        }
        body += "</tr>\n";
    }
    let head = TITLES.map(|t| format!("<th>{t}</th>")).concat();
    let n = items.len();
    format!(
        "<!DOCTYPE html>\n<html lang=\"zh-CN\">\n<head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width\"><title>软件清单 {date}</title>\n<style>\
body{{font:15px/1.6 'Microsoft YaHei',sans-serif;margin:2rem;color:#222;background:#fff}}\
table{{border-collapse:collapse}}th,td{{padding:.35rem .8rem;border-bottom:1px solid #ddd;\
text-align:left;vertical-align:top}}.n{{text-align:right;font-variant-numeric:tabular-nums}}\
th{{position:sticky;top:0;background:#f4f4f4}}</style></head>\n<body>\n\
<h1>软件清单</h1>\n<p>{date}，共 {n} 个</p>\n<table>\n<tr>{head}</tr>\n{body}</table>\n</body>\n</html>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::software::{Advice, Kind, Registered, Verdict};

    #[test]
    fn exports_are_safe_to_open() {
        let it = Item {
            name: "=A \"1\" <b>".into(),
            detail: String::new(),
            path: None,
            size: 3 << 20,
            kind: Kind::Installed,
            advice: Advice {
                verdict: Verdict::Fixed,
                reason: String::new(),
                tip: String::new(),
            },
            app: Some(Registered {
                version: "1.0".into(),
                website: Some("https://x.com/?a=1&b=\"2".into()),
                ..Default::default()
            }),
        };
        let csv = csv(&[&it]);
        assert!(csv.starts_with('\u{feff}'));
        assert!(csv.contains("\"'=A \"\"1\"\" <b>\",\"1.0\",\"\",\"\",\"3.0\""));
        let html = html(&[&it], "2026-01-01");
        assert!(html.contains("<td>=A &quot;1&quot; &lt;b&gt;</td>"));
        assert!(html.contains("href=\"https://x.com/?a=1&amp;b=&quot;2\""));
        assert!(!html.contains("<b>"));
    }
}
