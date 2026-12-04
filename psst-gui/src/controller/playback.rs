use std::{
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

use crossbeam_channel::Sender;
use druid::{
    im::Vector,
    widget::{prelude::*, Controller},
    Code, ExtEventSink, InternalLifeCycle, KbKey, WindowHandle,
};
use psst_core::{
    audio::{normalize::NormalizationLevel, output::DefaultAudioOutput},
    cache::Cache,
    cdn::Cdn,
    item_id::ItemId,
    lastfm::LastFmClient,
    player::{item::PlaybackItem, PlaybackConfig, Player, PlayerCommand, PlayerEvent},
    session::SessionService,
};
use rustfm_scrobble::Scrobbler;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    cmd,
    data::Nav,
    data::{
        AppState, Config, NowPlaying, Playable, Playback, PlaybackOrigin, PlaybackState,
        QueueBehavior, QueueEntry, Track,
    },
    soloist::{
        Soloist, SoloistCommand, SoloistDirs, SoloistStatus, SoloistTrack, SoloistUpdate,
        DJ_URI, SOLOIST_UPDATE,
    },
    ui::lyrics,
    webapi::WebApi,
};

pub struct PlaybackController {
    sender: Option<Sender<PlayerEvent>>,
    thread: Option<JoinHandle<()>>,
    output: Option<DefaultAudioOutput>,
    media_controls: Option<MediaControls>,
    has_scrobbled: bool,
    scrobbler: Option<Scrobbler>,
    startup: bool,
    restored: bool,
    resume_at: Option<(ItemId, Duration)>,
    /// Where DJ's next segment is, while DJ plays, and whether it is being
    /// fetched already.
    dj_next: Option<Arc<str>>,
    dj_fetching: bool,
    event_sink: Option<ExtEventSink>,
    /// Spotify Soloist, when the user set a Soloist key: every playback
    /// command goes there instead of psst's own engine.
    soloist: Option<Soloist>,
    soloist_status: Option<SoloistStatus>,
    soloist_playing: bool,
}
fn init_scrobbler_instance(data: &AppState) -> Option<Scrobbler> {
    if data.config.lastfm_enable {
        if let (Some(api_key), Some(api_secret), Some(session_key)) = (
            data.config.lastfm_api_key.as_deref(),
            data.config.lastfm_api_secret.as_deref(),
            data.config.lastfm_session_key.as_deref(),
        ) {
            match LastFmClient::create_scrobbler(Some(api_key), Some(api_secret), Some(session_key))
            {
                Ok(scr) => {
                    log::info!("Last.fm Scrobbler instance created/updated.");
                    return Some(scr);
                }
                Err(e) => {
                    log::warn!("Failed to create/update Last.fm Scrobbler instance: {e}");
                }
            }
        } else {
            log::info!("Last.fm credentials incomplete or removed, clearing Scrobbler instance.");
        }
    } else {
        log::info!("Last.fm scrobbling is disabled, clearing Scrobbler instance.");
    }
    None
}

impl PlaybackController {
    fn dj_active(&self, data: &AppState) -> bool {
        data.playback
            .queue
            .last()
            .is_some_and(|entry| matches!(entry.origin, PlaybackOrigin::Dj))
    }

    pub fn new() -> Self {
        Self {
            sender: None,
            thread: None,
            output: None,
            media_controls: None,
            has_scrobbled: false,
            scrobbler: None,
            startup: true,
            restored: false,
            resume_at: None,
            dj_next: None,
            dj_fetching: false,
            event_sink: None,
            soloist: None,
            soloist_status: None,
            soloist_playing: false,
        }
    }

    fn open_audio_output_and_start_threads(
        &mut self,
        session: SessionService,
        config: PlaybackConfig,
        event_sink: ExtEventSink,
        widget_id: WidgetId,
        #[allow(unused_variables)] window: &WindowHandle,
    ) {
        let output = DefaultAudioOutput::open().unwrap();
        let cache_dir = Config::cache_dir().unwrap();
        let proxy_url = Config::proxy();
        let player = Player::new(
            session.clone(),
            Cdn::new(session, proxy_url.as_deref()).unwrap(),
            Cache::new(cache_dir).unwrap(),
            config,
            &output,
        );

        self.media_controls = Self::create_media_controls(player.sender(), window)
            .map_err(|err| log::error!("failed to connect to media control interface: {err:?}"))
            .ok();

        self.sender = Some(player.sender());
        self.event_sink = Some(event_sink.clone());
        self.thread = Some(thread::spawn(move || {
            Self::service_events(player, event_sink, widget_id);
        }));
        self.output.replace(output);
    }

