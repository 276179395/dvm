use gpui_kit::base::{Disableable, Selectable};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Icon, IconName, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{Dashboard, Form, Operation, Page, Policy};

const CANVAS: u32 = 0x11141b;
const SIDEBAR: u32 = 0x171b24;
const PANEL: u32 = 0x1b202b;
const EDGE: u32 = 0x333b4b;
const TEXT: u32 = 0xf0f3fa;
const MUTED: u32 = 0xa7b3c7;
const ACCENT: u32 = 0xb6ef85;
const ERROR: u32 = 0xffa5a3;

fn column() -> Div {
    div().flex().flex_col()
}

fn row() -> Div {
    div().flex().items_center()
}

fn card() -> Div {
    column()
        .rounded_lg()
        .border_1()
        .border_color(rgb(EDGE))
        .bg(rgb(PANEL))
}

fn muted(text: impl Into<SharedString>) -> Div {
    div().text_color(rgb(MUTED)).text_sm().child(text.into())
}

fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_3xl()
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id).outline().label(label)
}

impl Render for Dashboard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = if let Some(form) = &self.form {
            self.render_form(form, cx)
        } else {
            match self.page {
                Page::Versions => self.render_versions(cx),
                Page::Diagnostics => self.render_diagnostics(cx),
            }
        };
        row()
            .items_stretch()
            .size_full()
            .bg(rgb(CANVAS))
            .text_color(rgb(TEXT))
            .font_family("Microsoft YaHei UI")
            .text_sm()
            .child(self.render_sidebar(cx))
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(
                        div()
                            .id("workspace-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(column().p_8().gap_5().child(content)),
                    )
                    .when(
                        self.form.is_none() && (self.message.is_some() || self.busy),
                        |main| main.child(self.render_feedback(cx)),
                    ),
            )
    }
}

