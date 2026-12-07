//! The look: one dark palette and the handful of widget styles built on it.
//!
//! Everything visual that is not layout lives here, so the pages only pick a style by
//! name (`style::card`, `style::button_primary`, ...).

use iced::border::{self, Border, Radius};
use iced::widget::{button, container, pick_list, progress_bar, scrollable, text, text_input};
use iced::{color, Background, Color, Font, Shadow, Theme, Vector};

/// Page background.
pub const BG: Color = color!(0x111317);
/// Header and footer bars, input fields.
pub const BAR: Color = color!(0x0c0e11);
/// Cards and panels.
pub const SURFACE: Color = color!(0x191c22);
/// Hovered cards, secondary buttons.
pub const SURFACE_HI: Color = color!(0x22262e);
/// Pressed / strongest surface.
pub const SURFACE_HIER: Color = color!(0x2b3039);
/// Hairlines between surfaces.
pub const LINE: Color = color!(0x2a2f38);
pub const TEXT: Color = color!(0xe6e8ec);
pub const MUTED: Color = color!(0x8f96a3);
pub const ACCENT: Color = color!(0x7c83ff);
pub const ACCENT_HI: Color = color!(0x959bff);
pub const SUCCESS: Color = color!(0x3ecf8e);
pub const WARNING: Color = color!(0xf2b84b);
pub const DANGER: Color = color!(0xf06262);

const RADIUS: f32 = 8.0;
const CARD_RADIUS: f32 = 12.0;

pub const BOLD: Font = Font {
    weight: iced::font::Weight::Semibold,
    ..Font::DEFAULT
};

/// The application theme: a custom dark palette, so every built-in widget (checkboxes,
/// radios, scrollbars, menus) picks up the same colours.
pub fn theme() -> Theme {
    Theme::custom(
        "c2mo2 dark",
        iced::theme::Palette {
            background: BG,
            text: TEXT,
            primary: ACCENT,
            success: SUCCESS,
            warning: WARNING,
            danger: DANGER,
        },
    )
}

// ------------------------------------------------------------------------ text

pub fn muted(_: &Theme) -> text::Style {
    text::Style { color: Some(MUTED) }
}

pub fn accent(_: &Theme) -> text::Style {
    text::Style { color: Some(ACCENT_HI) }
}

pub fn warning(_: &Theme) -> text::Style {
    text::Style { color: Some(WARNING) }
}

pub fn danger(_: &Theme) -> text::Style {
    text::Style { color: Some(DANGER) }
}

pub fn success(_: &Theme) -> text::Style {
    text::Style { color: Some(SUCCESS) }
}

// ------------------------------------------------------------------- containers

/// A raised panel grouping related controls.
pub fn card(_: &Theme) -> container::Style {
    container::Style {
        background: Some(SURFACE.into()),
        border: Border {
            color: LINE,
            width: 1.0,
            radius: CARD_RADIUS.into(),
        },
        ..Default::default()
    }
}

