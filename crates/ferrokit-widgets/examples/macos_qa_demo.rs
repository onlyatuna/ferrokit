// SPDX-License-Identifier: MIT OR Apache-2.0
//! Interactive QA demo application for testing ferrokit widgets, QSS styling, text/emoji
//! shaping, native dialogs, tooltips, theme switching, popup menus, frameless transparent
//! windows, scroll areas, clipboard, and shortcut recording on macOS (e.g. via WSM).

use std::cell::RefCell;
use std::rc::Rc;

use ferrokit_gui::application::ColorScheme;
use ferrokit_gui::geometry::primitives::{Margins, Point, Rect, Size};
use ferrokit_platform::WindowFlags;
use ferrokit_platform::dialogs::{DialogIcon, MessageBoxButtons, platform_dialogs};
use ferrokit_widgets::{
    Application, BoxLayout, Button, EmptyWidget, Frame, KeySequenceEdit, Label, Layout, Menu,
    ProgressBar, ScrollArea, ScrollBarPolicy, Widget, WidgetRef, Window,
};

fn make_widget<W: Widget + 'static>(w: W) -> WidgetRef {
    Rc::new(RefCell::new(Box::new(w)))
}

fn update_status(status: &WidgetRef, text: impl Into<String>) {
    if let Ok(mut w) = status.try_borrow_mut()
        && let Some(lbl) = w.as_any_mut().downcast_mut::<Label>()
    {
        lbl.set_text(text);
    }
}

