//! Spotify's own UI fonts (SpotifyMixUI, SpotifyMixUITitle) for the Spotify
//! theme.
//!
//! The fonts are not redistributable, so they are never shipped with psst.
//! Instead they are read at runtime from the user's own Spotify desktop
//! install (the `xpui.spa` UI bundle, a zip), or downloaded from Spotify's
//! public CDN, decoded from WOFF2 and kept in psst's cache directory.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    thread,
};

use druid::{piet::Text, ExtEventSink, FontFamily, Selector, Target};

use crate::{data::Config, webapi::WebApi};

/// Decoded (TTF/OTF) font files, sent from the loader thread to the UI.
pub struct FontFiles {
    pub regular: Vec<u8>,
    pub bold: Vec<u8>,
    pub title: Option<Vec<u8>>,
}

pub const FONTS_READY: Selector<Arc<FontFiles>> = Selector::new("app.spotify-fonts-ready");

/// Font families registered with the text backend.
pub struct LoadedFonts {
    /// SpotifyMixUI, Regular and Bold.
    pub body: FontFamily,
    /// SpotifyMixUITitle Bold, or `body` if the title font is missing.
    pub title: FontFamily,
}

static LOADED: OnceLock<Option<LoadedFonts>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

/// The Spotify fonts, once they are loaded into the text backend.
pub fn loaded() -> Option<&'static LoadedFonts> {
    LOADED.get().and_then(Option::as_ref)
}

struct FontSource {
    /// File name inside `xpui.spa` and in the cache, without extension.
    name: &'static str,
    /// Fallback URL on Spotify's CDN. The hash in the name changes when
    /// Spotify updates the font, so this can go stale.
    cdn_url: &'static str,
}

const REGULAR: FontSource = FontSource {
    name: "SpotifyMixUI-Regular",
    cdn_url:
        "https://encore.scdn.co/fonts/SpotifyMixUI-Regular-76c92fb1a35c462f73429fa8865163eb.woff2",
};
const BOLD: FontSource = FontSource {
    name: "SpotifyMixUI-Bold",
    cdn_url:
        "https://encore.scdn.co/fonts/SpotifyMixUI-Bold-09c45a3a0ce9d2971e62cb26e97760fb.woff2",
};
const TITLE: FontSource = FontSource {
    name: "SpotifyMixUITitle-Bold",
    cdn_url:
        "https://encore.scdn.co/fonts/SpotifyMixUITitle-Bold-2c79abf9c6697da8b2bf5af3f11e6913.woff2",
};

const MAX_FONT_SIZE: u64 = 8 * 1024 * 1024;

/// Start fetching the fonts on a background thread, once per process. When
/// they are ready, `FONTS_READY` is sent to every window.
pub fn ensure_loading(sink: ExtEventSink) {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    if !cfg!(any(target_os = "windows", target_os = "macos")) {
        log::info!(
            "Spotify fonts: not used, this platform's text backend (piet-cairo) \
             cannot load fonts at runtime; keeping the system font"
        );
        return;
    }
    thread::spawn(move || match fetch() {
        Ok((files, source)) => {
            log::info!("Spotify fonts: loaded SpotifyMixUI from {source}");
            let _ = sink.submit_command(FONTS_READY, Arc::new(files), Target::Global);
        }
        Err(reason) => {
            log::info!("Spotify fonts: not used ({reason}); keeping the system font");
        }
    });
}

/// Register the decoded fonts with the text backend. Runs on the UI thread,
/// only the first call does anything. Returns true if fonts are available.
pub fn install(text: &mut impl Text, files: &FontFiles) -> bool {
    LOADED
        .get_or_init(|| {
            let body = match (text.load_font(&files.regular), text.load_font(&files.bold)) {
                (Ok(body), Ok(_)) => body,
                (Err(err), _) | (_, Err(err)) => {
                    log::warn!("Spotify fonts: the text backend rejected SpotifyMixUI: {err}");
                    return None;
                }
            };
            let title = match files.title.as_deref().map(|data| text.load_font(data)) {
                Some(Ok(title)) => title,
                Some(Err(err)) => {
                    log::warn!("Spotify fonts: the text backend rejected SpotifyMixUITitle: {err}");
                    body.clone()
                }
                None => body.clone(),
            };
            Some(LoadedFonts { body, title })
        })
        .is_some()
}

fn fetch() -> Result<(FontFiles, String), String> {
    let cache_dir = Config::cache_dir().map(|dir| dir.join("spotify-fonts"));
    if let Some(files) = cache_dir.as_deref().and_then(read_cache) {
        let dir = cache_dir.unwrap_or_default();
        return Ok((files, format!("the cache at {}", dir.display())));
    }

    let mut problems = Vec::new();
    let mut result = None;
    match local_woff2() {
        Ok((woff2, path)) => match decode(woff2) {
            Ok(files) => {
                result = Some((files, format!("the Spotify install at {}", path.display())));
            }
            Err(err) => problems.push(format!("{}: {err}", path.display())),
        },
        Err(err) => problems.push(err),
    }
    if result.is_none() {
        match cdn_woff2().and_then(decode) {
            Ok(files) => result = Some((files, "Spotify's CDN (encore.scdn.co)".to_string())),
            Err(err) => problems.push(format!("CDN: {err}")),
        }
    }
    let (files, source) = result.ok_or_else(|| problems.join("; "))?;

    if let Some(dir) = &cache_dir {
        if let Err(err) = write_cache(dir, &files) {
            log::warn!("Spotify fonts: could not cache in {}: {err}", dir.display());
        }
    }
    Ok((files, source))
}