    fn service_events(mut player: Player, event_sink: ExtEventSink, widget_id: WidgetId) {
        for event in player.receiver() {
            // Forward events that affect the UI state to the UI thread.
            match &event {
                PlayerEvent::Loading { item } => {
                    event_sink
                        .submit_command(cmd::PLAYBACK_LOADING, item.item_id, widget_id)
                        .unwrap();
                }
                PlayerEvent::Playing { path, position } => {
                    let progress = position.to_owned();
                    event_sink
                        .submit_command(cmd::PLAYBACK_PLAYING, (path.item_id, progress), widget_id)
                        .unwrap();
                }
                PlayerEvent::Pausing { .. } => {
                    event_sink
                        .submit_command(cmd::PLAYBACK_PAUSING, (), widget_id)
                        .unwrap();
                }
                PlayerEvent::Resuming { .. } => {
                    event_sink
                        .submit_command(cmd::PLAYBACK_RESUMING, (), widget_id)
                        .unwrap();
                }
                PlayerEvent::Position { position, .. } => {
                    let progress = position.to_owned();
                    event_sink
                        .submit_command(cmd::PLAYBACK_PROGRESS, progress, widget_id)
                        .unwrap();
                }
                PlayerEvent::Blocked { .. } => {
                    event_sink
                        .submit_command(cmd::PLAYBACK_BLOCKED, (), widget_id)
                        .unwrap();
                }
                PlayerEvent::Stopped => {
                    event_sink
                        .submit_command(cmd::PLAYBACK_STOPPED, (), widget_id)
                        .unwrap();
                }
                PlayerEvent::Loaded {
                    result: Err(err), ..
                } => {
                    event_sink
                        .submit_command(cmd::PLAYBACK_LOAD_FAILED, err.to_string(), widget_id)
                        .unwrap();
                }
                _ => {}
            }

            // Let the player react to its internal events.
            player.handle(event);
        }
    }

    fn create_media_controls(
        sender: Sender<PlayerEvent>,
        #[allow(unused_variables)] window: &WindowHandle,
    ) -> Result<MediaControls, souvlaki::Error> {
        let hwnd = {
            #[cfg(target_os = "windows")]
            {
                use raw_window_handle::{HasRawWindowHandle, RawWindowHandle};
                let handle = match window.raw_window_handle() {
                    RawWindowHandle::Win32(h) => h,
                    _ => unreachable!(),
                };
                Some(handle.hwnd)
            }
            #[cfg(not(target_os = "windows"))]
            None
        };

        let mut media_controls = MediaControls::new(PlatformConfig {
            dbus_name: format!("com.jpochyla.psst.{}", random_lowercase_string(8)).as_str(),
            display_name: "Psst",
            hwnd,
        })?;

        media_controls.attach(move |event| {
            Self::handle_media_control_event(event, &sender);
        })?;

        Ok(media_controls)
    }

    fn handle_media_control_event(event: MediaControlEvent, sender: &Sender<PlayerEvent>) {
        let cmd = match event {
            MediaControlEvent::Play => PlayerEvent::Command(PlayerCommand::Resume),
            MediaControlEvent::Pause => PlayerEvent::Command(PlayerCommand::Pause),
            MediaControlEvent::Toggle => PlayerEvent::Command(PlayerCommand::PauseOrResume),
            MediaControlEvent::Next => PlayerEvent::Command(PlayerCommand::Next),
            MediaControlEvent::Previous => PlayerEvent::Command(PlayerCommand::Previous),
            MediaControlEvent::SetPosition(MediaPosition(duration)) => {
                PlayerEvent::Command(PlayerCommand::Seek { position: duration })
            }
            _ => {
                return;
            }
        };
        sender.send(cmd).unwrap();
    }

    fn update_media_control_playback(&mut self, playback: &Playback) {
        if let Some(media_controls) = self.media_controls.as_mut() {
            let progress = playback
                .now_playing
                .as_ref()
                .map(|now_playing| MediaPosition(now_playing.progress));
            media_controls
                .set_playback(match playback.state {
                    PlaybackState::Loading | PlaybackState::Stopped => MediaPlayback::Stopped,
                    PlaybackState::Playing => MediaPlayback::Playing { progress },
                    PlaybackState::Paused => MediaPlayback::Paused { progress },
                })
                .unwrap_or_default();
        }
    }

