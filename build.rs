fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    windows_resources();
    #[cfg(not(windows))]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_resources();
    }
}

fn windows_resources() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico")
        .set("ProductName", "autofix")
        .set("FileDescription", "autofix 文件搜索与整理")
        // 简体中文
        .set_language(0x0804)
        .set_manifest(include_str!("assets/autofix.manifest"));
    if let Err(e) = res.compile() {
        println!("cargo:warning=未能写入图标和版本信息：{e}");
    }
}
