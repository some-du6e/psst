use druid::{
    Color, Env, FontDescriptor, FontFamily, FontWeight, Insets, Key, RoundedRectRadii, Size,
};

pub use druid::theme::*;

use super::fonts;
use crate::data::{AppState, Theme};

pub fn grid(m: f64) -> f64 {
    GRID * m
}

pub const GRID: f64 = 8.0;

pub const GREY_000: Key<Color> = Key::new("app.grey_000");
pub const GREY_100: Key<Color> = Key::new("app.grey_100");
pub const GREY_200: Key<Color> = Key::new("app.grey_200");
pub const GREY_300: Key<Color> = Key::new("app.grey_300");
pub const GREY_400: Key<Color> = Key::new("app.grey_400");
pub const GREY_500: Key<Color> = Key::new("app.grey_500");
pub const GREY_600: Key<Color> = Key::new("app.grey_600");
pub const GREY_700: Key<Color> = Key::new("app.grey_700");
pub const BLUE_100: Key<Color> = Key::new("app.blue_100");
pub const BLUE_200: Key<Color> = Key::new("app.blue_200");

pub const RED: Key<Color> = Key::new("app.red");

pub const MENU_BUTTON_BG_ACTIVE: Key<Color> = Key::new("app.menu-bg-active");
pub const MENU_BUTTON_BG_INACTIVE: Key<Color> = Key::new("app.menu-bg-inactive");
pub const MENU_BUTTON_FG_ACTIVE: Key<Color> = Key::new("app.menu-fg-active");
pub const MENU_BUTTON_FG_INACTIVE: Key<Color> = Key::new("app.menu-fg-inactive");

pub const UI_FONT_MEDIUM: Key<FontDescriptor> = Key::new("app.ui-font-medium");
pub const UI_FONT_MONO: Key<FontDescriptor> = Key::new("app.ui-font-mono");
pub const TEXT_SIZE_SMALL: Key<f64> = Key::new("app.text-size-small");

pub const ICON_COLOR: Key<Color> = Key::new("app.icon-color");
pub const ICON_SIZE_TINY: Size = Size::new(12.0, 12.0);
pub const ICON_SIZE_SMALL: Size = Size::new(14.0, 14.0);
pub const ICON_SIZE_MEDIUM: Size = Size::new(16.0, 16.0);
pub const ICON_SIZE_LARGE: Size = Size::new(22.0, 22.0);

pub const LINK_HOT_COLOR: Key<Color> = Key::new("app.link-hot-color");
pub const LINK_ACTIVE_COLOR: Key<Color> = Key::new("app.link-active-color");
pub const LINK_COLD_COLOR: Key<Color> = Key::new("app.link-cold-color");

/// Section titles ("Made for you", ...).
pub const TITLE_FONT: Key<FontDescriptor> = Key::new("app.title-font");
/// Titles under the cover of album/playlist/show/artist cards.
pub const CARD_TITLE_FONT: Key<FontDescriptor> = Key::new("app.card-title-font");

/// Root layout: black space between rounded panels in the Spotify theme,
/// zero (the classic flat layout) in Light and Dark.
/// True under the Spotify theme, for widgets whose structure (not only
/// colors) follows Spotify's desktop layout.
pub const SPOTIFY_LAYOUT: Key<bool> = Key::new("app.spotify-layout");
/// Spotify's accent green, for the few places that use it directly.
pub const ACCENT: Key<Color> = Key::new("app.accent");
pub const PANEL_GAP: Key<f64> = Key::new("app.panel-gap");
pub const PANEL_RADIUS: Key<RoundedRectRadii> = Key::new("app.panel-radius");
pub const ROOT_INSETS: Key<Insets> = Key::new("app.root-insets");
pub const SIDEBAR_INSETS: Key<Insets> = Key::new("app.sidebar-insets");
pub const MAIN_INSETS: Key<Insets> = Key::new("app.main-insets");
pub const SIDEBAR_BG: Key<Color> = Key::new("app.sidebar-bg");
pub const MAIN_BG: Key<Color> = Key::new("app.main-bg");
pub const PLAYBACK_BG: Key<Color> = Key::new("app.playback-bg");
pub const SPLIT_BAR_COLOR: Key<Color> = Key::new("app.split-bar-color");
/// BORDER_DARK from outside the split, restored for its children.
pub const SAVED_BORDER_DARK: Key<Color> = Key::new("app.saved-border-dark");