    fn update_media_control_metadata(&mut self, playback: &Playback) {
        if let Some(media_controls) = self.media_controls.as_mut() {
            let title = playback.now_playing.as_ref().map(|p| p.item.name().clone());
            let album = playback
                .now_playing
                .as_ref()
                .and_then(|p| p.item.track())
                .map(|t| t.album_name());
            let artist = playback
                .now_playing
                .as_ref()
                .and_then(|p| p.item.track())
                .map(|t| t.artist_name());
            let duration = playback.now_playing.as_ref().map(|p| p.item.duration());
            let cover_url = playback
                .now_playing
                .as_ref()
                .and_then(|p| p.cover_image_url(512.0, 512.0));
            media_controls
                .set_metadata(MediaMetadata {
                    title: title.as_deref(),
                    album: album.as_deref(),
                    artist: artist.as_deref(),
                    duration,
                    cover_url,
                })
                .unwrap();
        }
    }

    fn send(&mut self, event: PlayerEvent) {
        if let Some(s) = &self.sender {
            s.send(event)
                .map_err(|e| log::error!("error sending message: {e:?}"))
                .ok();
        }
    }

    fn report_now_playing(&mut self, playback: &Playback) {
        if let Some(now_playing) = playback
            .now_playing
            .as_ref()
            .filter(|np| !np.item.is_speech())
        {
            if let Playable::Track(track) = &now_playing.item {
                if let Some(scrobbler) = &self.scrobbler {
                    let artist = track.artist_name();
                    let title = track.name.clone();
                    let album = track.album.clone();

                    if let Err(e) = LastFmClient::now_playing_song(
                        scrobbler,
                        artist.as_ref(),
                        title.as_ref(),
                        album.as_ref().map(|a| a.name.as_ref()),
                    ) {
                        log::warn!("failed to report 'Now Playing' to Last.fm: {e}");
                    } else {
                        log::info!("reported 'Now Playing' to Last.fm: {artist} - {title}");
                    }
                } else {
                    log::debug!("Last.fm not configured, skipping now_playing report.");
                }
            }
        }
    }

    fn report_scrobble(&mut self, playback: &Playback) {
        if let Some(now_playing) = playback
            .now_playing
            .as_ref()
            .filter(|np| !np.item.is_speech())
        {
            if let Playable::Track(track) = &now_playing.item {
                if now_playing.progress >= track.duration / 2 && !self.has_scrobbled {
                    if let Some(scrobbler) = &self.scrobbler {
                        let artist = track.artist_name();
                        let title = track.name.clone();
                        let album = track.album.clone();

                        if let Err(e) = LastFmClient::scrobble_song(
                            scrobbler,
                            artist.as_ref(),
                            title.as_ref(),
                            album.as_ref().map(|a| a.name.as_ref()),
                        ) {
                            log::warn!("failed to scrobble track to Last.fm: {e}");
                        } else {
                            log::info!("scrobbled track to Last.fm: {artist} - {title}");
                            self.has_scrobbled = true;
                        }
                    } else {
                        log::debug!("Last.fm not configured, skipping scrobble.");
                    }
                }
            }
        }
    }

    /// Fetch a DJ segment off the UI thread; `start` replaces the queue with
    /// it, otherwise it is appended.
    fn fetch_dj_page(&mut self, widget_id: WidgetId, start: bool) {
        let Some(sink) = self.event_sink.clone() else {
            return;
        };
        if self.dj_fetching {
            return;
        }
        // A fresh start opens a new session, except for "Let DJ pick", which
        // moves on to the session's next set.
        let next = self.dj_next.clone();
        if !start && next.is_none() {
            return;
        }
        self.dj_fetching = true;
        thread::spawn(move || {
            let result = WebApi::global()
                .get_dj_page(next.as_deref())
                .map_err(|err| err.to_string());
            let _ = sink.submit_command(cmd::DJ_PAGE_LOADED, (start, result), widget_id);
        });
    }

    /// DJ's songs are appended to both the player's queue and the shown one,
    /// so DJ carries on past the end of a segment.
    fn append_to_queue(&mut self, data: &mut AppState, tracks: &Vector<Arc<Track>>) {
        let items: Vec<PlaybackItem> = tracks
            .iter()
            .map(|track| PlaybackItem {
                item_id: track.id.0,
                norm_level: NormalizationLevel::Track,
            })
            .collect();
        self.send(PlayerEvent::Command(PlayerCommand::AppendToQueue { items }));
        data.playback
            .queue
            .extend(tracks.iter().map(|track| QueueEntry {
                item: Playable::Track(track.clone()),
                origin: PlaybackOrigin::Dj,
            }));
    }

