//! Spotify Soloist, Spotify's official headless player, as psst's playback
//! engine for accounts Spotify no longer gives audio keys to (see
//! librespot-org/librespot#1649).
//!
//! psst downloads Soloist from Spotify's build server, starts it hidden with
//! the user's own Soloist API key and talks to its documented local WebSocket
//! API (https://developer.spotify.com/documentation/soloist/reference/websocket-api).
//! Soloist logs in through Spotify Connect: the first time, the user picks
//! the "psst" device once in a Spotify app; Soloist keeps that session in its
//! data directory afterwards.

use std::{
    io::{Cursor, Read},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::{Receiver, Sender};
use druid::{ExtEventSink, Selector, Target};
use serde_json::{json, Value};
use tungstenite::{stream::MaybeTlsStream, Message, WebSocket};

/// The Spotify Connect name Soloist shows in the device picker.
pub const DEVICE_NAME: &str = "psst";
/// Spotify DJ, which Soloist plays itself, voice and all.
pub const DJ_URI: &str = "spotify:playlist:37i9dQZF1EYkqdzj48dyYq";

const CDN: &str = "soloist-builds.spotifycdn.com";
const ARCHIVE: &str = "soloist_release_windows_x86_64.zip";
const ARCHIVE_LIMIT: u64 = 80 * 1024 * 1024;
const DAY: u64 = 86_400;
/// Builds stop working 90 days after they were built.
const BUILD_LIFETIME: u64 = 90 * DAY;
const EXIT_EXPIRED: i32 = 10;

/// What psst asks Soloist to do.
#[derive(Clone, Debug)]
pub enum SoloistCommand {
    /// Play a track, album, playlist, episode or DJ URI.
    Play(String),
    /// Play `uris` as a list starting at `position`: the first song plays,
    /// the rest go to Soloist's queue.
    PlayList { uris: Vec<String>, position: usize },
    Resume,
    Pause,
    Next,
    Previous,
    Seek(Duration),
    /// 0.0 to 1.0.
    Volume(f64),
    Shuffle(bool),
    /// "off", "context" or "track".
    Repeat(&'static str),
    AddToQueue(String),
}

/// What Soloist reports back, already in psst's terms.
#[derive(Clone, Debug)]
pub enum SoloistUpdate {
    /// Starting, downloading, waiting for the device to be picked, ready or
    /// failed: a sentence for the user.
    Status(SoloistStatus),
    Track(SoloistTrack),
    Playing(Duration),
    Paused(Duration),
    Stopped,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SoloistStatus {
    Starting,
    Downloading,
    /// Running, but no Spotify Connect session yet.
    NeedsPairing,
    Ready,
    Failed(String),
}

/// The item Soloist is playing, from its entity envelope.
#[derive(Clone, Debug)]
pub struct SoloistTrack {
    pub uri: String,
    pub name: String,
    pub artists: Vec<(String, String)>,
    pub album: Option<(String, String)>,
    pub cover: Option<String>,
    pub duration: Duration,
    pub explicit: bool,
    pub is_episode: bool,
    pub context_uri: Option<String>,
}

pub const SOLOIST_UPDATE: Selector<SoloistUpdate> = Selector::new("app.soloist.update");

/// The running engine: send commands, drop to stop Soloist.
pub struct Soloist {
    commands: Sender<SoloistCommand>,
}

impl Soloist {
    pub fn start(key: String, dirs: SoloistDirs, sink: ExtEventSink, target: Target) -> Self {
        let (commands, receiver) = crossbeam_channel::unbounded();
        thread::Builder::new()
            .name("soloist".into())
            .spawn(move || {
                let notify = |update: SoloistUpdate| {
                    let _ = sink.submit_command(SOLOIST_UPDATE, update, target);
                };
                if let Err(err) = run(&key, &dirs, &receiver, &notify) {
                    log::error!("soloist: {err}");
                    notify(SoloistUpdate::Status(SoloistStatus::Failed(err)));
                }
            })
            .expect("failed to spawn the Soloist thread");
        Self { commands }
    }

    pub fn send(&self, command: SoloistCommand) {
        let _ = self.commands.send(command);
    }
}

#[derive(Clone)]
pub struct SoloistDirs {
    /// Downloaded builds, one folder per build.
    pub builds: PathBuf,
    /// Soloist's own data: its Spotify Connect session and runtime files.
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl SoloistDirs {
    pub fn under(cache_dir: &Path) -> Self {
        let root = cache_dir.join("soloist");
        Self {
            builds: root.join("builds"),
            data: root.join("data"),
            cache: root.join("cache"),
        }
    }
}

fn run(
    key: &str,
    dirs: &SoloistDirs,
    commands: &Receiver<SoloistCommand>,
    notify: &dyn Fn(SoloistUpdate),
) -> Result<(), String> {
    if !cfg!(windows) {
        return Err("psst only sets up Soloist on Windows so far.".into());
    }
    notify(SoloistUpdate::Status(SoloistStatus::Starting));
    for dir in [&dirs.builds, &dirs.data, &dirs.cache] {
        std::fs::create_dir_all(dir).map_err(|err| format!("can't create {dir:?}: {err}"))?;
    }
    let mut exe = installed_build(&dirs.builds);
    let mut downloaded = false;
    loop {
        let path = match exe.take() {
            Some(path) => path,
            None => {
                notify(SoloistUpdate::Status(SoloistStatus::Downloading));
                downloaded = true;
                download(&dirs.builds)?
            }
        };
        match serve(&path, key, dirs, commands, notify)? {
            Exit::Stopped => return Ok(()),
            // An expired build: fetch the current one, once.
            Exit::Expired if !downloaded => {
                let _ = std::fs::remove_dir_all(path.parent().unwrap_or(&path));
            }
            Exit::Expired => {
                return Err(
                    "Spotify's current Soloist build has expired. Try again later.".into(),
                )
            }
            Exit::Crashed(why) => return Err(why),
        }
    }
}

enum Exit {
    Stopped,
    Expired,
    Crashed(String),
}

/// The newest downloaded build that hasn't expired.
fn installed_build(builds: &Path) -> Option<PathBuf> {
    let now = now();
    std::fs::read_dir(builds)
        .ok()?
        .filter_map(|entry| {
            let dir = entry.ok()?.path();
            let built: u64 = dir.file_name()?.to_str()?.parse().ok()?;
            let exe = dir.join("soloist.exe");
            (exe.is_file() && now < built + BUILD_LIFETIME - DAY).then_some((built, exe))
        })
        .max_by_key(|(built, _)| *built)
        .map(|(_, exe)| exe)
}

/// Downloads Spotify's Windows build, extracts `soloist.exe` and checks that
/// it runs, into `builds/<build timestamp>/`.
fn download(builds: &Path) -> Result<PathBuf, String> {
    let url = format!("https://{CDN}/{ARCHIVE}");
    log::info!("soloist: downloading {url}");
    let mut response = ureq::get(&url)
        .call()
        .map_err(|err| format!("couldn't download Soloist: {err}"))?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(ARCHIVE_LIMIT)
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|err| format!("couldn't download Soloist: {err}"))?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|err| format!("Soloist's download isn't a zip: {err}"))?;
    let stage = builds.join(format!("staging-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).map_err(|err| err.to_string())?;
    let exe = stage.join("soloist.exe");
    {
        let index = (0..archive.len())
            .find(|&i| {
                archive.by_index(i).is_ok_and(|f| {
                    f.is_file()
                        && Path::new(f.name()).file_name() == Some("soloist.exe".as_ref())
                })
            })
            .ok_or("Soloist's download has no soloist.exe")?;
        let mut file = archive.by_index(index).map_err(|err| err.to_string())?;
        let mut out = std::fs::File::create(&exe).map_err(|err| err.to_string())?;
        std::io::copy(&mut file, &mut out).map_err(|err| err.to_string())?;
    }
    let output = hidden(Command::new(&exe).arg("--version"))
        .output()
        .map_err(|err| format!("the downloaded Soloist won't run: {err}"))?;
    let built = build_time(&String::from_utf8_lossy(&output.stdout))
        .ok_or("couldn't read the downloaded Soloist's version")?;
    if now() >= built + BUILD_LIFETIME {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("Spotify's current Soloist build has expired. Try again later.".into());
    }
    let dir = builds.join(built.to_string());
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::rename(&stage, &dir).map_err(|err| err.to_string())?;
    log::info!("soloist: installed build {built}");
    Ok(dir.join("soloist.exe"))
}

/// `soloist <version> ... build <unix time> ...` from `--version`.
fn build_time(version: &str) -> Option<u64> {
    let words: Vec<&str> = version.split_whitespace().collect();
    if words.first() != Some(&"soloist") {
        return None;
    }
    let at = words.iter().position(|w| *w == "build")?;
    words.get(at + 1)?.parse().ok()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// No console window for Soloist.
fn hidden(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Stops Soloist with psst, however psst's thread ends.
struct Owned(Child);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// Runs one Soloist process until psst stops it or it exits.
fn serve(
    exe: &Path,
    key: &str,
    dirs: &SoloistDirs,
    commands: &Receiver<SoloistCommand>,
    notify: &dyn Fn(SoloistUpdate),
) -> Result<Exit, String> {
    for stale in ["ws.port", "ws.addr"] {
        let _ = std::fs::remove_file(dirs.data.join(stale));
    }
    let log = std::fs::File::create(dirs.data.join("soloist-output.log")).ok();
    let mut command = Command::new(exe);
    // Soloist only takes its key on the command line. Never log this command.
    command
        .args(["--device-name", DEVICE_NAME, "--api-key", key])
        .args(["--ws", "127.0.0.1:0", "--cache-size", "512"])
        .arg("--data-dir")
        .arg(&dirs.data)
        .arg("--cache-dir")
        .arg(&dirs.cache)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log.map_or_else(Stdio::null, Stdio::from));
    let child = hidden(&mut command)
        .spawn()
        .map_err(|err| format!("couldn't start Soloist: {err}"))?;
    let mut child = Owned(child);
    log::info!("soloist: started");

    // Soloist writes the port it chose once its API is listening.
    let started = Instant::now();
    let port = loop {
        if let Some(status) = child.0.try_wait().map_err(|err| err.to_string())? {
            return Ok(match status.code() {
                Some(EXIT_EXPIRED) => Exit::Expired,
                _ => Exit::Crashed(format!(
                    "Soloist stopped while starting ({status}). Check your Soloist API key in \
                     Preferences."
                )),
            });
        }
        if let Some(port) = std::fs::read_to_string(dirs.data.join("ws.port"))
            .ok()
            .and_then(|text| text.trim().parse::<u16>().ok())
            .filter(|port| *port != 0)
        {
            break port;
        }
        if started.elapsed() > Duration::from_secs(30) {
            return Ok(Exit::Crashed("Soloist took too long to start.".into()));
        }
        thread::sleep(Duration::from_millis(200));
    };
    let mut socket = connect(port)?;
    let mut player = PlayerState::default();
    let mut logged_in = false;
    let mut pending: Vec<SoloistCommand> = Vec::new();
    let mut last_state = Instant::now();
    loop {
        // Commands psst sent; held until Soloist has a Spotify session.
        loop {
            match commands.try_recv() {
                Ok(command) => pending.push(command),
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(Exit::Stopped),
            }
        }
        if logged_in {
            for command in pending.drain(..) {
                for body in to_messages(&command) {
                    send(&mut socket, body)?;
                }
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                if let Ok(message) = serde_json::from_str::<Value>(&text) {
                    handle(&message, &mut player, &mut logged_in, notify, &mut socket)?;
                }
            }
            Ok(Message::Close(_)) => {
                return Ok(Exit::Crashed("Soloist closed its connection.".into()))
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => {
                if let Some(status) = child.0.try_wait().ok().flatten() {
                    return Ok(match status.code() {
                        Some(EXIT_EXPIRED) => Exit::Expired,
                        _ => Exit::Crashed(format!("Soloist stopped ({status}).")),
                    });
                }
                log::warn!("soloist: connection lost ({err}), reconnecting");
                socket = connect(port)?;
            }
        }
        // A fresh snapshot now and then keeps the clock honest.
        if logged_in && last_state.elapsed() > Duration::from_secs(15) {
            last_state = Instant::now();
            send(&mut socket, json!({"command": "get_state"}))?;
        }
        if let Some(status) = child.0.try_wait().map_err(|err| err.to_string())? {
            return Ok(match status.code() {
                Some(EXIT_EXPIRED) => Exit::Expired,
                _ => Exit::Crashed(format!("Soloist stopped ({status}).")),
            });
        }
    }
}

fn connect(port: u16) -> Result<Socket, String> {
    let stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|err| format!("couldn't reach Soloist: {err}"))?;
    // Short reads, so commands from psst go out promptly.
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .map_err(|err| err.to_string())?;
    let (socket, _) = tungstenite::client(
        format!("ws://127.0.0.1:{port}"),
        MaybeTlsStream::Plain(stream),
    )
    .map_err(|err| format!("couldn't reach Soloist: {err}"))?;
    Ok(socket)
}

fn send(socket: &mut Socket, mut body: Value) -> Result<(), String> {
    body["type"] = json!("command");
    socket
        .send(Message::Text(body.to_string()))
        .map_err(|err| format!("couldn't talk to Soloist: {err}"))
}

/// psst's commands as Soloist's documented WebSocket commands.
fn to_messages(command: &SoloistCommand) -> Vec<Value> {
    match command {
        SoloistCommand::Play(uri) => vec![json!({"command": "play", "uri": uri})],
        SoloistCommand::PlayList { uris, position } => {
            let mut messages = Vec::new();
            if let Some(first) = uris.get(*position) {
                messages.push(json!({"command": "play", "uri": first}));
                for uri in uris.iter().skip(position + 1) {
                    // Soloist's queue takes songs only.
                    if uri.starts_with("spotify:track:") {
                        messages.push(json!({"command": "add_to_queue", "uri": uri}));
                    }
                }
            }
            messages
        }
        SoloistCommand::Resume => vec![json!({"command": "play"})],
        SoloistCommand::Pause => vec![json!({"command": "pause"})],
        SoloistCommand::Next => vec![json!({"command": "skip_next"})],
        SoloistCommand::Previous => vec![json!({"command": "skip_prev"})],
        SoloistCommand::Seek(at) => {
            vec![json!({"command": "seek", "position_ms": at.as_millis() as u64})]
        }
        SoloistCommand::Volume(volume) => vec![json!({
            "command": "set_volume",
            "volume": (volume.clamp(0.0, 1.0) * 100.0).round() as u64,
        })],
        SoloistCommand::Shuffle(on) => vec![json!({"command": "set_shuffle", "enabled": on})],
        // The order the docs give for each repeat mode.
        SoloistCommand::Repeat("track") => vec![
            json!({"command": "set_repeat_context", "enabled": false}),
            json!({"command": "set_repeat_track", "enabled": true}),
        ],
        SoloistCommand::Repeat(mode) => vec![
            json!({"command": "set_repeat_track", "enabled": false}),
            json!({"command": "set_repeat_context", "enabled": *mode == "context"}),
        ],
        SoloistCommand::AddToQueue(uri) => vec![json!({"command": "add_to_queue", "uri": uri})],
    }
}

#[derive(Default)]
struct PlayerState {
    status: String,
    item_uri: String,
    context_uri: Option<String>,
    /// Position at `anchor_ms` (Unix ms), moving at `speed`.
    position_ms: u64,
    anchor_ms: u64,
    speed: f64,
}

impl PlayerState {
    fn position(&self) -> Duration {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let elapsed = if self.anchor_ms == 0 {
            0
        } else {
            now_ms.saturating_sub(self.anchor_ms)
        };
        Duration::from_millis(self.position_ms + (elapsed as f64 * self.speed) as u64)
    }

    fn set_position(&mut self, position: &Value) {
        self.position_ms = position["position_ms"].as_u64().unwrap_or(0);
        self.anchor_ms = position["timestamp_ms"].as_u64().unwrap_or(0);
        self.speed = position["speed"].as_f64().unwrap_or(0.0).clamp(0.0, 4.0);
    }
}

fn handle(
    message: &Value,
    player: &mut PlayerState,
    logged_in: &mut bool,
    notify: &dyn Fn(SoloistUpdate),
    socket: &mut Socket,
) -> Result<(), String> {
    match message["type"].as_str().unwrap_or_default() {
        "auth_state" => {
            let now = message["logged_in"].as_bool().unwrap_or(false);
            if now != *logged_in || !now {
                *logged_in = now;
                notify(SoloistUpdate::Status(if now {
                    SoloistStatus::Ready
                } else {
                    SoloistStatus::NeedsPairing
                }));
                if now {
                    send(socket, json!({"command": "get_state"}))?;
                }
            }
        }
        "playback_state" => {
            player.context_uri = message["context"]["uri"]
                .as_str()
                .filter(|uri| !uri.is_empty())
                .map(String::from);
            player.set_position(&message["position"]);
            if let Some(track) = track(&message["item"], player.context_uri.clone()) {
                if track.uri != player.item_uri {
                    player.item_uri = track.uri.clone();
                    notify(SoloistUpdate::Track(track));
                }
            }
            player.status = message["status"].as_str().unwrap_or_default().into();
            report(player, notify);
        }
        "track_changed" => {
            if let Some(track) = track(&message["item"], player.context_uri.clone()) {
                player.item_uri = track.uri.clone();
                notify(SoloistUpdate::Track(track));
                report(player, notify);
            }
        }
        "context_changed" => {
            player.context_uri = message["context"]["uri"]
                .as_str()
                .filter(|uri| !uri.is_empty())
                .map(String::from);
        }
        "playback_changed" => {
            player.status = message["status"].as_str().unwrap_or_default().into();
            report(player, notify);
        }
        "position_sync" => {
            player.set_position(&message["position"]);
            report(player, notify);
        }
        "error" => log::warn!("soloist refused a command: {}", message["message"]),
        _ => {}
    }
    Ok(())
}

fn report(player: &PlayerState, notify: &dyn Fn(SoloistUpdate)) {
    match player.status.as_str() {
        "playing" | "buffering" => notify(SoloistUpdate::Playing(player.position())),
        "paused" => notify(SoloistUpdate::Paused(player.position())),
        "idle" if !player.item_uri.is_empty() => notify(SoloistUpdate::Stopped),
        _ => {}
    }
}

/// The documented entity envelope as a track or episode.
fn track(entity: &Value, context_uri: Option<String>) -> Option<SoloistTrack> {
    let uri = entity["uri"].as_str().filter(|uri| !uri.is_empty())?;
    let kind = entity["entity_type"].as_str().unwrap_or_default();
    if kind != "track" && kind != "episode" {
        return None;
    }
    let decorations = &entity["decorations"];
    let name = |e: &Value| {
        e["decorations"]["identity"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let id = |e: &Value| {
        e["uri"]
            .as_str()
            .and_then(|uri| uri.rsplit(':').next())
            .unwrap_or_default()
            .to_string()
    };
    let parent = &decorations["parent"]["entity"];
    let cover = decorations["visual_identity"]["cover"]
        .as_array()
        .and_then(|covers| {
            ["large", "xlarge", "default", "small"].iter().find_map(|size| {
                covers
                    .iter()
                    .find(|c| c["size"] == *size)
                    .and_then(|c| c["url"].as_str())
            })
        })
        .map(String::from);
    Some(SoloistTrack {
        uri: uri.into(),
        name: entity["decorations"]["identity"]["name"]
            .as_str()
            .unwrap_or_default()
            .into(),
        artists: decorations["creators"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| (id(&c["entity"]), name(&c["entity"])))
            .collect(),
        album: parent["uri"].as_str().map(|_| (id(parent), name(parent))),
        cover,
        duration: Duration::from_millis(
            decorations["playback"]["duration_ms"].as_u64().unwrap_or(0),
        ),
        explicit: decorations["playback"]["content_ratings"]
            .as_array()
            .is_some_and(|r| r.iter().any(|r| r == "explicit")),
        is_episode: kind == "episode",
        context_uri,
    })
}

/// Soloist's own copy of the key never leaves this machine; this keeps it
/// out of psst's logs too.
pub fn looks_like_key(key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && key.len() <= 4096 && key.bytes().all(|b| b.is_ascii_graphic())
}

pub type SharedSoloist = Arc<Soloist>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_build_time_from_version() {
        assert_eq!(
            build_time("soloist 1.2.3 (abc) build 1764547200 windows x86_64"),
            Some(1764547200)
        );
        assert_eq!(build_time("something else"), None);
    }

    #[test]
    fn a_list_plays_its_first_song_and_queues_the_rest() {
        let messages = to_messages(&SoloistCommand::PlayList {
            uris: vec![
                "spotify:track:a".into(),
                "spotify:track:b".into(),
                "spotify:episode:c".into(),
                "spotify:track:d".into(),
            ],
            position: 1,
        });
        assert_eq!(messages[0], json!({"command": "play", "uri": "spotify:track:b"}));
        assert_eq!(
            messages[1..],
            [json!({"command": "add_to_queue", "uri": "spotify:track:d"})]
        );
    }

    #[test]
    fn repeat_modes_use_the_documented_order() {
        assert_eq!(
            to_messages(&SoloistCommand::Repeat("track"))[1],
            json!({"command": "set_repeat_track", "enabled": true})
        );
        assert_eq!(
            to_messages(&SoloistCommand::Repeat("off"))[1],
            json!({"command": "set_repeat_context", "enabled": false})
        );
    }

    #[test]
    fn entities_become_tracks() {
        let entity = json!({"uri":"spotify:track:t","entity_type":"track","decorations":{
            "identity":{"name":"Song"},"playback":{"duration_ms":123000,"content_ratings":["explicit"]},
            "parent":{"entity":{"uri":"spotify:album:al","entity_type":"album","decorations":{"identity":{"name":"Album"}}}},
            "creators":[{"entity":{"uri":"spotify:artist:ar","decorations":{"identity":{"name":"Artist"}}}}],
            "visual_identity":{"cover":[{"url":"https://i.scdn.co/s","size":"small"},{"url":"https://i.scdn.co/l","size":"large"}]}}});
        let track = track(&entity, None).unwrap();
        assert_eq!(track.name, "Song");
        assert_eq!(track.artists, vec![("ar".into(), "Artist".into())]);
        assert_eq!(track.album, Some(("al".into(), "Album".into())));
        assert_eq!(track.cover.as_deref(), Some("https://i.scdn.co/l"));
        assert_eq!(track.duration, Duration::from_secs(123));
        assert!(track.explicit);
    }
}
