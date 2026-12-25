use super::format;
use crate::scan::Progress;
use eframe::egui::{self, ProgressBar, Spinner, Ui};
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

/// 正在后台运行的任务。
pub struct Task<T> {
    label: &'static str,
    progress: Arc<Progress>,
    /// 总数已知时显示进度条。
    total: usize,
    /// 内部出错时为 `Some(None)`。
    result: Arc<Mutex<Option<Option<T>>>>,
}

impl<T: Send + 'static> Task<T> {
    pub fn spawn(
        ctx: &egui::Context,
        label: &'static str,
        total: usize,
        work: impl FnOnce(&Progress) -> T + Send + 'static,
    ) -> Task<T> {
        let progress = Arc::new(Progress::default());
        let result = Arc::new(Mutex::new(None));
        let (p, r, ctx) = (progress.clone(), result.clone(), ctx.clone());
        std::thread::spawn(move || {
            // 即使内部出错也要给出结果，否则界面会一直显示“进行中”。
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&p)));
            *r.lock() = Some(done.ok());
            ctx.request_repaint();
        });
        Task {
            label,
            progress,
            total,
            result,
        }
    }

    /// 已经结束时取出结果。
    pub fn take(slot: &mut Option<Task<T>>) -> Option<Option<T>> {
        let done = slot.as_ref()?.result.lock().take()?;
        *slot = None;
        Some(done)
    }

    pub fn cancel(&self) {
        self.progress.cancel.store(true, Relaxed);
    }

    /// 退出程序前调用：正在处理的那个文件必须做完，否则可能留下半个复制件。
    pub fn finish(&self) {
        self.cancel();
        for _ in 0..500 {
            if self.result.lock().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn show(&self, ui: &mut Ui) {
        let n = self.progress.items.load(Relaxed) as usize;
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.35);
            if self.total > 0 {
                ui.label(format!(
                    "{}　{} / {}",
                    self.label,
                    format::count(n),
                    format::count(self.total)
                ));
                ui.add(ProgressBar::new(n as f32 / self.total as f32).desired_width(320.0));
            } else {
                ui.add(Spinner::new().size(24.0));
                ui.label(self.label);
            }
            ui.add_space(8.0);
            if ui.button("取消").clicked() {
                self.cancel();
            }
        });
        ui.request_repaint_after(Duration::from_millis(100));
    }
}
