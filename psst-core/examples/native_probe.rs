//! Read existing credentials locally and decode a few packets without audio output.
use psst_core::{
    audio::normalize::NormalizationLevel,
    cache::Cache,
    cdn::Cdn,
    connection::Credentials,
    item_id::{ItemId, ItemIdType},
    player::{item::PlaybackItem, PlaybackConfig},
    session::{SessionConfig, SessionService},
};
use serde::Deserialize;
use std::{env, fs::File, time::Duration};
use symphonia::core::audio::SampleBuffer;

#[derive(Deserialize)]
struct Config {
    credentials: Credentials,
}

struct ProbeLog;

impl log::Log for ProbeLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
            && matches!(
                metadata.target(),
                "psst_core::player::item" | "psst_core::session::audio_key" | "psst_core::cdn"
            )
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!("probe: {}", record.args());
        }
    }

    fn flush(&self) {}
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().collect();
    if args.len() != 3 {
        return Err("expected CONFIG_PATH TRACK_BASE62_ID".into());
    }
    let config: Config = serde_json::from_reader(File::open(&args[1])?)?;
    let track = args[2]
        .to_str()
        .and_then(|id| ItemId::from_base62(id, ItemIdType::Track))
        .ok_or("invalid track ID")?;
    let session = SessionService::with_config(SessionConfig {
        login_creds: config.credentials,
        proxy_url: None,
    });
    let cdn = Cdn::new(session.clone(), None)?;
    let directory = tempfile::tempdir()?;
    let cache = Cache::new(directory.path().to_path_buf())?;
    println!("probe: loading through native psst playback; no audio device opened");
    let item = PlaybackItem {
        item_id: track,
        norm_level: NormalizationLevel::Track,
    };
    let mut loaded = item.load(&session, cdn, cache, &PlaybackConfig::default())?;
    let spec = loaded.source.signal_spec();
    let mut samples = SampleBuffer::<f32>::new(65536, spec);
    for _ in 0..3 {
        loaded
            .source
            .read_packet(&mut samples)
            .ok_or("native audio packet decoding failed")?;
    }
    loaded.source.seek(Duration::from_secs(15))?;
    loaded
        .source
        .read_packet(&mut samples)
        .ok_or("native seek decoding failed")?;
    println!(
        "probe: decoded audio packets before and after seeking, sample_rate={}",
        spec.rate
    );
    Ok(())
}

fn main() {
    static LOGGER: ProbeLog = ProbeLog;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    if let Err(err) = run() {
        eprintln!("probe failed: {err}");
        std::process::exit(1);
    }
}