pub const PLAY_BUTTON_FG: Key<Color> = Key::new("app.play-button-fg");
pub const PLAY_BUTTON_BG: Key<Color> = Key::new("app.play-button-bg");
pub const PLAY_BUTTON_BG_HOT: Key<Color> = Key::new("app.play-button-bg-hot");
pub const PLAY_BUTTON_BORDER: Key<Color> = Key::new("app.play-button-border");

pub const SEEK_ELAPSED: Key<Color> = Key::new("app.seek-elapsed");
pub const SEEK_ELAPSED_HOT: Key<Color> = Key::new("app.seek-elapsed-hot");
pub const SEEK_REMAINING: Key<Color> = Key::new("app.seek-remaining");
pub const SEEK_REMAINING_HOT: Key<Color> = Key::new("app.seek-remaining-hot");

pub fn setup(env: &mut Env, state: &AppState) {
    match state.config.theme {
        Theme::Light => setup_light_theme(env),
        Theme::Dark => setup_dark_theme(env),
        Theme::Spotify => setup_spotify_theme(env),
    };

    env.set(WINDOW_BACKGROUND_COLOR, env.get(GREY_700));
    env.set(TEXT_COLOR, env.get(GREY_100));
    env.set(ICON_COLOR, env.get(GREY_400));
    env.set(PLACEHOLDER_COLOR, env.get(GREY_300));
    env.set(PRIMARY_LIGHT, env.get(BLUE_100));
    env.set(PRIMARY_DARK, env.get(BLUE_200));

    env.set(BACKGROUND_LIGHT, env.get(GREY_700));
    env.set(BACKGROUND_DARK, env.get(GREY_600));
    env.set(FOREGROUND_LIGHT, env.get(GREY_100));
    env.set(FOREGROUND_DARK, env.get(GREY_000));

    match state.config.theme {
        Theme::Light => {
            env.set(BUTTON_LIGHT, env.get(GREY_700));
            env.set(BUTTON_DARK, env.get(GREY_600));
        }
        Theme::Dark | Theme::Spotify => {
            env.set(BUTTON_LIGHT, env.get(GREY_600));
            env.set(BUTTON_DARK, env.get(GREY_700));
        }
    }

    env.set(BORDER_LIGHT, env.get(GREY_400));
    env.set(BORDER_DARK, env.get(GREY_500));

    env.set(SELECTED_TEXT_BACKGROUND_COLOR, env.get(BLUE_200));
    env.set(SELECTION_TEXT_COLOR, env.get(GREY_700));

    env.set(CURSOR_COLOR, env.get(GREY_000));

    env.set(PROGRESS_BAR_RADIUS, 4.0);
    env.set(BUTTON_BORDER_RADIUS, 4.0);
    env.set(BUTTON_BORDER_WIDTH, 1.0);

    env.set(
        UI_FONT,
        FontDescriptor::new(FontFamily::SYSTEM_UI).with_size(13.0),
    );
    env.set(
        UI_FONT_MEDIUM,
        FontDescriptor::new(FontFamily::SYSTEM_UI)
            .with_size(13.0)
            .with_weight(FontWeight::MEDIUM),
    );
    env.set(
        UI_FONT_MONO,
        FontDescriptor::new(FontFamily::MONOSPACE).with_size(13.0),
    );
    env.set(TEXT_SIZE_SMALL, 11.0);
    env.set(TEXT_SIZE_NORMAL, 13.0);
    env.set(TEXT_SIZE_LARGE, 16.0);

    env.set(BASIC_WIDGET_HEIGHT, 16.0);
    env.set(WIDE_WIDGET_WIDTH, grid(12.0));
    env.set(BORDERED_WIDGET_HEIGHT, grid(4.0));

    env.set(TEXTBOX_BORDER_RADIUS, 4.0);
    env.set(TEXTBOX_BORDER_WIDTH, 1.0);
    env.set(TEXTBOX_INSETS, Insets::uniform_xy(grid(1.2), grid(1.0)));

    env.set(SCROLLBAR_COLOR, env.get(GREY_300));
    env.set(SCROLLBAR_BORDER_COLOR, env.get(GREY_300));
    env.set(SCROLLBAR_MAX_OPACITY, 0.8);
    env.set(SCROLLBAR_FADE_DELAY, 1500u64);
    env.set(SCROLLBAR_WIDTH, 6.0);
    env.set(SCROLLBAR_PAD, 2.0);
    env.set(SCROLLBAR_RADIUS, 5.0);
    env.set(SCROLLBAR_EDGE_WIDTH, 1.0);

    env.set(WIDGET_PADDING_VERTICAL, grid(0.5));
    env.set(WIDGET_PADDING_HORIZONTAL, grid(1.0));
    env.set(WIDGET_CONTROL_COMPONENT_PADDING, grid(1.0));

    env.set(MENU_BUTTON_BG_ACTIVE, env.get(GREY_500));
    env.set(MENU_BUTTON_BG_INACTIVE, env.get(GREY_600));
    env.set(MENU_BUTTON_FG_ACTIVE, env.get(GREY_000));
    env.set(MENU_BUTTON_FG_INACTIVE, env.get(GREY_100));

    env.set(
        TITLE_FONT,
        FontDescriptor::new(FontFamily::SYSTEM_UI).with_size(grid(2.5)),
    );
    env.set(CARD_TITLE_FONT, env.get(UI_FONT_MEDIUM));

    env.set(PANEL_GAP, 0.0);
    env.set(PANEL_RADIUS, 0.0);
    env.set(ROOT_INSETS, Insets::ZERO);
    env.set(SIDEBAR_INSETS, Insets::ZERO);
    env.set(MAIN_INSETS, Insets::ZERO);
    env.set(SIDEBAR_BG, env.get(BACKGROUND_DARK));
    env.set(MAIN_BG, env.get(BACKGROUND_LIGHT));
    env.set(PLAYBACK_BG, env.get(BACKGROUND_LIGHT));
    env.set(SPLIT_BAR_COLOR, env.get(BORDER_DARK));
    env.set(SAVED_BORDER_DARK, env.get(BORDER_DARK));

    env.set(PLAY_BUTTON_FG, env.get(ICON_COLOR));
    env.set(PLAY_BUTTON_BG, env.get(LINK_COLD_COLOR));
    env.set(PLAY_BUTTON_BG_HOT, env.get(LINK_HOT_COLOR));
    env.set(PLAY_BUTTON_BORDER, env.get(GREY_500));

    env.set(SEEK_ELAPSED, env.get(GREY_300));
    env.set(SEEK_ELAPSED_HOT, env.get(GREY_200));
    env.set(SEEK_REMAINING, env.get(GREY_600));
    env.set(SEEK_REMAINING_HOT, env.get(GREY_500));

    env.set(SPOTIFY_LAYOUT, false);
    env.set(ACCENT, env.get(PRIMARY_DARK));
    if state.config.theme == Theme::Spotify {
        setup_spotify_layout(env);
    }
}

