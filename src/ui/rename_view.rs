//! 整理页的“批量改名”：左边填怎么改，右边马上显示结果。

use super::organize_view::Preview;
use super::search_view::chip;
use super::task::Task;
use super::{Env, empty_state, format, theme};
use crate::organize::Plan;
use crate::rename::{self, Case, Items, Options, Source, VARIABLES};
use eframe::egui::{self, DragValue, Frame, Grid, Margin, RichText, Spinner, TextEdit, Ui, vec2};
use std::collections::HashMap;
use std::path::PathBuf;

/// 常用的格式。
const FORMATS: &[(&str, &str)] = &[
    ("原名", "{原名}"),
    ("原名_序号", "{原名}_{序号}"),
    ("日期_序号", "{日期}_{序号}"),
    ("日期 原名", "{日期} {原名}"),
    ("文件夹_原名", "{文件夹}_{原名}"),
];

#[derive(Default)]
pub struct RenameView {
    /// 从搜索结果里选中的几项；没有时改整个文件夹。
    list: Option<Vec<PathBuf>>,
    options: Options,
    folders: bool,
    items: Option<Items>,
    /// 当前读取的是哪里、有没有读日期。
    loaded: Option<(Source, bool)>,
    task: Option<Task<Result<Items, String>>>,
    chosen: HashMap<PathBuf, bool>,
    preview: Option<Result<Preview, String>>,
    /// 上次预览用的选项。
    shown: Option<Options>,
}

impl RenameView {
    /// 改选中的这几项。
    pub fn set_list(&mut self, list: Vec<PathBuf>) {
        self.list = Some(list);
        self.reload();
    }

    pub fn selected(&self) -> Option<usize> {
        self.list.as_ref().map(Vec::len)
    }

    pub fn clear_list(&mut self) {
        self.list = None;
        self.reload();
    }

    /// 文件有变动，重新读取。
    pub fn reload(&mut self) {
        self.loaded = None;
        self.chosen.clear();
    }

