use std::sync::Arc;

use druid::im::Vector;
use druid::widget::{prelude::*, Either, Flex, Label, LineBreaking, Painter, Scroll};
use druid::{widget::List, LensExt, Point, Selector, WidgetExt, WidgetPod};

use crate::cmd;
use crate::data::{
    Artist, Ctx, HomeDetail, HomeShortcut, MixedView, Promise, ShortcutTarget, Show, Shows, Track,
    WithCtx,
};
use crate::ui::library::{LOAD_SHOWS, SAVE_SHOW, UNSAVE_SHOW};
use crate::widget::{Empty, RemoteImage};
use crate::{
    data::AppState,
    webapi::WebApi,
    widget::{Async, MyWidgetExt},
};

use super::{album, artist, playable, show, theme, track, utils};
use super::{
    playlist,
    utils::{error_widget, spinner_widget},
};

pub const LOAD_MADE_FOR_YOU: Selector = Selector::new("app.home.load-made-for-your");

pub fn home_widget() -> impl Widget<AppState> {
    Flex::column()
        .with_child(shortcuts())
        .with_child(Either::new(show_dj_card, dj_card(), Empty))
        .with_child(made_for_you())
        .with_child(jump_back_in())
        .with_child(user_top_mixes())
        .with_child(recommended_stations())
        .with_child(best_of_artists())
        .with_child(uniquely_yours())
        .with_child(your_shows())
        .with_child(shows_that_you_might_like())
        .with_child(simple_title_label("Your top artists"))
        .with_child(user_top_artists_widget())
        .with_child(simple_title_label("Your top tracks"))
        .with_child(user_top_tracks_widget())
}

/// The DJ card is the fallback for when the shortcuts grid fails to load or
/// doesn't include DJ.
fn show_dj_card(data: &AppState, _: &Env) -> bool {
    match &data.home_detail.shortcuts {
        Promise::Rejected { .. } => true,
        Promise::Resolved { val, .. } => !val.iter().any(|s| s.target == ShortcutTarget::Dj),
        Promise::Empty | Promise::Deferred { .. } => false,
    }
}

/// The grid of shortcuts at the top of Home: DJ, Daily Mixes and recently
/// played items.
fn shortcuts() -> impl Widget<AppState> {
    Async::new(
        spinner_widget,
        || ShortcutGrid::new(shortcut_widget).padding((theme::grid(1.0), theme::grid(1.0))),
        || Empty,
    )
    .lens(AppState::home_detail.then(HomeDetail::shortcuts))
    .on_command_async(
        LOAD_MADE_FOR_YOU,
        |_| WebApi::global().get_home_shortcuts(),
        |_, data, q| data.home_detail.shortcuts.defer(q),
        |_, data, r| data.home_detail.shortcuts.update(r),
    )
}

fn shortcut_widget() -> impl Widget<HomeShortcut> {
    let size = theme::grid(6.0);
    let cover = RemoteImage::new(utils::placeholder_widget(), |shortcut: &HomeShortcut, _| {
        shortcut.image.clone()
    })
    .fix_size(size, size)
    .clip(Size::new(size, size).to_rounded_rect(4.0));
    let name = Label::raw()
        .with_font(theme::UI_FONT_MEDIUM)
        .with_line_break_mode(LineBreaking::WordWrap)
        .lens(HomeShortcut::name);
    Flex::row()
        .with_child(cover)
        .with_default_spacer()
        .with_flex_child(name.align_left(), 1.0)
        .padding_right(theme::grid(1.0))
        .fix_height(size)
        .background(Painter::new(|ctx, _: &HomeShortcut, env| {
            let rect = ctx.size().to_rounded_rect(4.0);
            ctx.fill(rect, &env.get(theme::BACKGROUND_DARK));
            if ctx.is_hot() {
                ctx.fill(rect, &env.get(theme::LINK_HOT_COLOR));
            }
        }))
        .link()
        .rounded(theme::BUTTON_BORDER_RADIUS)
        .on_left_click(|ctx, _, shortcut, _| match &shortcut.target {
            ShortcutTarget::Dj => ctx.submit_command(cmd::PLAY_DJ),
            ShortcutTarget::Nav(nav) => ctx.submit_command(cmd::NAVIGATE.with(nav.clone())),
        })
}

/// Lays its items out in rows of 2 to 4 equally wide columns, as many as fit
/// the available width.
struct ShortcutGrid<T> {
    make_child: Box<dyn Fn() -> Box<dyn Widget<T>>>,
    children: Vec<WidgetPod<T, Box<dyn Widget<T>>>>,
}