    /// Sends `command` to Soloist, if it is the engine. True when it is.
    fn soloist(&self, command: SoloistCommand) -> bool {
        match &self.soloist {
            Some(soloist) => {
                soloist.send(command);
                true
            }
            None => false,
        }
    }

    /// The queue as Soloist commands: an album, playlist or show plays as
    /// its context from the chosen item, so Soloist keeps the order and goes
    /// on after the list; anything else plays as a list.
    fn soloist_play(&self, items: &Vector<QueueEntry>, position: usize) -> bool {
        let Some(soloist) = &self.soloist else {
            return false;
        };
        let uris: Vec<String> = items
            .iter()
            .filter(|entry| !entry.item.is_speech())
            .filter_map(|entry| entry.item.id().to_uri())
            .collect();
        let position = items
            .iter()
            .take(position)
            .filter(|entry| !entry.item.is_speech())
            .count()
            .min(uris.len().saturating_sub(1));
        soloist.send(SoloistCommand::PlayList { uris, position });
        true
    }

    /// Soloist's reports as psst's playback state.
    fn soloist_update(&mut self, ctx: &mut EventCtx, data: &mut AppState, update: SoloistUpdate) {
        match update {
            SoloistUpdate::Status(status) => {
                if self.soloist_status.as_ref() != Some(&status) {
                    match &status {
                        SoloistStatus::Downloading => {
                            data.info_alert("Downloading Spotify Soloist…")
                        }
                        SoloistStatus::NeedsPairing => data.info_alert(format!(
                            "Open Spotify on your phone or another device, tap the devices \
                             button and choose \"{}\". You only do this once.",
                            crate::soloist::DEVICE_NAME
                        )),
                        SoloistStatus::Ready => {
                            data.info_alert("Spotify Soloist is ready.");
                            // Soloist starts from the volume and modes psst had.
                            self.set_volume(data.playback.volume);
                        }
                        SoloistStatus::Failed(why) => {
                            data.error_alert(format!("Spotify Soloist: {why}"))
                        }
                        SoloistStatus::Starting => {}
                    }
                    self.soloist_status = Some(status);
                }
            }
            SoloistUpdate::Track(track) => {
                let item = soloist_playable(&track);
                let origin = soloist_origin(&track, data);
                // What psst queued keeps its own, fuller data.
                let item = data
                    .queued_entry(item.id())
                    .map(|queued| queued.item)
                    .unwrap_or(item);
                self.has_scrobbled = false;
                data.start_playback(item, origin, Duration::ZERO);
                if !self.soloist_playing {
                    data.pause_playback();
                }
                self.update_media_control_playback(&data.playback);
                self.update_media_control_metadata(&data.playback);
                if let Some(now_playing) = &data.playback.now_playing {
                    let now_playing = now_playing.clone();
                    self.update_lyrics(ctx, data, &now_playing);
                }
                self.report_now_playing(&data.playback);
            }
            SoloistUpdate::Playing(position) => {
                self.soloist_playing = true;
                if data.playback.now_playing.is_some() {
                    data.resume_playback();
                    data.progress_playback(position);
                    self.report_scrobble(&data.playback);
                    self.update_media_control_playback(&data.playback);
                }
            }
            SoloistUpdate::Paused(position) => {
                self.soloist_playing = false;
                if data.playback.now_playing.is_some() {
                    data.pause_playback();
                    data.progress_playback(position);
                    self.update_media_control_playback(&data.playback);
                }
            }
            SoloistUpdate::Stopped => {
                self.soloist_playing = false;
                data.stop_playback();
                self.update_media_control_playback(&data.playback);
            }
        }
    }

    fn play(&mut self, items: &Vector<QueueEntry>, position: usize) {
        if self.soloist_play(items, position) {
            return;
        }
        let playback_items = items.iter().map(|queued| PlaybackItem {
            item_id: queued.item.id(),
            norm_level: match queued.origin {
                PlaybackOrigin::Album(_) => NormalizationLevel::Album,
                _ => NormalizationLevel::Track,
            },
        });
        let playback_items_vec: Vec<PlaybackItem> = playback_items.collect();

        // Make sure position is within bounds
        let position = if position >= playback_items_vec.len() {
            0
        } else {
            position
        };

        self.send(PlayerEvent::Command(PlayerCommand::LoadQueue {
            items: playback_items_vec,
            position,
        }));
    }

