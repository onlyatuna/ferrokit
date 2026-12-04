// SPDX-License-Identifier: MIT OR Apache-2.0
//! Interactive QA demo application for testing ferrokit widgets, QSS styling, text/emoji
//! shaping, native dialogs, tooltips, and theme switching on macOS (e.g. via WSM) and desktop.

use std::cell::RefCell;
use std::rc::Rc;

use ferrokit_gui::application::ColorScheme;
use ferrokit_gui::geometry::primitives::{Margins, Rect};
use ferrokit_platform::WindowFlags;
use ferrokit_platform::dialogs::{DialogIcon, MessageBoxButtons, platform_dialogs};
use ferrokit_widgets::{
    Application, BoxLayout, Button, Label, Layout, ProgressBar, Widget, WidgetRef, Window,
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
            Rect::new(160, 140, 560, 320),
            WindowFlags::empty(),
        )
        .expect("create demo window"),
    );

    let title = make_widget(Label::new("Ferrokit Interactive QA — 繁體中文 / Emoji 🚀"));
    let status = make_widget(Label::new(
        "Ready. Hover buttons for tooltips, click to test dialogs & theme.",
    ));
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

    let mut row = BoxLayout::horizontal();
    row.set_spacing(10);
    row.add_widget(make_widget(btn_step));
    row.add_widget(make_widget(btn_msg));
    row.add_widget(make_widget(btn_open));
    row.add_widget(make_widget(btn_theme));

    let mut root_layout = BoxLayout::vertical();
    root_layout.set_margins(Margins::new(20, 20, 20, 20));
    root_layout.set_spacing(14);
    root_layout.add_widget(title);
    root_layout.add_widget(bar);
    root_layout.add_layout(Box::new(row), 0);
    root_layout.add_widget(status);

    win.root_widget()
        .borrow_mut()
        .set_layout(Box::new(root_layout));
    win.show();
    app.exec();
}