fn setup_light_theme(env: &mut Env) {
    env.set(GREY_000, Color::grey8(0x00));
    env.set(GREY_100, Color::grey8(0x33));
    env.set(GREY_200, Color::grey8(0x4f));
    env.set(GREY_300, Color::grey8(0x82));
    env.set(GREY_400, Color::grey8(0xbd));
    env.set(GREY_500, Color::from_rgba32_u32(0xe5e6e7ff));
    env.set(GREY_600, Color::from_rgba32_u32(0xf5f6f7ff));
    env.set(GREY_700, Color::from_rgba32_u32(0xffffffff));
    env.set(BLUE_100, Color::rgb8(0x5c, 0xc4, 0xff));
    env.set(BLUE_200, Color::rgb8(0x00, 0x8d, 0xdd));

    env.set(RED, Color::rgba8(0xEB, 0x57, 0x57, 0xFF));

    env.set(LINK_HOT_COLOR, Color::rgba(0.0, 0.0, 0.0, 0.06));
    env.set(LINK_ACTIVE_COLOR, Color::rgba(0.0, 0.0, 0.0, 0.04));
    env.set(LINK_COLD_COLOR, Color::rgba(0.0, 0.0, 0.0, 0.0));
}

fn setup_dark_theme(env: &mut Env) {
    env.set(GREY_000, Color::grey8(0xff));
    env.set(GREY_100, Color::grey8(0xf2));
    env.set(GREY_200, Color::grey8(0xe0));
    env.set(GREY_300, Color::grey8(0xbd));
    env.set(GREY_400, Color::grey8(0x82));
    env.set(GREY_500, Color::grey8(0x4f));
    env.set(GREY_600, Color::grey8(0x33));
    env.set(GREY_700, Color::grey8(0x28));
    env.set(BLUE_100, Color::rgb8(0x00, 0x8d, 0xdd));
    env.set(BLUE_200, Color::rgb8(0x5c, 0xc4, 0xff));

    env.set(RED, Color::rgba8(0xEB, 0x57, 0x57, 0xFF));

    env.set(LINK_HOT_COLOR, Color::rgba(1.0, 1.0, 1.0, 0.05));
    env.set(LINK_ACTIVE_COLOR, Color::rgba(1.0, 1.0, 1.0, 0.025));
    env.set(LINK_COLD_COLOR, Color::rgba(1.0, 1.0, 1.0, 0.0));
}

