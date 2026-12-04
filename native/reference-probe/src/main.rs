//! Compare the pinned reference authentication stack without modifying saved credentials.
use std::{
    env,
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    time::Duration,
};

use librespot_core_reference as reference;
use librespot_protocol::metadata::Track;
use protobuf::Enum;
use psst_core::{
    audio::playplay::{request_body, Decoder, RemoteAudioDecrypt, RemoteAudioKey},
    cdn::Cdn,
    connection::Credentials,
    item_id::{ItemId, ItemIdType},
    metadata::{Fetch, ToMediaPath},
    session::{SessionConfig, SessionService},
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    credentials: Credentials,
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().collect();
    let v2_compat = args.get(3).and_then(|arg| arg.to_str()) == Some("--v2-compat");
    if args.len() != 3 && !(args.len() == 4 && v2_compat) {
        return Err("expected CONFIG_PATH TRACK_BASE62_ID [--v2-compat]".into());
    }
    let config: Config = serde_json::from_reader(File::open(&args[1])?)?;
    let id = args[2]
        .to_str()
        .and_then(|id| ItemId::from_base62(id, ItemIdType::Track))
        .ok_or("invalid track ID")?;
    let credentials = reference::authentication::Credentials {
        username: config.credentials.username.clone(),
        auth_data: config.credentials.auth_data.clone(),
        auth_type: librespot_protocol_reference::authentication::AuthenticationType::from_i32(
            config.credentials.auth_type as i32,
        )
        .ok_or("unsupported stored credential type")?,
    };
    let native = SessionService::with_config(SessionConfig {
        login_creds: config.credentials,
        proxy_url: None,
    });
    let mut track = Track::fetch(&native, id)?;
    if let Some(country) = native.connected()?.get_country_code() {
        if track.is_restricted_in_region(&country) {
            let alternative = track
                .find_allowed_alternative(&country)
                .ok_or("no playable alternative")?;
            track = Track::fetch(&native, alternative)?;
        }
    }
    let path = track.to_media_path(320).ok_or("no audio file")?;
    let helper_path = Decoder::installed_path().ok_or("decoder helper is missing")?;
    let mut decoder = Decoder::start(&helper_path)?;
    let (mut version, mut token) = decoder.configuration()?;
    if v2_compat {
        // Public v2 challenge from the independently documented desktop protocol.
        // This probes protocol compatibility only; the v5 helper cannot consume a v2 license.
        version = 2;
        token = [
            0x01, 0xe1, 0x32, 0xca, 0xe5, 0x27, 0xbd, 0x21, 0x62, 0x0e, 0x82, 0x2f, 0x58, 0x51,
            0x49, 0x32,
        ];
    }
    // Leave the reference's client identity, token acquisition and HTTP implementation intact.
    let reference_config = reference::config::SessionConfig::default();
    let session = reference::session::Session::new(reference_config, None);
    println!("reference probe: connecting using original backend authentication");
    tokio::time::timeout(Duration::from_secs(30), session.connect(credentials, false)).await??;
    println!("reference probe: authenticated; requesting file license version {version}");
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let body = request_body(version, &token, seconds);
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/x-protobuf"),
    );
    let endpoint = format!("/playplay/v1/key/{}", path.file_id.to_base16());
    let spclient = session.spclient();
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        spclient.request(&http::Method::POST, &endpoint, Some(headers), Some(&body)),
    )
    .await?;
    println!(
        "reference probe: account_tier={}, catalogue={}",
        session
            .get_user_attribute("type")
            .as_deref()
            .unwrap_or("not received"),
        session
            .get_user_attribute("catalogue")
            .as_deref()
            .unwrap_or("not received"),
    );
    let license = response?;
    if v2_compat {
        if license.len() < 18 || license[..2] != [10, 16] {
            return Err("v2 endpoint returned an unexpected license shape".into());
        }
        println!("reference probe: v2 license returned; decryption not tested in this mode");
        session.shutdown();
        native.shutdown();
        return Ok(());
    }
    decoder.set_license(&license)?;
    println!("reference probe: license accepted by decoder");
    let cdn = Cdn::new(native.clone(), None)?;
    let url = cdn.resolve_audio_file_url(path.file_id)?;
    let (_, mut data) = cdn.fetch_file_range(&url.url, 0, 4096)?;
    let mut encrypted = Vec::new();
    data.by_ref().take(4096).read_to_end(&mut encrypted)?;
    let mut decrypted =
        RemoteAudioDecrypt::new(RemoteAudioKey::PlayPlay(decoder), Cursor::new(encrypted));
    decrypted.seek(SeekFrom::Start(167))?;
    let mut magic = [0; 4];
    decrypted.read_exact(&mut magic)?;
    if &magic != b"OggS" {
        return Err("reference license did not decrypt an Ogg header".into());
    }
    println!("reference probe: audio header decrypted successfully; no audio device opened");
    session.shutdown();
    native.shutdown();
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("reference probe failed: {err}");
        std::process::exit(1);
    }
}