    fn pause(&mut self) {
        if self.soloist(SoloistCommand::Pause) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::Pause));
    }

    fn resume(&mut self) {
        if self.soloist(SoloistCommand::Resume) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::Resume));
    }

    fn pause_or_resume(&mut self) {
        if self.soloist.is_some() {
            // Soloist has no toggle; the shown state decides.
            let playing = self.soloist_playing;
            self.soloist(if playing {
                SoloistCommand::Pause
            } else {
                SoloistCommand::Resume
            });
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::PauseOrResume));
    }

    fn play_restored(&mut self, data: &AppState) -> bool {
        let restored = std::mem::take(&mut self.restored);
        if restored {
            self.resume_at = data
                .playback
                .now_playing
                .as_ref()
                .filter(|now_playing| !now_playing.progress.is_zero())
                .map(|now_playing| (now_playing.item.id(), now_playing.progress));
            self.play(&data.playback.queue, 0);
        }
        restored
    }

    fn previous(&mut self) {
        if self.soloist(SoloistCommand::Previous) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::Previous));
    }

    fn next(&mut self) {
        if self.soloist(SoloistCommand::Next) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::Next));
    }

    fn stop(&mut self) {
        if self.soloist(SoloistCommand::Pause) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::Stop));
    }

    fn seek(&mut self, position: Duration) {
        if self.soloist(SoloistCommand::Seek(position)) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::Seek { position }));
    }

    fn seek_relative(&mut self, data: &AppState, forward: bool) {
        if let Some(now_playing) = &data.playback.now_playing {
            let seek_duration = Duration::from_secs(data.config.seek_duration as u64);

            // Calculate new position, ensuring it does not exceed duration for forward seeks.
            let seek_position = if forward {
                now_playing.progress + seek_duration
            } else {
                now_playing.progress.saturating_sub(seek_duration)
            }
            .min(now_playing.item.duration());

            self.seek(seek_position);
        }
    }

    fn set_volume(&mut self, volume: f64) {
        if self.soloist(SoloistCommand::Volume(volume)) {
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::SetVolume { volume }));
    }

    fn add_to_queue(&mut self, item: &PlaybackItem) {
        if let Some(uri) = item.item_id.to_uri() {
            if self.soloist(SoloistCommand::AddToQueue(uri)) {
                return;
            }
        }
        self.send(PlayerEvent::Command(PlayerCommand::AddToQueue {
            item: *item,
        }));
    }

    fn set_queue_behavior(&mut self, behavior: QueueBehavior) {
        if self.soloist.is_some() {
            let (shuffle, repeat) = match behavior {
                QueueBehavior::Sequential => (false, "off"),
                QueueBehavior::Random => (true, "off"),
                QueueBehavior::LoopTrack => (false, "track"),
                QueueBehavior::LoopAll => (false, "context"),
            };
            self.soloist(SoloistCommand::Shuffle(shuffle));
            self.soloist(SoloistCommand::Repeat(repeat));
            return;
        }
        self.send(PlayerEvent::Command(PlayerCommand::SetQueueBehavior {
            behavior: match behavior {
                QueueBehavior::Sequential => psst_core::player::queue::QueueBehavior::Sequential,
                QueueBehavior::Random => psst_core::player::queue::QueueBehavior::Random,
                QueueBehavior::LoopTrack => psst_core::player::queue::QueueBehavior::LoopTrack,
                QueueBehavior::LoopAll => psst_core::player::queue::QueueBehavior::LoopAll,
            },
        }));
    }

    fn update_lyrics(&mut self, ctx: &mut EventCtx, data: &AppState, now_playing: &NowPlaying) {
        if matches!(data.nav, Nav::Lyrics) {
            ctx.submit_command(lyrics::SHOW_LYRICS.with(now_playing.clone()));
        }
    }
}

