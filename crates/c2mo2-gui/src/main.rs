//! `c2mo2-gui`: the collections2mo2 wizard.

// No console window behind the GUI in release builds on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod bridge;
mod progress;
mod recents;
mod style;

use iced::window;

pub(crate) const ICON: &[u8] = include_bytes!("../assets/icon.png");

fn main() -> iced::Result {
    c2mo2_core::api::init_data_dir();
    c2mo2_core::logging::init("c2mo2-gui");
    let icon = window::icon::from_file_data(ICON, None).ok();
    iced::application(app::App::new, app::App::update, app::App::view)
        .title(app::App::title)
        .subscription(app::App::subscription)
        .theme(app::App::theme)
        .window(window::Settings {
            size: iced::Size::new(960.0, 760.0),
            min_size: Some(iced::Size::new(720.0, 560.0)),
            icon,
            ..Default::default()
        })
        .exit_on_close_request(false)
        .run()
}