impl<T: Data> ShortcutGrid<T> {
    const MIN_COLUMN_WIDTH: f64 = 192.0;
    const MIN_COLUMNS: usize = 2;
    const MAX_COLUMNS: usize = 4;

    fn new<W: Widget<T> + 'static>(make_child: impl Fn() -> W + 'static) -> Self {
        Self {
            make_child: Box::new(move || make_child().boxed()),
            children: Vec::new(),
        }
    }

    fn sync_children(&mut self, len: usize) -> bool {
        if self.children.len() == len {
            return false;
        }
        self.children.truncate(len);
        while self.children.len() < len {
            self.children.push(WidgetPod::new((self.make_child)()));
        }
        true
    }
}

impl<T: Data> Widget<Vector<T>> for ShortcutGrid<T> {
    fn event(&mut self, ctx: &mut EventCtx, event: &Event, data: &mut Vector<T>, env: &Env) {
        for (i, child) in self.children.iter_mut().enumerate() {
            let Some(item) = data.get(i) else { break };
            let mut item = item.clone();
            child.event(ctx, event, &mut item, env);
            if !data[i].same(&item) {
                data[i] = item;
            }
        }
    }

    fn lifecycle(
        &mut self,
        ctx: &mut LifeCycleCtx,
        event: &LifeCycle,
        data: &Vector<T>,
        env: &Env,
    ) {
        if let LifeCycle::WidgetAdded = event {
            if self.sync_children(data.len()) {
                ctx.children_changed();
            }
        }
        for (child, item) in self.children.iter_mut().zip(data.iter()) {
            child.lifecycle(ctx, event, item, env);
        }
    }

    fn update(&mut self, ctx: &mut UpdateCtx, _old_data: &Vector<T>, data: &Vector<T>, env: &Env) {
        for (child, item) in self.children.iter_mut().zip(data.iter()) {
            child.update(ctx, item, env);
        }
        if self.sync_children(data.len()) {
            ctx.children_changed();
        }
    }

    fn layout(
        &mut self,
        ctx: &mut LayoutCtx,
        bc: &BoxConstraints,
        data: &Vector<T>,
        env: &Env,
    ) -> Size {
        let gap = theme::grid(1.0);
        let width = if bc.max().width.is_finite() {
            bc.max().width
        } else {
            Self::MIN_COLUMN_WIDTH * Self::MAX_COLUMNS as f64
        };
        let columns = (((width + gap) / (Self::MIN_COLUMN_WIDTH + gap)) as usize)
            .clamp(Self::MIN_COLUMNS, Self::MAX_COLUMNS);
        let column_width = ((width - gap * (columns - 1) as f64) / columns as f64).max(0.0);
        let child_bc = BoxConstraints::new(
            Size::new(column_width, 0.0),
            Size::new(column_width, f64::INFINITY),
        );

        let mut y = 0.0;
        let mut row_height: f64 = 0.0;
        for (i, (child, item)) in self.children.iter_mut().zip(data.iter()).enumerate() {
            let column = i % columns;
            if column == 0 && i > 0 {
                y += row_height + gap;
                row_height = 0.0;
            }
            let size = child.layout(ctx, &child_bc, item, env);
            child.set_origin(ctx, Point::new(column as f64 * (column_width + gap), y));
            row_height = row_height.max(size.height);
        }
        y += row_height;
        bc.constrain(Size::new(width, y))
    }

    fn paint(&mut self, ctx: &mut PaintCtx, data: &Vector<T>, env: &Env) {
        for (child, item) in self.children.iter_mut().zip(data.iter()) {
            child.paint(ctx, item, env);
        }
    }
}

/// Spotify DJ: a card that starts a fresh DJ session.
fn dj_card() -> impl Widget<AppState> {
    let size = theme::grid(16.0);
    let cover = RemoteImage::new(utils::placeholder_widget(), |_: &AppState, _| {
        Some("https://lexicon-assets.spotifycdn.com/DJ-Beta-CoverArt-300.jpg".into())
    })
    .fix_size(size, size)
    .clip(Size::new(size, size).to_rounded_rect(4.0));
    let text = Flex::column()
        .with_child(
            Label::new("DJ")
                .with_font(theme::UI_FONT_MEDIUM)
                .fix_width(size)
                .align_left(),
        )
        .with_spacer(2.0)
        .with_child(
            Label::new("All kinds of music, picked by your own AI DJ.")
                .with_line_break_mode(LineBreaking::WordWrap)
                .with_text_color(theme::PLACEHOLDER_COLOR)
                .with_text_size(theme::TEXT_SIZE_SMALL)
                .fix_width(size)
                .align_left(),
        );
    Flex::column().with_default_spacer().with_child(
        Flex::column()
            .with_child(cover)
            .with_default_spacer()
            .with_child(text)
            .padding(theme::grid(1.0))
            .link()
            .rounded(theme::BUTTON_BORDER_RADIUS)
            .on_left_click(|ctx, _, _, _| ctx.submit_command(cmd::PLAY_DJ))
            .align_left(),
    )
}