impl<W> Controller<AppState, W> for PlaybackController
where
    W: Widget<AppState>,
{
    fn event(
        &mut self,
        child: &mut W,
        ctx: &mut EventCtx,
        event: &Event,
        data: &mut AppState,
        env: &Env,
    ) {
        match event {
            Event::Command(cmd) if cmd.is(cmd::SET_FOCUS) => {
                ctx.request_focus();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_LOADING) => {
                let item = cmd.get_unchecked(cmd::PLAYBACK_LOADING);
                self.restored = false;

                if let Some(queued) = data.queued_entry(*item) {
                    data.loading_playback(queued.item, queued.origin);
                    self.update_media_control_playback(&data.playback);
                    self.update_media_control_metadata(&data.playback);
                } else {
                    log::warn!("loaded item not found in playback queue");
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_PLAYING) => {
                let (item, progress) = cmd.get_unchecked(cmd::PLAYBACK_PLAYING);

                // The player always starts at the beginning, so a restored
                // item is moved to where it was left once it plays.
                let progress = match self.resume_at.take() {
                    Some((resumed, position)) if resumed == *item => {
                        self.seek(position);
                        position
                    }
                    _ => progress.to_owned(),
                };

                // Song has changed, so we reset the has_scrobbled value
                self.has_scrobbled = false;
                self.report_now_playing(&data.playback);

                if let Some(queued) = data.queued_entry(*item) {
                    if matches!(queued.origin, PlaybackOrigin::Dj)
                        && data
                            .playback
                            .queue
                            .last()
                            .is_some_and(|last| last.item.id() == *item)
                    {
                        self.fetch_dj_page(ctx.widget_id(), false);
                    }
                    data.start_playback(queued.item, queued.origin, progress);
                    self.update_media_control_playback(&data.playback);
                    self.update_media_control_metadata(&data.playback);
                    if let Some(now_playing) = &data.playback.now_playing {
                        self.update_lyrics(ctx, data, now_playing);
                    }
                } else {
                    log::warn!("played item not found in playback queue");
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_PROGRESS) => {
                let progress = cmd.get_unchecked(cmd::PLAYBACK_PROGRESS);
                data.progress_playback(progress.to_owned());

                self.report_scrobble(&data.playback);
                self.update_media_control_playback(&data.playback);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_PAUSING) => {
                data.pause_playback();
                self.update_media_control_playback(&data.playback);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_RESUMING) => {
                data.resume_playback();
                self.update_media_control_playback(&data.playback);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_BLOCKED) => {
                data.block_playback();
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_LOAD_FAILED) => {
                data.error_alert(cmd.get_unchecked(cmd::PLAYBACK_LOAD_FAILED));
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_STOPPED) => {
                self.restored = false;
                data.stop_playback();
                self.update_media_control_playback(&data.playback);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAYBACK_RESTORED) => {
                // Whatever was started in the meantime wins.
                if data.playback.now_playing.is_none() {
                    let item = cmd.get_unchecked(cmd::PLAYBACK_RESTORED);
                    data.restore_playback(item.clone(), data.config.last_position);
                    self.restored = true;
                    self.update_media_control_playback(&data.playback);
                    self.update_media_control_metadata(&data.playback);
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_DJ) && self.soloist.is_some() => {
                // Soloist plays Spotify DJ itself, voice and all.
                self.dj_next = None;
                self.soloist(SoloistCommand::Play(DJ_URI.into()));
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::DJ_PICK) && self.soloist.is_some() => {
                // "Let DJ pick" moves DJ on to its next set.
                self.soloist(SoloistCommand::Next);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(SOLOIST_UPDATE) => {
                let update = cmd.get_unchecked(SOLOIST_UPDATE).clone();
                self.soloist_update(ctx, data, update);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_DJ) => {
                // A new session: forget the old one's next segment.
                self.dj_next = None;
                self.dj_fetching = false;
                self.fetch_dj_page(ctx.widget_id(), true);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::DJ_PICK) => {
                // DJ's jump is a local skip: the session's next segment is a
                // new set, so start it now instead of after this one.
                if self.dj_next.is_some() {
                    self.dj_fetching = false;
                    self.fetch_dj_page(ctx.widget_id(), true);
                } else {
                    self.next();
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::DJ_PAGE_LOADED) => {
                let (start, result) = cmd.get_unchecked(cmd::DJ_PAGE_LOADED);
                self.dj_fetching = false;
                match result {
                    Ok(page) if !page.tracks.is_empty() => {
                        self.dj_next = page.next.clone();
                        if *start {
                            // DJ is a radio: its order is the order it talks
                            // in, so loop and shuffle stay off while it plays,
                            // as in the Spotify apps. The saved choice comes
                            // back with the next ordinary queue.
                            self.set_queue_behavior(QueueBehavior::Sequential);
                            data.playback.queue = page
                                .tracks
                                .iter()
                                .map(|track| QueueEntry {
                                    item: Playable::Track(track.clone()),
                                    origin: PlaybackOrigin::Dj,
                                })
                                .collect();
                            self.play(&data.playback.queue, 0);
                        } else if self.dj_active(data) {
                            self.append_to_queue(data, &page.tracks);
                        }
                    }
                    Ok(_) => data.error_alert("DJ has nothing to play right now."),
                    Err(err) => data.error_alert(format!("Couldn't start DJ: {err}")),
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_TRACKS) => {
                if self.dj_next.take().is_some() || self.dj_active(data) {
                    self.set_queue_behavior(data.playback.queue_behavior);
                }
                let payload = cmd.get_unchecked(cmd::PLAY_TRACKS);
                data.playback.queue = payload
                    .items
                    .iter()
                    .map(|item| QueueEntry {
                        origin: payload.origin.to_owned(),
                        item: item.to_owned(),
                    })
                    .collect();

                self.play(&data.playback.queue, payload.position);
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_PAUSE) => {
                self.pause();
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_RESUME) => {
                if !self.play_restored(data) {
                    self.resume();
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_PREVIOUS) => {
                self.previous();
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_NEXT) => {
                self.next();
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_STOP) => {
                self.stop();
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::ADD_TO_QUEUE) => {
                log::info!("adding to queue");
                let (entry, item) = cmd.get_unchecked(cmd::ADD_TO_QUEUE);

                self.add_to_queue(item);
                data.add_queued_entry(entry.clone());
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_QUEUE_BEHAVIOR) && self.dj_active(data) => {
                // Ignored during DJ, whose button is hidden anyway.
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_QUEUE_BEHAVIOR) => {
                let behavior = cmd.get_unchecked(cmd::PLAY_QUEUE_BEHAVIOR);
                data.set_queue_behavior(behavior.to_owned());
                self.set_queue_behavior(behavior.to_owned());
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::PLAY_SEEK) => {
                if let Some(now_playing) = &data.playback.now_playing {
                    let fraction = cmd.get_unchecked(cmd::PLAY_SEEK);
                    let position = Duration::from_secs_f64(
                        now_playing.item.duration().as_secs_f64() * fraction,
                    );
                    self.seek(position);
                }
                ctx.set_handled();
            }
            Event::Command(cmd) if cmd.is(cmd::SKIP_TO_POSITION) => {
                let location = cmd.get_unchecked(cmd::SKIP_TO_POSITION);
                self.seek(Duration::from_millis(*location));
                ctx.set_handled();
            }
            // Keyboard shortcuts.
            Event::KeyDown(key) if key.code == Code::Space => {
                if !self.play_restored(data) {
                    self.pause_or_resume();
                }
                ctx.set_handled();
            }
            Event::KeyDown(key) if key.code == Code::ArrowRight => {
                if key.mods.shift() {
                    self.next();
                } else {
                    self.seek_relative(data, true);
                }
                ctx.set_handled();
            }
            Event::KeyDown(key) if key.code == Code::ArrowLeft => {
                if key.mods.shift() {
                    self.previous();
                } else {
                    self.seek_relative(data, false);
                }
                ctx.set_handled();
            }
            Event::KeyDown(key) if key.key == KbKey::Character("+".to_string()) => {
                data.playback.volume = (data.playback.volume + 0.1).min(1.0);
                ctx.set_handled();
            }
            Event::KeyDown(key) if key.key == KbKey::Character("-".to_string()) => {
                data.playback.volume = (data.playback.volume - 0.1).max(0.0);
                ctx.set_handled();
            }
            _ => child.event(ctx, event, data, env),
        }
    }

    fn lifecycle(
        &mut self,
        child: &mut W,
        ctx: &mut LifeCycleCtx,
        event: &LifeCycle,
        data: &AppState,
        env: &Env,
    ) {
        match event {
            LifeCycle::WidgetAdded => {
                match (data.config.soloist_api_key_value(), Config::cache_dir()) {
                    (Some(key), Some(cache_dir)) => {
                        log::info!("playing through Spotify Soloist");
                        self.event_sink = Some(ctx.get_external_handle());
                        self.soloist = Some(Soloist::start(
                            key.to_string(),
                            SoloistDirs::under(&cache_dir),
                            ctx.get_external_handle(),
                            ctx.widget_id().into(),
                        ));
                    }
                    _ => self.open_audio_output_and_start_threads(
                        data.session.clone(),
                        data.config.playback(),
                        ctx.get_external_handle(),
                        ctx.widget_id(),
                        ctx.window(),
                    ),
                }

                // Initialize values loaded from the config.
                self.set_volume(data.playback.volume);
                self.set_queue_behavior(data.playback.queue_behavior);

                if let Some(track_id) = data.config.last_track {
                    ctx.submit_command(cmd::RESTORE_LAST_TRACK.with(track_id));
                } else if let Some(episode) = data.config.last_episode.clone() {
                    let item = Playable::Episode(Arc::new(episode.into()));
                    ctx.submit_command(cmd::PLAYBACK_RESTORED.with(item));
                }

                // Request focus so we can receive keyboard events.
                ctx.submit_command(cmd::SET_FOCUS.to(ctx.widget_id()));
            }
            LifeCycle::Internal(InternalLifeCycle::RouteFocusChanged { new: None, .. }) => {
                // Druid doesn't have any "ambient focus" concept, so we catch the situation
                // when the focus is being lost and sign up to get focused ourselves.
                ctx.submit_command(cmd::SET_FOCUS.to(ctx.widget_id()));
            }
            _ => {}
        }
        if self.startup {
            self.startup = false;
            self.scrobbler = init_scrobbler_instance(data);
        }
        child.lifecycle(ctx, event, data, env);
    }

    fn update(
        &mut self,
        child: &mut W,
        ctx: &mut UpdateCtx,
        old_data: &AppState,
        data: &AppState,
        env: &Env,
    ) {
        if !old_data.playback.volume.same(&data.playback.volume) {
            self.set_volume(data.playback.volume);
        }

        let lastfm_changed = old_data.config.lastfm_api_key != data.config.lastfm_api_key
            || old_data.config.lastfm_api_secret != data.config.lastfm_api_secret
            || old_data.config.lastfm_session_key != data.config.lastfm_session_key
            || old_data.config.lastfm_enable != data.config.lastfm_enable;

        if lastfm_changed {
            self.scrobbler = init_scrobbler_instance(data);
        }

        child.update(ctx, old_data, data, env);
    }
}

/// A track or episode Soloist reported, as psst shows it.
fn soloist_playable(track: &SoloistTrack) -> Playable {
    use crate::data::{AlbumLink, ArtistLink, Episode, EpisodeId, Image, ShowLink, TrackId};
    let images: Vector<Image> = track
        .cover
        .iter()
        .map(|url| Image {
            url: url.as_str().into(),
            width: Some(640),
            height: Some(640),
        })
        .collect();
    let id = ItemId::from_uri(&track.uri).unwrap_or_default();
    if track.is_episode {
        let (show_id, show_name) = track.album.clone().unwrap_or_default();
        return Playable::Episode(Arc::new(Episode {
            id: EpisodeId(id),
            name: track.name.as_str().into(),
            show: ShowLink {
                id: show_id.into(),
                name: show_name.into(),
            },
            images,
            description: "".into(),
            languages: Vector::new(),
            duration: track.duration,
            release_date: None,
            release_date_precision: None,
            resume_point: None,
        }));
    }
    Playable::Track(Arc::new(Track {
        id: TrackId(id),
        name: track.name.as_str().into(),
        album: track.album.as_ref().map(|(id, name)| AlbumLink {
            id: id.as_str().into(),
            name: name.as_str().into(),
            images: images.clone(),
        }),
        artists: track
            .artists
            .iter()
            .map(|(id, name)| ArtistLink {
                id: id.as_str().into(),
                name: name.as_str().into(),
            })
            .collect(),
        duration: track.duration,
        disc_number: 0,
        track_number: 0,
        explicit: track.explicit,
        is_local: false,
        local_path: None,
        is_playable: Some(true),
        popularity: None,
        track_pos: 0,
        lyrics: None,
    }))
}

/// Where Soloist's current item came from: DJ, or what psst queued.
fn soloist_origin(track: &SoloistTrack, data: &AppState) -> PlaybackOrigin {
    if track.context_uri.as_deref() == Some(DJ_URI) {
        return PlaybackOrigin::Dj;
    }
    let id = ItemId::from_uri(&track.uri).unwrap_or_default();
    data.queued_entry(id)
        .map(|queued| queued.origin)
        .or_else(|| {
            data.playback
                .now_playing
                .as_ref()
                .map(|now_playing| now_playing.origin.clone())
        })
        .unwrap_or(PlaybackOrigin::Home)
}

// This uses the current system time to generate a random lowercase string of a given length.
fn random_lowercase_string(len: usize) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let mut n = now;
    let mut chars = Vec::new();
    while n > 0 && chars.len() < len {
        let c = ((n % 26) as u8 + b'a') as char;
        chars.push(c);
        n /= 26;
    }
    while chars.len() < len {
        chars.push('a');
    }
    chars.into_iter().rev().collect()
}
