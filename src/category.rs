//! 按扩展名给文件归类。搜索、空间图和整理功能共用同一份分类表。

use serde::{Deserialize, Serialize};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Category {
    Image = 0,
    Video = 1,
    Audio = 2,
    Document = 3,
    Archive = 4,
    Code = 5,
    Program = 6,
    Design = 7,
    Other = 8,
}

impl Category {
    pub const ALL: [Category; 9] = [
        Category::Image,
        Category::Video,
        Category::Audio,
        Category::Document,
        Category::Archive,
        Category::Code,
        Category::Program,
        Category::Design,
        Category::Other,
    ];

    pub fn from_u8(v: u8) -> Category {
        Self::ALL
            .get(v as usize)
            .copied()
            .unwrap_or(Category::Other)
    }

    /// 显示名，同时也是“按类型整理”时创建的文件夹名。
    pub fn label(self) -> &'static str {
        match self {
            Category::Image => "图片",
            Category::Video => "视频",
            Category::Audio => "音频",
            Category::Document => "文档",
            Category::Archive => "压缩包",
            Category::Code => "代码",
            Category::Program => "程序",
            Category::Design => "设计",
            Category::Other => "其他",
        }
    }

    /// 解析 `type:` 后面的名字，中英文都接受。
    pub fn parse(s: &str) -> Option<Category> {
        Some(match s {
            "图片" | "照片" | "image" | "images" | "pic" | "picture" | "photo" => {
                Category::Image
            }
            "视频" | "电影" | "video" | "videos" | "movie" => Category::Video,
            "音频" | "音乐" | "audio" | "music" => Category::Audio,
            "文档" | "doc" | "docs" | "document" | "documents" => Category::Document,
            "压缩包" | "压缩" | "zip" | "archive" | "archives" => Category::Archive,
            "代码" | "code" => Category::Code,
            "程序" | "软件" | "exe" | "program" | "programs" => Category::Program,
            "设计" | "design" => Category::Design,
            "其他" | "other" => Category::Other,
            _ => return None,
        })
    }

    pub fn of_name(name: &str) -> Category {
        extension(name).map_or(Category::Other, Self::of_ext)
    }

    pub fn of_ext(ext: &str) -> Category {
        // 常见扩展名都很短，放进栈上缓冲区转小写，避免每个文件都分配内存。
        let mut buf = [0u8; 12];
        let bytes = ext.as_bytes();
        if bytes.len() > buf.len() {
            return Category::Other;
        }
        for (dst, src) in buf.iter_mut().zip(bytes) {
            *dst = src.to_ascii_lowercase();
        }
        match &buf[..bytes.len()] {
            b"jpg" | b"jpeg" | b"jfif" | b"png" | b"gif" | b"bmp" | b"webp" | b"heic" | b"heif"
            | b"avif" | b"tif" | b"tiff" | b"ico" | b"svg" | b"raw" | b"cr2" | b"cr3" | b"nef"
            | b"arw" | b"dng" | b"orf" | b"rw2" | b"livp" => Category::Image,

            b"mp4" | b"mkv" | b"avi" | b"mov" | b"wmv" | b"flv" | b"webm" | b"m4v" | b"mpg"
            | b"mpeg" | b"rmvb" | b"rm" | b"3gp" | b"m2ts" | b"mts" | b"vob" | b"srt" | b"ass" => {
                Category::Video
            }

            b"mp3" | b"wav" | b"flac" | b"aac" | b"ogg" | b"m4a" | b"wma" | b"ape" | b"opus"
            | b"amr" | b"mid" | b"midi" | b"aiff" | b"ncm" | b"lrc" => Category::Audio,

            b"pdf" | b"doc" | b"docx" | b"xls" | b"xlsx" | b"xlsm" | b"ppt" | b"pptx" | b"txt"
            | b"md" | b"rtf" | b"csv" | b"odt" | b"ods" | b"odp" | b"wps" | b"et" | b"dps"
            | b"epub" | b"mobi" | b"azw3" | b"chm" | b"ofd" | b"caj" | b"xmind" | b"one"
            | b"eml" | b"msg" | b"tex" => Category::Document,

            b"zip" | b"rar" | b"7z" | b"tar" | b"gz" | b"tgz" | b"bz2" | b"xz" | b"zst"
            | b"cab" | b"iso" | b"img" | b"wim" | b"esd" | b"vhd" | b"vhdx" | b"vmdk" => {
                Category::Archive
            }

            b"c" | b"h" | b"cpp" | b"cc" | b"hpp" | b"cs" | b"java" | b"kt" | b"py" | b"ipynb"
            | b"js" | b"mjs" | b"ts" | b"tsx" | b"jsx" | b"vue" | b"go" | b"rs" | b"rb"
            | b"php" | b"swift" | b"lua" | b"r" | b"sql" | b"sh" | b"ps1" | b"bat" | b"cmd"
            | b"html" | b"htm" | b"css" | b"scss" | b"less" | b"json" | b"xml" | b"yaml"
            | b"yml" | b"toml" | b"ini" | b"sln" | b"vcxproj" | b"csproj" => Category::Code,

            b"exe" | b"msi" | b"msix" | b"appx" | b"dll" | b"sys" | b"ocx" | b"scr" | b"com"
            | b"apk" | b"ipa" | b"dmg" | b"deb" | b"rpm" | b"jar" | b"lib" | b"pdb" => {
                Category::Program
            }

            b"psd" | b"psb" | b"ai" | b"eps" | b"indd" | b"cdr" | b"sketch" | b"fig" | b"xd"
            | b"dwg" | b"dxf" | b"skp" | b"3ds" | b"max" | b"obj" | b"fbx" | b"stl" | b"blend"
            | b"step" | b"stp" | b"prproj" | b"aep" | b"ttf" | b"otf" | b"ttc" | b"woff"
            | b"woff2" => Category::Design,

            _ => Category::Other,
        }
    }
}

/// 不带点的扩展名。`.gitignore` 这种以点开头的文件视为没有扩展名。
pub fn extension(name: &str) -> Option<&str> {
    match name.rfind('.') {
        Some(0) | None => None,
        Some(i) if i + 1 == name.len() => None,
        Some(i) => Some(&name[i + 1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_extension() {
        assert_eq!(Category::of_name("假期.JPG"), Category::Image);
        assert_eq!(Category::of_name("a.b.Docx"), Category::Document);
        assert_eq!(Category::of_name(".gitignore"), Category::Other);
        assert_eq!(Category::of_name("noext"), Category::Other);
        assert_eq!(Category::of_name("trailing."), Category::Other);
        assert_eq!(Category::of_name("x.averyveryverylongext"), Category::Other);
    }

    #[test]
    fn labels_round_trip() {
        for c in Category::ALL {
            assert_eq!(Category::parse(c.label()), Some(c));
            assert_eq!(Category::from_u8(c as u8), c);
        }
    }
}