fn simple_title_label(title: &str) -> impl Widget<AppState> {
    Flex::column().with_default_spacer().with_child(
        Label::new(title)
            .with_text_size(theme::grid(2.5))
            .align_left()
            .padding((theme::grid(1.5), 0.0)),
    )
}

fn made_for_you() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::made_for_you),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().get_made_for_you(),
            |_, data, q| data.home_detail.made_for_you.defer(q),
            |_, data, r| data.home_detail.made_for_you.update(r),
        )
}

fn recommended_stations() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::recommended_stations),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().recommended_stations(),
            |_, data, q| data.home_detail.recommended_stations.defer(q),
            |_, data, r| data.home_detail.recommended_stations.update(r),
        )
}

fn uniquely_yours_results_widget() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |results: &WithCtx<MixedView>, _| results.data.playlists.is_empty(),
        Empty,
        Flex::column()
            .with_default_spacer()
            .with_child(
                Label::new("Uniquely yours")
                    .with_text_size(theme::grid(2.5))
                    .align_left()
                    .padding((theme::grid(1.5), theme::grid(1.5))),
            )
            .with_child(
                Scroll::new(Flex::row().with_child(playlist_results_widget())).align_left(),
            ),
    )
}

fn uniquely_yours() -> impl Widget<AppState> {
    Async::new(spinner_widget, uniquely_yours_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::uniquely_yours),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().uniquely_yours(),
            |_, data, q| data.home_detail.uniquely_yours.defer(q),
            |_, data, r| data.home_detail.uniquely_yours.update(r),
        )
}

fn user_top_mixes() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::user_top_mixes),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().get_top_mixes(),
            |_, data, q| data.home_detail.user_top_mixes.defer(q),
            |_, data, r| data.home_detail.user_top_mixes.update(r),
        )
}

fn best_of_artists() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::best_of_artists),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().best_of_artists(),
            |_, data, q| data.home_detail.best_of_artists.defer(q),
            |_, data, r| data.home_detail.best_of_artists.update(r),
        )
}

pub fn your_shows() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::your_shows),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().your_shows(),
            |_, data, q| data.home_detail.your_shows.defer(q),
            |_, data, r| data.home_detail.your_shows.update(r),
        )
        .on_command_async(
            LOAD_SHOWS,
            |_| WebApi::global().get_saved_shows().map(Shows::new),
            |_, data, q| {
                data.home_detail.your_shows.defer(q);
                data.with_library_mut(|library| {
                    library.saved_shows.defer_default();
                });
            },
            |_, data, r| {
                data.home_detail.your_shows.update((
                    (),
                    r.1.clone().map(|saved_shows| MixedView {
                        title: "Saved Shows".into(),
                        playlists: Vec::new().into(),
                        artists: Vec::new().into(),
                        albums: Vec::new().into(),
                        shows: saved_shows.shows,
                    }),
                ));
                data.with_library_mut(|library| {
                    library.saved_shows.update(r);
                });
            },
        )
        .on_command_async(
            SAVE_SHOW,
            |a| WebApi::global().save_show(&a.id),
            |_, data, s| {
                data.with_library_mut(move |library| {
                    library.add_show(s);
                });
            },
            |_, data, (_, r)| {
                if let Err(err) = r {
                    data.error_alert(err);
                } else {
                    data.info_alert("Show added to library.");
                }
            },
        )
        .on_command_async(
            UNSAVE_SHOW,
            |l| WebApi::global().unsave_show(&l.id),
            |_, data, l| {
                data.with_library_mut(|library| {
                    library.remove_show(&l.id);
                });
            },
            |_, data, (_, r)| {
                if let Err(err) = r {
                    data.error_alert(err);
                } else {
                    data.info_alert("Show removed from library.");
                }
            },
        )
}