// Spotify desktop (Encore dark theme). Every value below comes from the
// stylesheets shipped in the Spotify desktop app (xpui.spa, xpui-snapshot.css
// unless noted); the token names are given next to each value.

/// `--background-base`
const SPOTIFY_BACKGROUND_BASE: Color = Color::rgb8(0x12, 0x12, 0x12);
/// `--background-highlight`, `--background-elevated-base`
const SPOTIFY_BACKGROUND_HIGHLIGHT: Color = Color::rgb8(0x1f, 0x1f, 0x1f);
/// The root grid's `background-color:#000` behind all panels.
const SPOTIFY_WINDOW: Color = Color::rgb8(0x00, 0x00, 0x00);
/// `--text-base`, `--essential-base`
const SPOTIFY_TEXT_BASE: Color = Color::rgb8(0xff, 0xff, 0xff);
/// `--text-subdued`
const SPOTIFY_TEXT_SUBDUED: Color = Color::rgb8(0xb3, 0xb3, 0xb3);
/// `--essential-subdued`
const SPOTIFY_ESSENTIAL_SUBDUED: Color = Color::rgb8(0x7c, 0x7c, 0x7c);
/// `--decorative-subdued`
const SPOTIFY_DECORATIVE_SUBDUED: Color = Color::rgb8(0x29, 0x29, 0x29);
/// `--essential-bright-accent`, `--text-bright-accent`
const SPOTIFY_GREEN: Color = Color::rgb8(0x1e, 0xd7, 0x60);
/// `.encore-bright-accent-set --background-highlight`
const SPOTIFY_GREEN_HIGHLIGHT: Color = Color::rgb8(0x3b, 0xe4, 0x77);
/// `--text-negative`
const SPOTIFY_NEGATIVE: Color = Color::rgb8(0xf3, 0x72, 0x7f);
/// `--background-tinted-base` (#ffffff1a)
const SPOTIFY_TINTED_BASE: Color = Color::rgba8(0xff, 0xff, 0xff, 0x1a);
/// `--background-tinted-highlight` (#ffffff24)
const SPOTIFY_TINTED_HIGHLIGHT: Color = Color::rgba8(0xff, 0xff, 0xff, 0x24);
/// `html{scrollbar-color:#ffffff4d transparent}`
const SPOTIFY_SCROLLBAR: Color = Color::rgba8(0xff, 0xff, 0xff, 0x4d);
/// `.encore-inverted-light-set --background-highlight`, the hover of the
/// playback bar's play button.
const SPOTIFY_INVERTED_HIGHLIGHT: Color = Color::rgb8(0xf0, 0xf0, 0xf0);

