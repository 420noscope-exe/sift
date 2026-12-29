//! The Popolo Technologies design system: colors, type and the few widget
//! styles Iced does not already provide.
//!
//! The six base colors go into an Iced theme, and Iced's own palette generator
//! derives every other step (hover fills, borders, card grounds, text on each
//! fill). The test below pins the derived values to the design tokens.

use std::sync::LazyLock;

use iced::theme::Palette;
use iced::widget::{button, container};
use iced::{Color, Font, Theme, color};

pub const SANS: Font = Font::with_name("Open Sans");
pub const MONO: Font = Font::with_name("Noto Sans Mono");
pub const SANS_BYTES: &[u8] = include_bytes!("../fonts/OpenSans-Regular.ttf");
pub const MONO_BYTES: &[u8] = include_bytes!("../fonts/NotoSansMono-Regular.ttf");

// Type sizes. `body` (16) is Iced's default.
pub const PAGE_TITLE: f32 = 28.0;
pub const SECTION_TITLE: f32 = 18.0;
pub const LIST_ITEM: f32 = 14.0;
pub const LABEL: f32 = 13.0;
pub const CAPTION: f32 = 12.0;
pub const METER: f32 = 11.0;

// Layout widths.
pub const SIDEBAR: f32 = 250.0;
pub const CONTENT: f32 = 860.0;
pub const FORM: f32 = 560.0;

const PALETTE: Palette = Palette {
    background: color!(0x1a1b26),
    text: color!(0x9aa5ce),
    primary: color!(0xa730df),
    success: color!(0x9ece6a),
    warning: color!(0xe0af68),
    danger: color!(0xf7768e),
};

static THEME: LazyLock<Theme> = LazyLock::new(|| Theme::custom("Popolo", PALETTE));

pub fn theme() -> Theme {
    THEME.clone()
}

/// Sidebar ground: `background-weak`, square, running to the window edge.
pub fn sidebar(theme: &Theme) -> container::Style {
    let weak = theme.extended_palette().background.weak;
    container::Style { background: Some(weak.color.into()), text_color: Some(weak.text), ..Default::default() }
}

/// A failure across the top of the main pane.
pub fn error_banner(theme: &Theme) -> container::Style {
    let danger = theme.extended_palette().danger.base;
    container::Style {
        background: Some(danger.color.into()),
        text_color: Some(danger.text),
        border: iced::border::rounded(2),
        ..Default::default()
    }
}

/// Sidebar entry: the primary fill when selected, plain text otherwise.
pub fn sidebar_item(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme, status| {
        if selected { button::primary(theme, status) } else { text_button(theme.extended_palette().background.weak.text, status) }
    }
}

/// Dismiss, on the error banner: the banner's own text color.
pub fn banner_button(theme: &Theme, status: button::Status) -> button::Style {
    text_button(theme.extended_palette().danger.base.text, status)
}

/// Delete, repeated on every row of a list, where a filled button would shout.
pub fn danger_text(theme: &Theme, status: button::Status) -> button::Style {
    text_button(theme.extended_palette().danger.base.color, status)
}

fn text_button(color: Color, status: button::Status) -> button::Style {
    let alpha = match status {
        button::Status::Active | button::Status::Pressed => 1.0,
        button::Status::Hovered => 0.8,
        button::Status::Disabled => 0.5,
    };
    button::Style { text_color: color.scale_alpha(alpha), ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Iced derives most colors; an Iced update must not move them off the tokens.
    #[test]
    fn derived_colors_match_the_design_tokens() {
        let theme = theme();
        let p = theme.extended_palette();
        let tokens = [
            ("background-base", p.background.base.color, 0x1a1b26),
            ("background-weakest", p.background.weakest.color, 0x202230),
            ("background-weak", p.background.weak.color, 0x303249),
            ("background-weak-text", p.background.weak.text, 0xb6c4fa),
            ("background-strong", p.background.strong.color, 0x3c3e5b),
            ("background-strongest", p.background.strongest.color, 0x494b6f),
            ("primary-base", p.primary.base.color, 0xa730df),
            ("primary-base-text", p.primary.base.text, 0xfcf9fe),
            ("primary-strong", p.primary.strong.color, 0xd800ff),
            ("secondary-base", p.secondary.base.color, 0x606689),
            ("secondary-strong", p.secondary.strong.color, 0x7076a4),
            ("success-base", p.success.base.color, 0x9ece6a),
            ("warning-base", p.warning.base.color, 0xe0af68),
            ("danger-base", p.danger.base.color, 0xf7768e),
            ("danger-base-text", p.danger.base.text, 0x3d181f),
            ("danger-strong", p.danger.strong.color, 0xd45670),
        ];
        for (name, got, want) in tokens {
            let [r, g, b, _] = got.into_rgba8();
            let want = [(want >> 16) as u8, (want >> 8) as u8, want as u8];
            let off = [r, g, b].iter().zip(want).map(|(a, b)| a.abs_diff(b)).max().unwrap();
            assert!(off <= 1, "{name}: got #{r:02x}{g:02x}{b:02x}, token {want:02x?}");
        }
    }
}