/// A recessed panel: the log, the review summary.
pub fn well(_: &Theme) -> container::Style {
    container::Style {
        background: Some(BAR.into()),
        border: Border {
            color: LINE,
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..Default::default()
    }
}

/// The top bar.
pub fn header(_: &Theme) -> container::Style {
    container::Style {
        background: Some(BAR.into()),
        border: Border {
            color: LINE,
            width: 0.0,
            radius: 0.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba8(0, 0, 0, 0.35),
            offset: Vector::new(0.0, 1.0),
            blur_radius: 8.0,
        },
        ..Default::default()
    }
}

/// The bottom navigation bar.
pub fn footer(_: &Theme) -> container::Style {
    container::Style {
        background: Some(BAR.into()),
        ..Default::default()
    }
}

/// A small rounded label (account chip, "base" badge).
pub fn chip(_: &Theme) -> container::Style {
    container::Style {
        background: Some(SURFACE_HI.into()),
        text_color: Some(MUTED),
        border: border::rounded(999),
        ..Default::default()
    }
}

/// A coloured notice strip: warnings on the Location page, skipped mods.
pub fn notice(tone: Color) -> impl Fn(&Theme) -> container::Style {
    move |_| container::Style {
        background: Some(Color { a: 0.10, ..tone }.into()),
        text_color: Some(tone),
        border: Border {
            color: Color { a: 0.35, ..tone },
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..Default::default()
    }
}

/// The dot of the step indicator.
pub fn step_dot(state: StepState) -> impl Fn(&Theme) -> container::Style {
    move |_| {
        let (bg, fg, line) = match state {
            StepState::Done => (Color { a: 0.18, ..ACCENT }, ACCENT_HI, Color::TRANSPARENT),
            StepState::Current => (ACCENT, Color::WHITE, ACCENT),
            StepState::Todo => (Color::TRANSPARENT, MUTED, LINE),
        };
        container::Style {
            background: Some(bg.into()),
            text_color: Some(fg),
            border: Border {
                color: line,
                width: 1.0,
                radius: 999.0.into(),
            },
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Done,
    Current,
    Todo,
}

// ---------------------------------------------------------------------- buttons

fn filled(bg: Color, fg: Color) -> button::Style {
    button::Style {
        background: Some(bg.into()),
        text_color: fg,
        border: border::rounded(RADIUS),
        ..Default::default()
    }
}

fn disabled(s: button::Style) -> button::Style {
    button::Style {
        background: s.background.map(|b| b.scale_alpha(0.45)),
        text_color: s.text_color.scale_alpha(0.45),
        ..s
    }
}

/// The main action of a page.
pub fn button_primary(_: &Theme, status: button::Status) -> button::Style {
    let base = filled(ACCENT, Color::WHITE);
    match status {
        button::Status::Active => base,
        button::Status::Hovered => filled(ACCENT_HI, Color::WHITE),
        button::Status::Pressed => filled(Color { a: 0.85, ..ACCENT }, Color::WHITE),
        button::Status::Disabled => disabled(base),
    }
}

/// Everything else that is a button.
pub fn button_secondary(_: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        border: Border {
            color: LINE,
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..filled(SURFACE_HI, TEXT)
    };
    match status {
        button::Status::Active => base,
        button::Status::Hovered => button::Style {
            background: Some(SURFACE_HIER.into()),
            ..base
        },
        button::Status::Pressed => button::Style {
            background: Some(SURFACE.into()),
            ..base
        },
        button::Status::Disabled => disabled(base),
    }
}

/// Destructive actions.
pub fn button_danger(_: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        border: Border {
            color: Color { a: 0.5, ..DANGER },
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..filled(Color { a: 0.12, ..DANGER }, DANGER)
    };
    match status {
        button::Status::Active => base,
        button::Status::Hovered | button::Status::Pressed => filled(DANGER, Color::WHITE),
        button::Status::Disabled => disabled(base),
    }
}

/// Borderless, for links and low-key actions.
pub fn button_ghost(_: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        background: None,
        text_color: MUTED,
        border: border::rounded(RADIUS),
        ..Default::default()
    };
    match status {
        button::Status::Active => base,
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(SURFACE_HI.into()),
            text_color: TEXT,
            ..base
        },
        button::Status::Disabled => disabled(base),
    }
}

/// A big clickable card (Home page choices, recent instances).
pub fn button_card(_: &Theme, status: button::Status) -> button::Style {
    let base = button::Style {
        background: Some(SURFACE.into()),
        text_color: TEXT,
        border: Border {
            color: LINE,
            width: 1.0,
            radius: CARD_RADIUS.into(),
        },
        ..Default::default()
    };
    match status {
        button::Status::Active => base,
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(SURFACE_HI.into()),
            border: Border {
                color: Color { a: 0.6, ..ACCENT },
                ..base.border
            },
            ..base
        },
        button::Status::Disabled => disabled(base),
    }
}

/// A table row; `selected` rows are tinted with the accent.
pub fn button_row(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_, status| {
        let bg = match (selected, status) {
            (true, _) => Some(Color { a: 0.16, ..ACCENT }.into()),
            (false, button::Status::Hovered | button::Status::Pressed) => Some(SURFACE_HI.into()),
            (false, _) => None,
        };
        button::Style {
            background: bg,
            text_color: TEXT,
            border: Border {
                color: if selected { Color { a: 0.5, ..ACCENT } } else { Color::TRANSPARENT },
                width: 1.0,
                radius: RADIUS.into(),
            },
            ..Default::default()
        }
    }
}

// ----------------------------------------------------------------------- inputs

pub fn input(_: &Theme, status: text_input::Status) -> text_input::Style {
    let base = text_input::Style {
        background: Background::Color(BAR),
        border: Border {
            color: LINE,
            width: 1.0,
            radius: RADIUS.into(),
        },
        icon: MUTED,
        placeholder: color!(0x5c6370),
        value: TEXT,
        selection: Color { a: 0.35, ..ACCENT },
    };
    match status {
        text_input::Status::Active => base,
        text_input::Status::Hovered => text_input::Style {
            border: Border {
                color: SURFACE_HIER,
                ..base.border
            },
            ..base
        },
        text_input::Status::Focused { .. } => text_input::Style {
            border: Border { color: ACCENT, ..base.border },
            ..base
        },
        text_input::Status::Disabled => text_input::Style {
            background: Background::Color(SURFACE),
            value: MUTED,
            ..base
        },
    }
}

pub fn pick(_: &Theme, status: pick_list::Status) -> pick_list::Style {
    let border_color = match status {
        pick_list::Status::Active => LINE,
        pick_list::Status::Hovered | pick_list::Status::Opened { .. } => ACCENT,
    };
    pick_list::Style {
        text_color: TEXT,
        placeholder_color: MUTED,
        handle_color: MUTED,
        background: Background::Color(BAR),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: RADIUS.into(),
        },
    }
}

