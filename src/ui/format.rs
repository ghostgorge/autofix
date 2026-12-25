//! 数字、大小和时间的显示格式。

use chrono::{Local, TimeZone};

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    // 999.5 会显示成 “1000”，提前进位。
    while v >= 999.5 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    match u {
        0 => format!("{bytes} B"),
        _ if v < 9.995 => format!("{v:.2} {}", UNITS[u]),
        _ if v < 99.95 => format!("{v:.1} {}", UNITS[u]),
        _ => format!("{v:.0} {}", UNITS[u]),
    }
}

pub fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn time(secs: u32) -> String {
    if secs == 0 {
        return String::new();
    }
    Local
        .timestamp_opt(secs as i64, 0)
        .earliest()
        .map_or_else(String::new, |t| t.format("%Y-%m-%d %H:%M").to_string())
}

pub fn percent(part: u64, whole: u64) -> String {
    if whole == 0 {
        return "0%".into();
    }
    let p = part as f64 * 100.0 / whole as f64;
    if p >= 9.95 {
        format!("{p:.0}%")
    } else {
        format!("{p:.1}%")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(999), "999 B");
        assert_eq!(size(1000), "0.98 KB");
        assert_eq!(size(1536), "1.50 KB");
        assert_eq!(size(10 << 20), "10.0 MB");
        assert_eq!(size(123 << 30), "123 GB");
        assert_eq!(size(u64::MAX), "16777216 TB");
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1234567), "1,234,567");
        assert_eq!(percent(1, 3), "33%");
        assert_eq!(percent(1, 200), "0.5%");
        assert_eq!(percent(1, 0), "0%");
    }
}
