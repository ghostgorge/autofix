use super::clean_view::CleanView;
use super::{Action, Env, Tab, format, theme};
use crate::engine::Phase;
use crate::platform;
use eframe::egui::{
    self, Align, Button, Label, Layout, Margin, RichText, ScrollArea, Sense, Spinner, TextEdit, Ui,
    vec2,
};

#[derive(Default)]
pub struct HomeView {
    text: String,
    /// 上次清理的说明，进入首页时读取一次。
    last: Option<Option<String>>,
}

struct Card {
    title: String,
    main: String,
    note: String,
    button: &'static str,
    primary: bool,
}

impl HomeView {
    /// 清理之后需要重新读取记录。
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    /// `startup` 是开机启动项的数量，和其中可以停用的数量。
    pub fn show(
        &mut self,
        ui: &mut Ui,
        env: &mut Env<'_>,
        clean: &mut CleanView,
        startup: Option<(usize, usize)>,
    ) {
        ScrollArea::vertical()
            .id_salt("home")
            .auto_shrink(false)
            .show(ui, |ui| {
                let width = (ui.available_width() - 12.0).min(1080.0);
                let side = (ui.available_width() - 12.0 - width) / 2.0;
                ui.horizontal_top(|ui| {
                    ui.add_space(side.max(0.0));
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        self.body(ui, env, clean, startup);
                    });
                });
            });
    }

    fn body(
        &mut self,
        ui: &mut Ui,
        env: &mut Env<'_>,
        clean: &mut CleanView,
        startup: Option<(usize, usize)>,
    ) {
        ui.add_space(8.0);
        let edit = TextEdit::singleline(&mut self.text)
            .hint_text("搜索电脑里的所有文件")
            .font(egui::FontId::proportional(17.0))
            .margin(Margin::symmetric(14, 10))
            .desired_width(f32::INFINITY);
        if ui.add(edit).changed() && !self.text.trim().is_empty() {
            env.actions
                .push(Action::Search(std::mem::take(&mut self.text)));
        }
        ui.add_space(12.0);
        self.hero(ui, env, clean);
        ui.add_space(12.0);
        drives(ui, env);
        ui.add_space(12.0);
        if clean.overview.is_some() {
            cards(ui, env, clean, startup);
        }
    }

    fn hero(&mut self, ui: &mut Ui, env: &mut Env<'_>, clean: &mut CleanView) {
        let last = self
            .last
            .get_or_insert_with(|| clean.last_cleaned())
            .clone();
        panel(ui, |ui| {
            ui.set_min_height(56.0);
            ui.horizontal(|ui| {
                ui.set_min_height(56.0);
                let ready = env.shared.status.lock().phase == Phase::Ready;
                if clean.overview.is_none() || clean.busy() {
                    ui.add(Spinner::new().size(22.0));
                    ui.vertical(|ui| {
                        ui.add_space(6.0);
                        ui.label(theme::title(
                            if ready {
                                "正在检查电脑"
                            } else {
                                "正在建立文件索引"
                            },
                            18.0,
                        ));
                        ui.weak("只查看，不会改动任何文件");
                    });
                    return;
                }
                let (count, bytes) = clean.safe();
                ui.vertical(|ui| {
                    ui.add_space(6.0);
                    let text = if count > 0 {
                        format!("可以放心清理 {}", format::size(bytes))
                    } else {
                        "没有需要清理的垃圾文件".into()
                    };
                    ui.label(theme::title(text, 20.0));
                    let note = "缓存和临时文件，软件需要时会自动重新生成";
                    ui.weak(last.as_deref().unwrap_or(note));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::primary(ui, count > 0, "一键清理", 130.0).clicked() {
                        clean.clean_safe();
                        env.actions.push(Action::Go(Tab::Clean));
                    }
                    if ui.button("查看明细").clicked() {
                        env.actions.push(Action::Go(Tab::Clean));
                    }
                    if ui.button("重新检查").clicked() {
                        clean.scan(env);
                    }
                    if clean.needs_admin()
                        && platform::can_elevate()
                        && ui
                            .button("获取管理员权限")
                            .on_hover_text("可以多清理系统目录里的垃圾，扫描也更快")
                            .clicked()
                    {
                        env.actions.push(Action::Elevate);
                    }
                });
            });
        });
    }
}

fn panel<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    let v = ui.visuals();
    egui::Frame::new()
        .fill(v.extreme_bg_color)
        .corner_radius(10)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn drives(ui: &mut Ui, env: &mut Env<'_>) {
    let list: Vec<_> = env.drives.iter().filter(|d| d.total > 0).take(8).collect();
    if list.is_empty() {
        return;
    }
    let per_row = list.len().min(4);
    let dark = ui.visuals().dark_mode;
    for row in list.chunks(per_row) {
        ui.columns(per_row, |cols| {
            for (ui, d) in cols.iter_mut().zip(row) {
                let label = if d.label.is_empty() {
                    "本地磁盘"
                } else {
                    &d.label
                };
                ui.add(Label::new(format!("{label}　{}", d.root)).truncate());
                let size = vec2(ui.available_width(), 10.0);
                let (rect, r) = ui.allocate_exact_size(size, Sense::click());
                let used = 1.0 - d.free as f32 / d.total as f32;
                let mut fill = rect;
                fill.set_width((rect.width() * used).max(4.0));
                let full = d.free < d.total / 10;
                let color = if full {
                    ui.visuals().error_fg_color
                } else {
                    theme::accent(dark)
                };
                ui.painter().rect_filled(rect, 5.0, theme::track(dark));
                ui.painter().rect_filled(fill, 5.0, color);
                let full = if full { "，空间不足" } else { "" };
                ui.weak(format!(
                    "剩余 {}，共 {}{full}",
                    format::size(d.free),
                    format::size(d.total)
                ));
                let r = r.on_hover_cursor(egui::CursorIcon::PointingHand);
                if r.on_hover_text("查看是什么占用了空间").clicked() {
                    env.actions.push(Action::ShowSpace(d.root.clone().into()));
                }
            }
        });
        ui.add_space(6.0);
    }
}