fn jump_back_in() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::jump_back_in),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().jump_back_in(),
            |_, data, q| data.home_detail.jump_back_in.defer(q),
            |_, data, r| data.home_detail.jump_back_in.update(r),
        )
}

pub fn shows_that_you_might_like() -> impl Widget<AppState> {
    Async::new(spinner_widget, loaded_results_widget, || Empty)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::shows_that_you_might_like),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().shows_that_you_might_like(),
            |_, data, q| data.home_detail.shows_that_you_might_like.defer(q),
            |_, data, r| data.home_detail.shows_that_you_might_like.update(r),
        )
}

pub fn loaded_results_widget() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |results: &WithCtx<MixedView>, _| {
            results.data.artists.is_empty()
                && results.data.albums.is_empty()
                && results.data.playlists.is_empty()
                && results.data.shows.is_empty()
        },
        Empty,
        Flex::column().with_child(title_label()).with_child(
            Scroll::new(
                Flex::row()
                    .with_child(playlist_results_widget())
                    .with_child(album_results_widget())
                    .with_child(artist_results_widget())
                    .with_child(show_results_widget()),
            )
            .align_left(),
        ),
    )
}

fn title_label() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |title_check: &Arc<str>, _| title_check.is_empty(),
        Empty,
        Flex::column()
            .with_default_spacer()
            .with_child(
                Label::raw()
                    .with_text_size(theme::grid(2.5))
                    .align_left()
                    .padding((theme::grid(1.5), theme::grid(0.5))),
            )
            .with_default_spacer()
            .align_left(),
    )
    .lens(Ctx::data().then(MixedView::title))
}

fn artist_results_widget() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |artists: &Vector<Artist>, _| artists.is_empty(),
        Empty,
        Scroll::new(List::new(|| artist::artist_widget(true)).horizontal())
            .horizontal()
            .align_left(),
    )
    .lens(Ctx::data().then(MixedView::artists))
}

fn album_results_widget() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |playlists: &WithCtx<MixedView>, _| playlists.data.albums.is_empty(),
        Empty,
        Flex::column().with_child(
            Scroll::new(List::new(|| album::album_widget(true)).horizontal())
                .horizontal()
                .align_left()
                .lens(Ctx::map(MixedView::albums)),
        ),
    )
}

fn playlist_results_widget() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |playlists: &WithCtx<MixedView>, _| playlists.data.playlists.is_empty(),
        Empty,
        Flex::column().with_child(
            Scroll::new(List::new(|| playlist::playlist_widget(true)).horizontal())
                .horizontal()
                .align_left()
                .lens(Ctx::map(MixedView::playlists)),
        ),
    )
}

fn show_results_widget() -> impl Widget<WithCtx<MixedView>> {
    Either::new(
        |shows: &WithCtx<Vector<Arc<Show>>>, _| shows.data.is_empty(),
        Empty,
        Flex::column().with_child(
            Scroll::new(List::new(|| show::show_widget(true)).horizontal()).align_left(),
        ),
    )
    .lens(Ctx::map(MixedView::shows))
}

fn user_top_artists_widget() -> impl Widget<AppState> {
    Async::new(
        spinner_widget,
        || Scroll::new(List::new(|| artist::artist_widget(true)).horizontal()).horizontal(),
        error_widget,
    )
    .lens(AppState::home_detail.then(HomeDetail::user_top_artists))
    .on_command_async(
        LOAD_MADE_FOR_YOU,
        |_| WebApi::global().get_user_top_artist(),
        |_, data, d| data.home_detail.user_top_artists.defer(d),
        |_, data, r| data.home_detail.user_top_artists.update(r),
    )
}

fn top_tracks_widget() -> impl Widget<WithCtx<Vector<Arc<Track>>>> {
    playable::list_widget(playable::Display {
        track: track::Display {
            title: true,
            album: true,
            popularity: true,
            cover: true,
            ..track::Display::empty()
        },
    })
}

fn user_top_tracks_widget() -> impl Widget<AppState> {
    Async::new(spinner_widget, top_tracks_widget, error_widget)
        .lens(
            Ctx::make(
                AppState::common_ctx,
                AppState::home_detail.then(HomeDetail::user_top_tracks),
            )
            .then(Ctx::in_promise()),
        )
        .on_command_async(
            LOAD_MADE_FOR_YOU,
            |_| WebApi::global().get_user_top_tracks(),
            |_, data, d| data.home_detail.user_top_tracks.defer(d),
            |_, data, r| data.home_detail.user_top_tracks.update(r),
        )
}
