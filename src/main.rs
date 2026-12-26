// 发布版不显示控制台窗口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use autofix::{autosort, config, launch::Launch, platform, ui::App};
use eframe::{NativeOptions, Renderer, egui};

const TITLE: &str = "autofix 文件搜索与整理";

fn options(renderer: Renderer) -> NativeOptions {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .expect("内置图标有效");
    NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([860.0, 520.0])
            .with_icon(icon),
        renderer,
        centered: true,
        ..Default::default()
    }
}

fn run(renderer: Renderer, launch: &Launch) -> eframe::Result {
    let launch = launch.clone();
    eframe::run_native(
        "autofix",
        options(renderer),
        Box::new(|cc| Ok(Box::new(App::new(cc, launch)))),
    )
}

/// 发布版没有控制台，把崩溃信息写进文件方便排查。
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = config::data_dir() {
            let _ = std::fs::create_dir_all(&dir);
            let trace = std::backtrace::Backtrace::force_capture();
            let _ = std::fs::write(dir.join("crash.log"), format!("{info}\n{trace}"));
        }
        default(info);
    }));
}

/// 按设置取得管理员权限。返回 true 表示已经由新的进程接手。
#[cfg(windows)]
fn elevate(launch: &Launch) -> bool {
    // 重启过一次还没有权限，说明用户拒绝了或系统不允许，就用普通权限继续。
    if launch.elevated || launch.directx || platform::is_elevated() || !platform::can_elevate() {
        return false;
    }
    let next = Launch {
        elevated: true,
        ..launch.clone()
    };
    config::Config::load().elevate && platform::restart_elevated(&next.command_line())
}

#[cfg(windows)]
fn main() {
    platform::prepare_process();
    log_panics();
    if std::env::args().any(|a| a == autosort::ARG) {
        return autosort::background();
    }
    let launch = Launch::parse(std::env::args().skip(1));
    if elevate(&launch) {
        return;
    }
    // 远程桌面、虚拟机或缺少显卡驱动时没有可用的 OpenGL，换成 DirectX 重新启动一次。
    // 窗口系统在一个进程里只能初始化一次，所以需要新开进程。
    let error = if launch.directx {
        match run(Renderer::Wgpu, &launch) {
            Ok(()) => return,
            Err(e) => e.to_string(),
        }
    } else {
        let Err(first) = run(Renderer::Glow, &launch) else {
            return;
        };
        let next = Launch {
            directx: true,
            ..launch
        };
        let again = std::env::current_exe()
            .and_then(|exe| std::process::Command::new(exe).args(next.args()).spawn());
        if again.is_ok() {
            return;
        }
        first.to_string()
    };
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(TITLE)
        .set_description(format!("无法打开窗口，请更新显卡驱动后重试。\n\n{error}"))
        .show();
}

#[cfg(not(windows))]
fn main() -> eframe::Result {
    platform::prepare_process();
    log_panics();
    if std::env::args().any(|a| a == autosort::ARG) {
        autosort::background();
        return Ok(());
    }
    run(Renderer::Glow, &Launch::parse(std::env::args().skip(1)))
}