fn main() {
    let mut app = Application::new(std::env::args().collect());
    Application::set_style_sheet(
        r#"
        QPushButton {
            background-color: #2563eb;
            color: #ffffff;
            border: 1px solid #1d4ed8;
            border-radius: 6px;
            padding: 6px 12px;
        }
        QPushButton:hover {
            background-color: #3b82f6;
        }
        QPushButton:pressed {
            background-color: #1e40af;
        }
        QProgressBar {
            border: 1px solid #64748b;
            border-radius: 6px;
            background-color: #1e293b;
            color: #f8fafc;
            text-align: center;
        }
        QProgressBar::chunk {
            background-color: #22c55e;
            border-radius: 5px;
        }
        "#,
    );

    let mut win = Box::new(
        Window::new(
            "Ferrokit macOS QA Demo",
            Rect::new(140, 100, 640, 520),
            WindowFlags::empty(),
        )
        .expect("create demo window"),
    );

    let title = make_widget(Label::new("Ferrokit Interactive QA — 繁體中文 / Emoji 🚀"));
    let size_label = make_widget(Label::new(
        "Window size: 640 x 520 (drag window edges to resize)",
    ));
    let status = make_widget(Label::new(
        "Ready. Test dialogs, theme, menu, frameless card, scroll, clipboard, shortcut.",
    ));

    {
        let size_label_ref = Rc::clone(&size_label);
        win.set_resize_handler(move |sz| {
            update_status(
                &size_label_ref,
                format!("Window size: {} x {}", sz.width, sz.height),
            );
        });
    }

    let mut bar_widget = ProgressBar::new();
    bar_widget.set_range(0, 100);
    bar_widget.set_value(35);
    let bar = make_widget(bar_widget);

    let mut btn_step = Button::new("+15%");
    btn_step.set_tool_tip("Increment progress bar by 15%");
    {
        let bar_ref = Rc::clone(&bar);
        let status_ref = Rc::clone(&status);
        btn_step.clicked.connect_local(move |()| {
            let next = if let Ok(mut w) = bar_ref.try_borrow_mut()
                && let Some(pb) = w.as_any_mut().downcast_mut::<ProgressBar>()
            {
                let v = (pb.value() + 15) % 105;
                pb.set_value(v);
                Some(v)
            } else {
                None
            };
            if let Some(v) = next {
                update_status(&status_ref, format!("Progress updated to {v}%"));
            }
        });
    }

    let mut btn_msg = Button::new("Message Box");
    btn_msg.set_tool_tip("Open native NSAlert / MessageBox");
    {
        let status_ref = Rc::clone(&status);
        btn_msg.clicked.connect_local(move |()| {
            let res = platform_dialogs().message_box(
                "Ferrokit QA",
                "Does this native dialog render cleanly?",
                DialogIcon::Question,
                MessageBoxButtons::YesNo,
            );
            update_status(&status_ref, format!("MessageBox result: {res:?}"));
        });
    }

    let mut btn_open = Button::new("Open File");
    btn_open.set_tool_tip("Open native NSOpenPanel / FileDialog");
    {
        let status_ref = Rc::clone(&status);
        btn_open.clicked.connect_local(move |()| {
            let picked = platform_dialogs().open_file("Select a file", "", None);
            let msg = match picked {
                Some(p) => format!("Selected: {}", p.display()),
                None => "Open File: Cancelled".to_string(),
            };
            update_status(&status_ref, msg);
        });
    }

    let mut btn_theme = Button::new("Toggle Theme");
    btn_theme.set_tool_tip("Toggle Light / Dark color scheme override");
    {
        let status_ref = Rc::clone(&status);
        btn_theme.clicked.connect_local(move |()| {
            let hints = Application::style_hints();
            let next = match hints.color_scheme() {
                ColorScheme::Dark => ColorScheme::Light,
                _ => ColorScheme::Dark,
            };
            hints.set_color_scheme(next);
            update_status(&status_ref, format!("ColorScheme set to {next:?}"));
        });
    }

    // Popup / Context Menu
    let qa_menu = Menu::new_ref("QA Context Menu");
    {
        let mut menu_b = qa_menu.borrow_mut();
        let act_check = menu_b.add_new_action("Checkable Option");
        act_check.borrow_mut().set_checkable(true);
        {
            let status_ref = Rc::clone(&status);
            act_check.borrow().triggered.connect_local(move |checked| {
                update_status(&status_ref, format!("Menu checkable: {checked}"));
            });
        }

        let act_hello = menu_b.add_new_action("Say Hello");
        {
            let status_ref = Rc::clone(&status);
            act_hello.borrow().triggered.connect_local(move |_| {
                update_status(&status_ref, "Menu action: Say Hello");
            });
        }

        menu_b.add_separator();

        let sub = menu_b.add_menu("Submenu");
        let mut sub_b = sub.borrow_mut();
        let sub_a = sub_b.add_new_action("Sub Item A");
        {
            let status_ref = Rc::clone(&status);
            sub_a.borrow().triggered.connect_local(move |_| {
                update_status(&status_ref, "Menu action: Sub Item A");
            });
        }
        let sub_b_act = sub_b.add_new_action("Sub Item B");
        {
            let status_ref = Rc::clone(&status);
            sub_b_act.borrow().triggered.connect_local(move |_| {
                update_status(&status_ref, "Menu action: Sub Item B");
            });
        }
    }

    {
        let menu_ref = Rc::clone(&qa_menu);
        win.set_context_menu_handler(move |pos| {
            Menu::popup(&menu_ref, pos);
        });
    }

    let mut btn_menu = Button::new("Popup Menu");
    btn_menu.set_tool_tip("Open popup Menu (or right-click anywhere)");
    {
        let menu_ref = Rc::clone(&qa_menu);
        btn_menu.clicked.connect_local(move |()| {
            let pos = ferrokit_platform::platform()
                .cursor()
                .pos()
                .unwrap_or(Point::new(260, 260));
            Menu::popup(&menu_ref, pos);
        });
    }

    // Frameless transparent rounded card window
    let frameless_win: Rc<RefCell<Option<Box<Window>>>> = Rc::new(RefCell::new(None));
    let mut btn_frameless = Button::new("Frameless Card");
    btn_frameless.set_tool_tip("Toggle FRAMELESS | LAYERED transparent rounded window");
    {
        let frameless_ref = Rc::clone(&frameless_win);
        let status_ref = Rc::clone(&status);
        btn_frameless.clicked.connect_local(move |()| {
            let mut slot = frameless_ref.borrow_mut();
            if let Some(mut existing) = slot.take() {
                existing.close();
                update_status(&status_ref, "Frameless transparent card closed");
                return;
            }

            match Window::new(
                "Frameless Card",
                Rect::new(220, 180, 300, 140),
                WindowFlags::FRAMELESS | WindowFlags::LAYERED,
            ) {
                Ok(mut card) => {
                    card.set_opacity(0.92);
                    card.set_style_sheet(
                        "QFrame { background-color: rgba(15, 23, 42, 220); border: 2px solid #38bdf8; border-radius: 16px; } QLabel { color: #f8fafc; background: transparent; }",
                    );
                    let mut frame = Frame::new();
                    let mut frame_layout = BoxLayout::vertical();
                    frame_layout.set_margins(Margins::new(16, 16, 16, 16));
                    frame_layout.add_widget(make_widget(Label::new(
                        "Frameless Transparent Card\nRounded corners + alpha (Click button again to close)",
                    )));
                    frame.set_layout(Box::new(frame_layout));

                    let mut card_layout = BoxLayout::vertical();
                    card_layout.set_margins(Margins::new(0, 0, 0, 0));
                    card_layout.add_widget(make_widget(frame));
                    card.root_widget()
                        .borrow_mut()
                        .set_layout(Box::new(card_layout));

                    card.show();
                    *slot = Some(Box::new(card));
                    update_status(&status_ref, "Frameless transparent card opened");
                }
                Err(err) => {
                    update_status(&status_ref, format!("Frameless card error: {err}"));
                }
            }
        });
    }

    // Clipboard Copy / Paste
    let mut btn_copy = Button::new("Copy Text");
    btn_copy.set_tool_tip("Write test string to NSPasteboard / Clipboard");
    {
        let status_ref = Rc::clone(&status);
        btn_copy.clicked.connect_local(move |()| {
            let sample = "Ferrokit macOS clipboard 測試 🚀";
            match ferrokit_platform::platform().clipboard().set_text(sample) {
                Ok(()) => update_status(&status_ref, format!("Clipboard copied: {sample}")),
                Err(err) => update_status(&status_ref, format!("Clipboard copy error: {err}")),
            }
        });
    }

    let mut btn_paste = Button::new("Paste Text");
    btn_paste.set_tool_tip("Read text from NSPasteboard / Clipboard");
    {
        let status_ref = Rc::clone(&status);
        btn_paste.clicked.connect_local(move |()| {
            match ferrokit_platform::platform().clipboard().text() {
                Ok(text) => update_status(&status_ref, format!("Clipboard text: {text}")),
                Err(err) => update_status(&status_ref, format!("Clipboard read error: {err}")),
            }
        });
    }

    // Shortcut recording (KeySequenceEdit)
    let mut kse = KeySequenceEdit::new();
    kse.set_placeholder_text("Click here & press shortcut (e.g. Cmd+K)");
    kse.set_clear_button_enabled(true);
    {
        let status_ref = Rc::clone(&status);
        kse.key_sequence_changed.connect_local(move |seq| {
            update_status(
                &status_ref,
                format!("Shortcut recorded: {}", seq.to_portable_string()),
            );
        });
    }

    let mut shortcut_row = BoxLayout::horizontal();
    shortcut_row.set_spacing(10);
    shortcut_row.add_widget(make_widget(Label::new("Shortcut:")));
    shortcut_row.add_widget(make_widget(kse));

    // ScrollArea with 18 rows
    let mut scroll = ScrollArea::new();
    scroll.set_vertical_scrollbar_policy(ScrollBarPolicy::AsNeeded);
    scroll.set_minimum_size(Size::new(200, 140));

    let content = make_widget(EmptyWidget::new());
    {
        let mut content_layout = BoxLayout::vertical();
        content_layout.set_margins(Margins::new(8, 8, 8, 8));
        content_layout.set_spacing(6);
        for i in 1..=18 {
            content_layout.add_widget(make_widget(Label::new(format!(
                "Scroll Row {i:02} — 滾動測試項目"
            ))));
        }
        let mut c = content.borrow_mut();
        c.set_layout(Box::new(content_layout));
        c.set_geometry(Rect::new(0, 0, 560, 480));
    }
    scroll.set_widget(content);

    let mut row1 = BoxLayout::horizontal();
    row1.set_spacing(10);
    row1.add_widget(make_widget(btn_step));
    row1.add_widget(make_widget(btn_msg));
    row1.add_widget(make_widget(btn_open));
    row1.add_widget(make_widget(btn_theme));

    let mut row2 = BoxLayout::horizontal();
    row2.set_spacing(10);
    row2.add_widget(make_widget(btn_menu));
    row2.add_widget(make_widget(btn_frameless));
    row2.add_widget(make_widget(btn_copy));
    row2.add_widget(make_widget(btn_paste));

    let mut root_layout = BoxLayout::vertical();
    root_layout.set_margins(Margins::new(20, 20, 20, 20));
    root_layout.set_spacing(12);
    root_layout.add_widget(title);
    root_layout.add_widget(size_label);
    root_layout.add_widget(bar);
    root_layout.add_layout(Box::new(row1), 0);
    root_layout.add_layout(Box::new(row2), 0);
    root_layout.add_layout(Box::new(shortcut_row), 0);
    root_layout.add_widget(make_widget(scroll));
    root_layout.add_widget(status);

    win.root_widget()
        .borrow_mut()
        .set_layout(Box::new(root_layout));
    win.show();
    app.exec();
}