pub fn bar(_: &Theme) -> progress_bar::Style {
    progress_bar::Style {
        background: Background::Color(SURFACE_HI),
        bar: Background::Color(ACCENT),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: Radius::new(999.0),
        },
    }
}

pub fn bar_done(_: &Theme) -> progress_bar::Style {
    progress_bar::Style {
        bar: Background::Color(SUCCESS),
        ..bar(&Theme::Dark)
    }
}

/// Thin, quiet scrollbars that light up under the pointer.
pub fn scroll(theme: &Theme, status: scrollable::Status) -> scrollable::Style {
    let mut s = scrollable::default(theme, status);
    let (v_hot, h_hot) = match status {
        scrollable::Status::Hovered {
            is_vertical_scrollbar_hovered: v,
            is_horizontal_scrollbar_hovered: h,
            ..
        } => (v, h),
        scrollable::Status::Dragged {
            is_vertical_scrollbar_dragged: v,
            is_horizontal_scrollbar_dragged: h,
            ..
        } => (v, h),
        scrollable::Status::Active { .. } => (false, false),
    };
    let rail = |hot: bool| scrollable::Rail {
        background: None,
        border: border::rounded(3),
        scroller: scrollable::Scroller {
            background: Background::Color(if hot { MUTED } else { SURFACE_HIER }),
            border: border::rounded(3),
        },
    };
    s.vertical_rail = rail(v_hot);
    s.horizontal_rail = rail(h_hot);
    s
}

/// A vertical scrollbar of `scroll`'s width that sits `gap` beside the content
/// instead of over it.
pub fn scrollbar(gap: f32) -> scrollable::Direction {
    scrollable::Direction::Vertical(scrollable::Scrollbar::new().width(6).scroller_width(6).spacing(gap))
}