fn cards(ui: &mut Ui, env: &mut Env<'_>, clean: &mut CleanView, startup: Option<(usize, usize)>) {
    let Some(o) = clean.overview.clone() else {
        return;
    };
    let count = |n: usize| format::count(n);
    let mut list: Vec<(Card, Action)> = Vec::new();
    if o.chat.files > 0 {
        list.push((
            Card {
                title: format!("{}里收到的文件", o.chat_apps.join("、")),
                main: format!(
                    "{} 个文件，{}",
                    count(o.chat.files),
                    format::size(o.chat.bytes)
                ),
                note: format!(
                    "散落在 {} 个文件夹里。整理时复制，聊天里仍能打开。",
                    count(o.chat_dirs)
                ),
                button: "整理",
                primary: true,
            },
            Action::OrganizeChat,
        ));
    }
    for (name, path, pile) in o.loose.iter().filter(|l| l.2.files > 0) {
        list.push((
            Card {
                title: format!("“{name}”文件夹"),
                main: format!(
                    "{} 个文件没有归类，{}",
                    count(pile.files),
                    format::size(pile.bytes)
                ),
                note: if *name == "下载" {
                    "按类型、名称和内容分好，可以撤销。以后新下载的也能自动归类。".into()
                } else {
                    "按类型、名称和内容分到各自的文件夹，可以撤销。".into()
                },
                button: "整理",
                primary: pile.files >= 20,
            },
            Action::Organize(path.clone()),
        ));
    }
    let twins = clean.twins();
    list.push((
        Card {
            title: "重复文件".into(),
            main: match twins {
                None => "还没有查找".into(),
                Some((0, _)) => "没有发现重复文件".into(),
                Some((n, b)) => format!("多出 {} 份，占用 {}", count(n as usize), format::size(b)),
            },
            note: "比较文件内容，找出一模一样的。每组至少保留一份。".into(),
            button: if twins.is_some_and(|t| t.0 > 0) {
                "查看"
            } else {
                "查找"
            },
            primary: false,
        },
        Action::Twins,
    ));
    const PERSONAL: &[&str] = &["installers", "large", "partial", "leftovers", "empty-dirs"];
    let (n, b) = clean.sum(PERSONAL);
    if n > 0 {
        list.push((
            Card {
                title: "大文件、安装包和下载残留".into(),
                main: format!("{} 项，{}", count(n as usize), format::size(b)),
                note: "由你决定哪些不再需要，删除后进回收站。".into(),
                button: "查看",
                primary: false,
            },
            Action::Review(PERSONAL),
        ));
    }
    let (n, b) = clean.sum(&["chat-cache", "chat-media"]);
    if n > 0 {
        list.push((
            Card {
                title: "旧的聊天图片、视频和缓存".into(),
                main: format!("{} 个文件，{}", count(n as usize), format::size(b)),
                note: "只列出半年以前的。不会碰聊天记录和文档。".into(),
                button: "查看",
                primary: false,
            },
            Action::Review(&["chat-cache", "chat-media"]),
        ));
    }
    list.push((
        Card {
            title: "开机启动".into(),
            main: match startup {
                None => "正在检查".into(),
                Some((0, _)) => "没有软件随开机启动".into(),
                Some((n, 0)) => format!("{n} 项，都建议保留"),
                Some((n, spare)) => format!("{n} 项，其中 {spare} 项可以停用"),
            },
            note: "少几个开机就启动的软件，开机更快，也省内存。随时可以恢复。".into(),
            button: "查看",
            primary: false,
        },
        Action::Startup,
    ));
    list.push((
        Card {
            title: "文件删不掉？".into(),
            main: "查出是谁在占用".into(),
            note: "提示“文件正在使用”时，看看是哪个软件打开着它，直接关掉。".into(),
            button: "查找",
            primary: false,
        },
        Action::Who(Vec::new()),
    ));
    list.push((
        Card {
            title: "软件".into(),
            main: "卸载软件，清理残留".into(),
            note: "也能查看哪些软件可以移动，归拢绿色软件和安装包。".into(),
            button: "查看",
            primary: false,
        },
        Action::Go(Tab::Software),
    ));

    let per_row = if ui.available_width() > 900.0 { 3 } else { 2 };
    let mut list = list.into_iter().peekable();
    while list.peek().is_some() {
        let row: Vec<_> = list.by_ref().take(per_row).collect();
        ui.columns(per_row, |cols| {
            for (ui, (card, action)) in cols.iter_mut().zip(row) {
                if draw(ui, &card) {
                    env.actions.push(action);
                }
            }
        });
        ui.add_space(10.0);
    }
}

fn draw(ui: &mut Ui, card: &Card) -> bool {
    panel(ui, |ui| {
        ui.set_height(126.0);
        ui.add(Label::new(theme::title(&card.title, 15.0)).truncate());
        ui.add(Label::new(RichText::new(&card.main).size(15.0)).truncate());
        ui.add(Label::new(RichText::new(&card.note).weak().size(13.0)).wrap());
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            if card.primary {
                theme::primary(ui, true, card.button, 84.0).clicked()
            } else {
                ui.add_sized(vec2(84.0, 36.0), Button::new(card.button))
                    .clicked()
            }
        })
        .inner
    })
}