/// WOFF2 bytes of the three fonts.
struct Woff2Files {
    regular: Vec<u8>,
    bold: Vec<u8>,
    title: Option<Vec<u8>>,
}

fn decode(woff2: Woff2Files) -> Result<FontFiles, String> {
    let decode_one = |name: &str, data: &[u8]| {
        wuff::decompress_woff2(data).map_err(|err| format!("decoding {name}: {err:?}"))
    };
    Ok(FontFiles {
        regular: decode_one(REGULAR.name, &woff2.regular)?,
        bold: decode_one(BOLD.name, &woff2.bold)?,
        title: match woff2.title {
            Some(data) => Some(decode_one(TITLE.name, &data)?),
            None => None,
        },
    })
}

fn cache_path(dir: &Path, font: &FontSource) -> PathBuf {
    dir.join(font.name).with_extension("ttf")
}

fn read_cache(dir: &Path) -> Option<FontFiles> {
    Some(FontFiles {
        regular: fs::read(cache_path(dir, &REGULAR)).ok()?,
        bold: fs::read(cache_path(dir, &BOLD)).ok()?,
        title: fs::read(cache_path(dir, &TITLE)).ok(),
    })
}

fn write_cache(dir: &Path, files: &FontFiles) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(cache_path(dir, &REGULAR), &files.regular)?;
    fs::write(cache_path(dir, &BOLD), &files.bold)?;
    if let Some(title) = &files.title {
        fs::write(cache_path(dir, &TITLE), title)?;
    }
    Ok(())
}

/// Where the Spotify desktop app keeps its UI bundle.
fn xpui_candidates() -> Vec<PathBuf> {
    let env_dir = |var: &str| std::env::var_os(var).map(PathBuf::from);
    let mut paths = Vec::new();
    if cfg!(target_os = "windows") {
        for var in ["APPDATA", "LOCALAPPDATA"] {
            if let Some(dir) = env_dir(var) {
                paths.push(dir.join("Spotify").join("Apps").join("xpui.spa"));
            }
        }
    } else if cfg!(target_os = "macos") {
        let bundle = "Spotify.app/Contents/Resources/Apps/xpui.spa";
        paths.push(Path::new("/Applications").join(bundle));
        if let Some(home) = env_dir("HOME") {
            paths.push(home.join("Applications").join(bundle));
        }
    } else {
        paths.extend(
            [
                "/usr/share/spotify/Apps/xpui.spa",
                "/opt/spotify/Apps/xpui.spa",
                "/var/lib/flatpak/app/com.spotify.Client/current/active/files/extra/share/spotify/Apps/xpui.spa",
                "/snap/spotify/current/usr/share/spotify/Apps/xpui.spa",
            ]
            .map(PathBuf::from),
        );
        if let Some(home) = env_dir("HOME") {
            paths.push(home.join(
                ".local/share/flatpak/app/com.spotify.Client/current/active/files/extra/share/spotify/Apps/xpui.spa",
            ));
        }
    }
    paths
}

fn local_woff2() -> Result<(Woff2Files, PathBuf), String> {
    let mut problems = Vec::new();
    for path in xpui_candidates().into_iter().filter(|path| path.is_file()) {
        match read_xpui(&path) {
            Ok(files) => return Ok((files, path)),
            Err(err) => problems.push(format!("{}: {err}", path.display())),
        }
    }
    if problems.is_empty() {
        Err("no Spotify desktop install found".to_string())
    } else {
        Err(problems.join("; "))
    }
}

fn read_xpui(path: &Path) -> Result<Woff2Files, String> {
    let file = fs::File::open(path).map_err(|err| err.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|err| err.to_string())?;
    let mut read = |font: &FontSource| -> Result<Vec<u8>, String> {
        let name = format!("fonts/{}.woff2", font.name);
        let entry = archive
            .by_name(&name)
            .map_err(|err| format!("{name}: {err}"))?;
        let mut data = Vec::new();
        entry
            .take(MAX_FONT_SIZE)
            .read_to_end(&mut data)
            .map_err(|err| format!("{name}: {err}"))?;
        Ok(data)
    };
    Ok(Woff2Files {
        regular: read(&REGULAR)?,
        bold: read(&BOLD)?,
        title: read(&TITLE).ok(),
    })
}

fn cdn_woff2() -> Result<Woff2Files, String> {
    let api = WebApi::global();
    let get = |font: &FontSource| {
        api.get_bytes(font.cdn_url, MAX_FONT_SIZE)
            .map_err(|err| format!("{}: {err}", font.cdn_url))
    };
    Ok(Woff2Files {
        regular: get(&REGULAR)?,
        bold: get(&BOLD)?,
        title: get(&TITLE).ok(),
    })
}