    /// 返回 true 表示选项有变化。
    pub fn options(&mut self, ui: &mut Ui) -> bool {
        let before = (self.options.clone(), self.folders);
        let o = &mut self.options;
        let wide = |hint: &str| (hint.to_owned(), f32::INFINITY);
        let field = |ui: &mut Ui, text: &mut String, (hint, width): (String, f32)| {
            ui.add(
                TextEdit::singleline(text)
                    .hint_text(hint)
                    .desired_width(width),
            )
        };
        if self.list.is_none() {
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.folders, false, "改文件的名字");
                ui.radio_value(&mut self.folders, true, "改文件夹的名字");
            });
        }
        ui.add_space(6.0);
        ui.label(theme::title("查找替换", 15.0));
        field(ui, &mut o.find, wide("查找"));
        field(ui, &mut o.replace, wide("替换为（留空就是删掉）"));
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut o.match_case, "区分大小写");
            ui.checkbox(&mut o.regex, "正则表达式")
                .on_hover_text("例如查找 (\\d+)-(\\d+)，替换为 $2-$1");
        });
        if !self.folders {
            ui.checkbox(&mut o.extension, "连同扩展名一起改");
        }

        ui.add_space(6.0);
        ui.label(theme::title("新名字", 15.0));
        field(ui, &mut o.format, wide("{原名}")).on_hover_ui(|ui| {
            Grid::new("rename-vars").num_columns(2).show(ui, |ui| {
                for (name, meaning) in VARIABLES {
                    ui.monospace(*name);
                    ui.weak(*meaning);
                    ui.end_row();
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            for (name, format) in FORMATS {
                if chip(ui, o.format == *format, name, None).clicked() {
                    o.format = (*format).into();
                }
            }
        });
        if o.format.contains("{序号}") {
            ui.horizontal(|ui| {
                ui.label("从");
                ui.add(DragValue::new(&mut o.start).range(0..=1_000_000));
                ui.label("开始，写成");
                ui.add(DragValue::new(&mut o.digits).range(1..=8));
                ui.label("位数");
            });
            ui.horizontal(|ui| {
                ui.radio_value(&mut o.by_date, false, "按名称编号");
                ui.radio_value(&mut o.by_date, true, "按时间编号");
            });
        }
        ui.horizontal(|ui| {
            for (case, label) in [
                (Case::Keep, "大小写不变"),
                (Case::Lower, "全部小写"),
                (Case::Upper, "全部大写"),
            ] {
                ui.radio_value(&mut o.case, case, label);
            }
        });

        ui.add_space(6.0);
        ui.label(theme::title("只改这些", 15.0));
        field(ui, &mut o.only, wide("全部。也可以写 ext:jpg 或 合同"))
            .on_hover_text("写法与搜索框相同，例如 type:图片、size:>10mb、旅行 ext:jpg");
        before != (self.options.clone(), self.folders)
    }

    fn refresh(&mut self, ctx: &egui::Context, folder: &str, recurse: bool) {
        if let Some(done) = Task::take(&mut self.task) {
            match done.unwrap_or_else(|| Err("内部错误，没有读取成功".into())) {
                Ok(items) => self.items = Some(items),
                Err(e) => {
                    self.items = None;
                    self.preview = Some(Err(e));
                }
            }
            self.shown = None;
        }
        let source = match &self.list {
            Some(l) => Source::List(l.clone()),
            None => Source::Folder {
                dir: PathBuf::from(folder.trim()),
                recurse: recurse && !self.folders,
                folders: self.folders,
            },
        };
        let dates = self.options.needs_dates();
        // 读过日期的，不需要日期时也能用。
        let fresh = self
            .loaded
            .as_ref()
            .is_some_and(|(s, d)| *s == source && (*d || !dates));
        if !fresh {
            if let Some(t) = &self.task {
                t.cancel();
            }
            if self.loaded.as_ref().is_some_and(|(s, _)| *s != source) {
                self.chosen.clear();
            }
            self.loaded = Some((source.clone(), dates));
            self.items = None;
            self.preview = None;
            self.task = Some(Task::spawn(ctx, "正在读取文件", 0, move |p| {
                rename::collect(&source, dates, p).map_err(|e| e.to_string())
            }));
        }
        if let Some(items) = &self.items
            && self.shown.as_ref() != Some(&self.options)
        {
            let next = rename::preview(items, &self.chosen, &self.options);
            let next = next.map_err(|e| e.to_string()).map(Preview::new);
            self.preview = Some(match (self.preview.take(), next) {
                (Some(Ok(old)), Ok(mut new)) => {
                    new.keep_open(&old);
                    Ok(new)
                }
                (_, next) => next,
            });
            self.shown = Some(self.options.clone());
        }
    }

    /// 还没有填写怎么改，或者没有名字会变。
    pub fn is_idle(&self) -> bool {
        self.task.is_none()
            && match &self.preview {
                Some(Ok(p)) => p.plan.moves.is_empty(),
                Some(Err(_)) => false,
                None => true,
            }
    }

    /// 返回用户确认要执行的改名。
    pub fn show(
        &mut self,
        ui: &mut Ui,
        env: &mut Env<'_>,
        folder: &str,
        recurse: bool,
    ) -> Option<Plan> {
        self.refresh(ui.ctx(), folder, recurse);
        if self.task.is_some() {
            ui.horizontal(|ui| {
                ui.add(Spinner::new().size(18.0));
                ui.label("正在读取文件");
            });
            return None;
        }
        let total = self.items.as_ref().map_or(0, |i| i.items.len());
        let ignored = self.items.as_ref().map_or(0, |i| i.ignored);
        match &mut self.preview {
            None => None,
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().warn_fg_color, &*e);
                None
            }
            Some(Ok(pv)) if pv.plan.moves.is_empty() => {
                let text = match (total, self.folders) {
                    (0, false) => "这里没有可以改名的文件".into(),
                    (0, true) => "这里没有可以改名的文件夹".into(),
                    (n, _) => format!("共 {} 项", format::count(n)),
                };
                ui.label(RichText::new(text).size(16.0));
                if total > 0 {
                    ui.weak(
                        "在左边填写要怎么改，这里马上显示改好的样子。点“改名”之前不会动任何文件。",
                    );
                } else if ignored > 0 {
                    ui.weak("隐藏文件、系统文件夹和聊天软件里的文件不能在这里改名。");
                }
                ui.add_space(12.0);
                None
            }
            Some(Ok(pv)) => {
                let on = pv.plan.moves.iter().filter(|m| m.enabled).count();
                let off = pv.plan.moves.len() - on;
                ui.label(theme::title("改名后的样子", 15.0));
                let mut notes = Vec::new();
                for (n, text) in [(pv.plan.in_place, "名字不变"), (off, "不会改，原因见右边")]
                {
                    if n > 0 {
                        notes.push(format!("{} 个{text}", format::count(n)));
                    }
                }
                if !notes.is_empty() {
                    ui.weak(notes.join("　"));
                }
                let mut run = false;
                egui::Panel::bottom("rename-run")
                    .frame(Frame::NONE.inner_margin(Margin::symmetric(0, 8)))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let label = format!("改名 {} 项", format::count(on));
                            run = theme::primary(ui, on > 0, &label, 180.0).clicked();
                            ui.weak("之后可以随时撤销");
                        });
                    });
                let before: Vec<bool> = pv.plan.moves.iter().map(|m| m.enabled).collect();
                pv.rows(ui, env);
                // 勾选变了，编号和重名也要跟着重新计算。
                for (m, was) in pv.plan.moves.iter().zip(before) {
                    if m.enabled != was {
                        self.chosen.insert(m.src.clone(), m.enabled);
                        self.shown = None;
                    }
                }
                if self.shown.is_none() {
                    ui.request_repaint();
                }
                if !run {
                    return None;
                }
                self.loaded = None;
                self.chosen.clear();
                self.preview.take().and_then(Result::ok).map(|p| p.plan)
            }
        }
    }

    pub fn nothing(ui: &mut Ui) {
        empty_state(ui, "在左边填写要怎么改", "改名之后可以随时撤销");
    }
}