impl Dashboard {
    fn render_sidebar(&self, cx: &mut Context<Self>) -> Div {
        column()
            .w(px(190.))
            .flex_shrink_0()
            .p_4()
            .gap_7()
            .bg(rgb(SIDEBAR))
            .border_r_1()
            .border_color(rgb(EDGE))
            .child(
                row()
                    .px_2()
                    .gap_3()
                    .child(
                        row()
                            .justify_center()
                            .size(px(38.))
                            .rounded_lg()
                            .bg(rgb(ACCENT))
                            .text_color(rgb(CANVAS))
                            .child(Icon::new(IconName::Folder).size(px(19.))),
                    )
                    .child(
                        column()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .child(env!("CARGO_BIN_NAME")),
                            )
                            .child(muted("Profile 管理器")),
                    ),
            )
            .child(
                column().gap_2().children(
                    [
                        (Page::Versions, "nav-versions", "版本管理", IconName::Folder),
                        (
                            Page::Diagnostics,
                            "nav-status",
                            "Desktop 诊断",
                            IconName::Info,
                        ),
                    ]
                    .into_iter()
                    .map(|(page, id, label, icon)| {
                        Button::new(id)
                            .label(label)
                            .icon(icon)
                            .w_full()
                            .justify_start()
                            .when(self.page == page, |button| button.secondary())
                            .when(self.page != page, |button| button.ghost())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.page = page;
                                this.form = None;
                                cx.notify();
                            }))
                    }),
                ),
            )
            .child(div().flex_1())
            .child(
                muted(concat!(
                    env!("CARGO_BIN_NAME"),
                    " ",
                    env!("CARGO_PKG_VERSION")
                ))
                .px_2()
                .pb_1(),
            )
    }

    fn render_versions(&self, cx: &mut Context<Self>) -> Div {
        let ready = !self.busy && self.inventory.is_some();
        let can_adopt = self
            .inventory
            .as_ref()
            .is_some_and(|inventory| inventory.can_adopt);
        let current = self
            .inventory
            .as_ref()
            .and_then(|inventory| inventory.versions.iter().find(|version| version.active));
        let description = self
            .inventory
            .as_ref()
            .map(|inventory| inventory.description.clone());
        let title = current
            .map(|version| version.name.clone())
            .or(description)
            .unwrap_or_else(|| "尚未读取".into());

        column()
            .gap_6()
            .child(
                row()
                    .justify_between()
                    .gap_3()
                    .child(
                        column()
                            .gap_1()
                            .child(heading("版本管理"))
                            .child(muted("管理 DeepSeek Harness Desktop 的 profile 目录。")),
                    )
                    .child(self.refresh("refresh-versions", cx)),
            )
            .child(
                card()
                    .bg(rgb(0x202b28))
                    .border_color(rgb(0x405746))
                    .p_5()
                    .gap_3()
                    .child(
                        row()
                            .gap_2()
                            .text_color(rgb(ACCENT))
                            .child(div().size(px(8.)).rounded_full().bg(rgb(ACCENT)))
                            .child("当前 Desktop profile"),
                    )
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .when_some(self.inventory.as_ref(), |panel, inventory| {
                        panel.child(muted(inventory.profile.clone()))
                    }),
            )
            .when_some(self.inventory_error.as_ref(), |root, error| {
                root.child(card().p_4().text_color(rgb(ERROR)).child(error.clone()))
            })
            .child(
                row()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("版本库"),
                    )
                    .child(
                        row()
                            .gap_2()
                            .when(can_adopt, |row| {
                                row.child(
                                    button("adopt", "接管 profile").disabled(!ready).on_click(
                                        cx.listener(|this, _, window, cx| {
                                            this.open(Operation::Adopt, window, cx);
                                        }),
                                    ),
                                )
                            })
                            .child(
                                Button::new("new")
                                    .label("创建空白版本")
                                    .disabled(!ready)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open(Operation::New, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("create")
                                    .primary()
                                    .label("创建副本")
                                    .icon(IconName::Plus)
                                    .disabled(!ready)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open(Operation::Create(None), window, cx);
                                    })),
                            ),
                    ),
            )
            .when_some(self.inventory.as_ref(), |root, inventory| {
                if inventory.versions.is_empty() {
                    return root.child(card().p_5().gap_2().child("版本库为空").child(muted(
                        if can_adopt {
                            "接管现有 profile，或从指定目录创建副本。"
                        } else {
                            "可以从指定目录创建副本。请在 Desktop 诊断中检查入口路径。"
                        },
                    )));
                }
                root.child(
                    card()
                        .child(
                            row()
                                .justify_between()
                                .border_b_1()
                                .border_color(rgb(EDGE))
                                .px_4()
                                .py_2()
                                .child(muted("版本名称"))
                                .child(muted(format!("{} 个版本", inventory.versions.len()))),
                        )
                        .children(
                            inventory
                                .versions
                                .iter()
                                .enumerate()
                                .map(|(index, version)| {
                                    let select = |operation: Operation| {
                                        cx.listener(move |this, _, window, cx| {
                                            this.open(operation.clone(), window, cx);
                                        })
                                    };
                                    row()
                                        .justify_between()
                                        .gap_3()
                                        .px_4()
                                        .py_3()
                                        .when(index > 0, |row| {
                                            row.border_t_1().border_color(rgb(EDGE))
                                        })
                                        .child(
                                            row()
                                                .min_w_0()
                                                .gap_3()
                                                .child(
                                                    Icon::new(IconName::Folder)
                                                        .size(px(17.))
                                                        .text_color(rgb(MUTED)),
                                                )
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .truncate()
                                                        .child(version.name.clone()),
                                                )
                                                .when(version.active, |row| {
                                                    row.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_2()
                                                            .py_1()
                                                            .rounded_md()
                                                            .bg(rgb(0x2b3b30))
                                                            .text_color(rgb(ACCENT))
                                                            .text_xs()
                                                            .child("使用中"),
                                                    )
                                                }),
                                        )
                                        .child(
                                            row()
                                                .flex_shrink_0()
                                                .gap_2()
                                                .child(
                                                    button(("copy", index), "复制")
                                                        .small()
                                                        .disabled(!ready)
                                                        .on_click(select(Operation::Create(Some(
                                                            version.name.clone(),
                                                        )))),
                                                )
                                                .when(!version.active, |row| {
                                                    row.child(
                                                        button(("rename", index), "重命名")
                                                            .small()
                                                            .disabled(!ready)
                                                            .on_click(select(Operation::Rename(
                                                                version.name.clone(),
                                                            ))),
                                                    )
                                                    .child(
                                                        button(("remove", index), "回收")
                                                            .small()
                                                            .disabled(!ready)
                                                            .on_click(select(Operation::Remove(
                                                                version.name.clone(),
                                                            ))),
                                                    )
                                                    .child(
                                                        Button::new(("switch", index))
                                                            .primary()
                                                            .label("切换")
                                                            .small()
                                                            .disabled(!ready || can_adopt)
                                                            .on_click(select(Operation::Switch(
                                                                version.name.clone(),
                                                            ))),
                                                    )
                                                }),
                                        )
                                }),
                        ),
                )
            })
    }

    fn render_form(&self, form: &Form, cx: &mut Context<Self>) -> Div {
        let context = match &form.operation {
            Operation::Adopt => "将现有 Desktop profile 收入版本库，并建立目录连接。".into(),
            Operation::New => "创建空目录，首次启动该版本时由 Desktop 初始化。".into(),
            Operation::Create(_) => "将来源复制到版本库。当前启用的版本保持原样。".into(),
            Operation::Switch(name) => format!("切换 Desktop profile 到「{name}」。"),
            Operation::Rename(name) => format!("为「{name}」输入一个新名称。"),
            Operation::Remove(name) => format!("确认将「{name}」移入回收站？"),
        };
        let destructive =
            matches!(form.operation, Operation::Remove(_)) || form.policy == Policy::Kill;
        column()
            .gap_5()
            .child(heading(form.operation.label()))
            .child(muted(context))
            .child(
                card()
                    .p_5()
                    .gap_5()
                    .when(form.operation.uses_name(), |card| {
                        card.child(
                            column()
                                .gap_2()
                                .child("版本名称")
                                .child(Input::new(&form.name).aria_label("版本名称")),
                        )
                    })
                    .when(matches!(form.operation, Operation::Create(_)), |card| {
                        card.child(
                            column()
                                .gap_2()
                                .child("来源版本或目录")
                                .child(Input::new(&form.source).aria_label("来源版本或目录")),
                        )
                    })
                    .when(form.operation.may_stop_desktop(), |card| {
                        card.child(
                            column()
                                .gap_3()
                                .child("需要停止 Desktop 时")
                                .child(row().gap_2().children(
                                    [Policy::Wait, Policy::Safe, Policy::Kill].into_iter().map(
                                        |policy| {
                                            button(policy.cli(), policy.label())
                                                .when(form.policy == policy, |button| {
                                                    button.primary().selected(true)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(form) = &mut this.form {
                                                        form.policy = policy;
                                                        form.error = None;
                                                    }
                                                    cx.notify();
                                                }))
                                        },
                                    ),
                                ))
                                .child(muted(form.policy.description()))
                                .when(form.policy != Policy::Kill, |card| {
                                    card.child(
                                        column().w(px(190.)).gap_2().child("最长等待（秒）").child(
                                            Input::new(&form.timeout).aria_label("最长等待（秒）"),
                                        ),
                                    )
                                })
                                .child(muted(if matches!(form.operation, Operation::Switch(_)) {
                                    "运行中切换时，等待策略需要当前 profile 已加载 dvm-bridge。切换成功后会尝试重开本次关闭的 Desktop。"
                                } else {
                                    "如果本次操作结束了 Desktop，请在完成后手动打开。"
                                })),
                        )
                    }),
            )
            .when_some(form.error.as_ref(), |root, error| {
                root.child(div().text_color(rgb(ERROR)).child(error.clone()))
            })
            .child(
                row()
                    .justify_end()
                    .gap_3()
                    .child(
                        button("dismiss", "返回").on_click(cx.listener(|this, _, _, cx| {
                            this.form = None;
                            cx.notify();
                        })),
                    )
                    .child(
                        Button::new("confirm")
                            .label(form.operation.label())
                            .when(destructive, |button| button.danger())
                            .when(!destructive, |button| button.primary())
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }

    fn render_diagnostics(&self, cx: &mut Context<Self>) -> Div {
        let status = self.status.lines().filter(|line| !line.trim().is_empty());
        let status_copy = self.status.clone();
        column()
            .gap_5()
            .child(
                row()
                    .justify_between()
                    .gap_3()
                    .child(heading("Desktop 诊断"))
                    .child(
                        row()
                            .gap_2()
                            .child(button("copy-status", "复制诊断").on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    status_copy.clone(),
                                ));
                            }))
                            .child(self.refresh("refresh-status", cx)),
                    ),
            )
            .child(
                card()
                    .p_5()
                    .gap_2()
                    .children(status.map(|line| muted(line.to_owned()))),
            )
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("命令输出"),
            )
            .child(if self.output.is_empty() {
                card().p_5().child(muted("暂无命令输出。"))
            } else {
                card().p_5().gap_2().children(
                    self.output
                        .iter()
                        .filter(|line| !line.is_empty())
                        .map(|line| muted(line.clone())),
                )
            })
    }

    fn render_feedback(&self, cx: &mut Context<Self>) -> Div {
        let (message, error) = self
            .message
            .clone()
            .unwrap_or_else(|| ("正在读取状态…".into(), false));
        row()
            .justify_between()
            .gap_3()
            .px_6()
            .py_3()
            .bg(rgb(SIDEBAR))
            .border_t_1()
            .border_color(rgb(EDGE))
            .child(
                column()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_color(rgb(if error { ERROR } else { TEXT }))
                            .child(message),
                    )
                    .when_some(
                        self.output.back().filter(|line| !line.is_empty()),
                        |column, line| column.child(muted(line.clone()).truncate()),
                    ),
            )
            .child(
                row()
                    .gap_2()
                    .flex_shrink_0()
                    .when(self.cancel.is_some(), |row| {
                        row.child(button("cancel-run", "请求取消").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.cancel = None;
                                this.message =
                                    Some(("已请求取消，正在等待命令返回…".into(), false));
                                cx.notify();
                            },
                        )))
                    })
                    .when(
                        !self.output.is_empty() && self.page != Page::Diagnostics,
                        |row| {
                            row.child(button("view-output", "查看输出").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.page = Page::Diagnostics;
                                    cx.notify();
                                },
                            )))
                        },
                    ),
            )
    }

    fn refresh(&self, id: &'static str, cx: &mut Context<Self>) -> Button {
        button(id, "刷新")
            .icon(IconName::RefreshCw)
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| this.start(None, cx)))
    }
}