/// `--panel-gap`; the gap between the sidebar, main view and now-playing bar.
const SPOTIFY_PANEL_GAP: f64 = 8.0;
/// `--encore-corner-radius-larger-2`, the main view / sidebar `border-radius:8px`.
const SPOTIFY_PANEL_RADIUS: f64 = 8.0;
/// `--encore-corner-radius-larger`
const SPOTIFY_CORNER_RADIUS_LARGER: f64 = 6.0;
/// `--encore-corner-radius-base`
const SPOTIFY_CORNER_RADIUS_BASE: f64 = 4.0;
/// `--encore-border-radius-rounded`
const SPOTIFY_RADIUS_ROUNDED: f64 = 9999.0;

/// Encore type scale at desktop widths (`.encore-layout-themes`, width>=768px).
/// `--encore-text-size-smaller-2` (.75rem), `encore-text-marginal`
const SPOTIFY_TEXT_MARGINAL: f64 = 12.0;
/// `--encore-text-size-smaller` (.875rem), `encore-text-body-small`
const SPOTIFY_TEXT_BODY_SMALL: f64 = 14.0;
/// `--encore-text-size-base` (1rem), `encore-text-body-medium`
const SPOTIFY_TEXT_BODY_MEDIUM: f64 = 16.0;
/// `--encore-text-size-larger` (1.5rem), `encore-text-title-small`
const SPOTIFY_TEXT_TITLE_SMALL: f64 = 24.0;

fn setup_spotify_theme(env: &mut Env) {
    env.set(GREY_000, SPOTIFY_TEXT_BASE);
    env.set(GREY_100, SPOTIFY_TEXT_BASE);
    env.set(GREY_200, SPOTIFY_TEXT_BASE);
    env.set(GREY_300, SPOTIFY_TEXT_SUBDUED);
    env.set(GREY_400, SPOTIFY_ESSENTIAL_SUBDUED);
    env.set(GREY_500, SPOTIFY_DECORATIVE_SUBDUED);
    env.set(GREY_600, SPOTIFY_BACKGROUND_HIGHLIGHT);
    env.set(GREY_700, SPOTIFY_BACKGROUND_BASE);
    env.set(BLUE_100, SPOTIFY_GREEN_HIGHLIGHT);
    env.set(BLUE_200, SPOTIFY_GREEN);

    env.set(RED, SPOTIFY_NEGATIVE);

    env.set(LINK_HOT_COLOR, SPOTIFY_TINTED_BASE);
    env.set(LINK_ACTIVE_COLOR, SPOTIFY_TINTED_HIGHLIGHT);
    env.set(LINK_COLD_COLOR, Color::rgba8(0xff, 0xff, 0xff, 0x00));
}

/// Applied after the shared setup, so it can override the derived keys.
fn setup_spotify_layout(env: &mut Env) {
    env.set(SPOTIFY_LAYOUT, true);
    env.set(ACCENT, SPOTIFY_GREEN);
    env.set(WINDOW_BACKGROUND_COLOR, SPOTIFY_WINDOW);
    env.set(ICON_COLOR, SPOTIFY_TEXT_SUBDUED);

    env.set(PANEL_GAP, SPOTIFY_PANEL_GAP);
    env.set(PANEL_RADIUS, SPOTIFY_PANEL_RADIUS);
    env.set(ROOT_INSETS, Insets::uniform(SPOTIFY_PANEL_GAP));
    // The split bar is 1px wide; together with these the panels end up
    // `--panel-gap` apart.
    let half_gap = (SPOTIFY_PANEL_GAP - 1.0) / 2.0;
    env.set(SIDEBAR_INSETS, Insets::new(0.0, 0.0, half_gap, 0.0));
    env.set(MAIN_INSETS, Insets::new(half_gap, 0.0, 0.0, 0.0));
    env.set(SIDEBAR_BG, SPOTIFY_BACKGROUND_BASE);
    env.set(MAIN_BG, SPOTIFY_BACKGROUND_BASE);
    env.set(PLAYBACK_BG, SPOTIFY_WINDOW);
    env.set(SPLIT_BAR_COLOR, SPOTIFY_WINDOW);

    env.set(MENU_BUTTON_BG_ACTIVE, SPOTIFY_BACKGROUND_HIGHLIGHT);
    env.set(MENU_BUTTON_BG_INACTIVE, SPOTIFY_BACKGROUND_BASE);
    env.set(MENU_BUTTON_FG_ACTIVE, SPOTIFY_TEXT_BASE);
    env.set(MENU_BUTTON_FG_INACTIVE, SPOTIFY_TEXT_SUBDUED);

    // The playback bar's play button uses `colorSet:"invertedLight"`: a white
    // circle with a black icon.
    env.set(PLAY_BUTTON_FG, SPOTIFY_WINDOW);
    env.set(PLAY_BUTTON_BG, SPOTIFY_TEXT_BASE);
    env.set(PLAY_BUTTON_BG_HOT, SPOTIFY_INVERTED_HIGHLIGHT);
    env.set(PLAY_BUTTON_BORDER, Color::rgba8(0, 0, 0, 0));

    // `.e-101111-progress-bar{background-color:var(--background-tinted-base)}`,
    // white fill that turns green on hover.
    env.set(SEEK_ELAPSED, SPOTIFY_TEXT_BASE);
    env.set(SEEK_ELAPSED_HOT, SPOTIFY_GREEN);
    env.set(SEEK_REMAINING, SPOTIFY_TINTED_BASE);
    env.set(SEEK_REMAINING_HOT, SPOTIFY_TINTED_BASE);

    env.set(BUTTON_BORDER_RADIUS, SPOTIFY_CORNER_RADIUS_LARGER);
    env.set(PROGRESS_BAR_RADIUS, SPOTIFY_CORNER_RADIUS_BASE);
    env.set(TEXTBOX_BORDER_RADIUS, SPOTIFY_RADIUS_ROUNDED);

    // `::-webkit-scrollbar-thumb{border-radius:16px}`, `scrollbar-color:#ffffff4d`.
    env.set(SCROLLBAR_COLOR, SPOTIFY_SCROLLBAR);
    env.set(SCROLLBAR_BORDER_COLOR, SPOTIFY_SCROLLBAR);
    env.set(SCROLLBAR_MAX_OPACITY, 1.0);
    env.set(SCROLLBAR_RADIUS, 16.0);

    // Spotify's own fonts (SpotifyMixUI, SpotifyMixUITitle) are not
    // redistributable. They are loaded at runtime from the user's Spotify
    // install or Spotify's CDN (see `fonts`); until then, or if that fails,
    // the system UI font is used with Spotify's sizes.
    let loaded = fonts::loaded();
    let body = loaded.map_or(FontFamily::SYSTEM_UI, |f| f.body.clone());
    let title = loaded.map_or(FontFamily::SYSTEM_UI, |f| f.title.clone());
    // SpotifyMixUI only ships Regular and Bold; Encore's labels use 700.
    let medium = if loaded.is_some() {
        FontWeight::BOLD
    } else {
        FontWeight::SEMI_BOLD
    };
    env.set(
        UI_FONT,
        FontDescriptor::new(body.clone()).with_size(SPOTIFY_TEXT_BODY_SMALL),
    );
    env.set(
        UI_FONT_MEDIUM,
        FontDescriptor::new(body.clone())
            .with_size(SPOTIFY_TEXT_BODY_SMALL)
            .with_weight(medium),
    );
    env.set(
        UI_FONT_MONO,
        FontDescriptor::new(FontFamily::MONOSPACE).with_size(SPOTIFY_TEXT_BODY_SMALL),
    );
    env.set(TEXT_SIZE_SMALL, SPOTIFY_TEXT_MARGINAL);
    env.set(TEXT_SIZE_NORMAL, SPOTIFY_TEXT_BODY_SMALL);
    env.set(TEXT_SIZE_LARGE, SPOTIFY_TEXT_BODY_MEDIUM);
    // `encore-text-title-small`: larger (24px), weight 700.
    env.set(
        TITLE_FONT,
        FontDescriptor::new(title)
            .with_size(SPOTIFY_TEXT_TITLE_SMALL)
            .with_weight(FontWeight::BOLD),
    );
    // `encore-text-body-medium-bold`: base (16px), weight 700.
    env.set(
        CARD_TITLE_FONT,
        FontDescriptor::new(body)
            .with_size(SPOTIFY_TEXT_BODY_MEDIUM)
            .with_weight(FontWeight::BOLD),
    );
}
