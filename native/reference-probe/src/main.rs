//! Compare license authorization using the pinned reference authentication stack.
use std::{
    env,
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::Path,
    time::Duration,
};

use http_body_util::BodyExt;
use librespot_core_reference as reference;
use librespot_protocol::metadata::Track;
use protobuf::Enum;
use psst_core::{
    audio::playplay::{request_body, Decoder, RemoteAudioDecrypt, RemoteAudioKey},
    cdn::Cdn,
    connection::Credentials,
    item_id::{ItemId, ItemIdType},
    metadata::{Fetch, ToMediaPath},
    oauth::{refresh_webapi_token, WebApiToken},
    session::{SessionConfig, SessionService},
};
use serde::Deserialize;

mod widevine;

#[derive(Clone, Deserialize)]
struct Config {
    credentials: Credentials,
    webapi_client_id: Option<String>,
    webapi_token: Option<WebApiToken>,
}

fn webapi_token(config: &Config, path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let saved = config
        .webapi_token
        .as_ref()
        .ok_or("no saved Web API token")?;
    if !saved.is_expired() {
        return Ok(saved.access_token.clone());
    }
    let refresh = saved
        .refresh_token
        .as_deref()
        .ok_or("no saved refresh token")?;
    let client_id = config
        .webapi_client_id
        .as_deref()
        .ok_or("no Web API client ID")?;
    let refreshed =
        refresh_webapi_token(client_id, refresh).map_err(|_| "saved OAuth token refresh failed")?;
    // Preserve other configuration fields and any concurrent credential update.
    let mut latest: serde_json::Value = serde_json::from_reader(File::open(path)?)?;
    if latest["webapi_token"]["refresh_token"].as_str() != Some(refresh) {
        return Err("saved credentials changed during refresh".into());
    }
    latest["webapi_token"] = serde_json::to_value(&refreshed)?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(path.parent().ok_or("no config directory")?)?;
    serde_json::to_writer_pretty(&mut temporary, &latest)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    println!("reference probe: saved OAuth token refreshed");
    Ok(refreshed.access_token)
}

async fn verify_account(
    session: &reference::session::Session,
    token: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let request = http::Request::builder()
        .uri("https://api.spotify.com/v1/me")
        .header(http::header::AUTHORIZATION, format!("Bearer {token}"))
        .body(bytes::Bytes::new())?;
    let mut response = session.http_client().request_fut(request)?.await?;
    if !response.status().is_success() {
        return Err(format!(
            "OAuth account verification returned HTTP {}",
            response.status()
        )
        .into());
    }
    let mut body = Vec::new();
    while let Some(frame) = response.body_mut().frame().await {
        if let Some(data) = frame?.data_ref() {
            if body.len() + data.len() > 65536 {
                return Err("OAuth profile exceeds bound".into());
            }
            body.extend_from_slice(data);
        }
    }
    let profile: serde_json::Value = serde_json::from_slice(&body)?;
    if profile["id"].as_str() != Some(session.username().as_str()) {
        return Err("OAuth token belongs to a different account".into());
    }
    println!("reference probe: OAuth token verified for the same account");
    Ok(())
}

async fn bearer_license(
    session: &reference::session::Session,
    endpoint: &str,
    body: &[u8],
    override_token: Option<&str>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let authorization = if let Some(token) = override_token {
        verify_account(session, token).await?;
        format!("Bearer {token}")
    } else {
        let token = session.login5().auth_token().await?;
        format!("{} {}", token.token_type, token.access_token)
    };
    let base = session.spclient().base_url().await?;
    let request = http::Request::builder()
        .method(http::Method::POST)
        .uri(format!("{base}{endpoint}"))
        .header(http::header::AUTHORIZATION, authorization)
        .header(http::header::CONTENT_TYPE, "application/x-protobuf")
        .header(http::header::CONTENT_LENGTH, body.len())
        .header(http::header::ACCEPT, "*/*")
        .body(bytes::Bytes::copy_from_slice(body))?;
    let mut response = session.http_client().request_fut(request)?.await?;
    let status = response.status();
    let auth_error = response
        .headers()
        .get(http::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            if value.contains("insufficient_scope") {
                "insufficient_scope"
            } else if value.contains("invalid_token") {
                "invalid_token"
            } else {
                "not specified"
            }
        })
        .unwrap_or("not specified");
    println!("reference probe: bearer-only response HTTP {status}, auth_error={auth_error}");
    let mut license = Vec::new();
    while let Some(frame) = response.body_mut().frame().await {
        let frame = frame?;
        if let Some(data) = frame.data_ref() {
            if license.len() + data.len() > 65536 {
                return Err("license response exceeds bound".into());
            }
            license.extend(data);
        }
    }
    if !status.is_success() {
        let reason = match std::str::from_utf8(&license).map(str::trim) {
            Ok("Insufficient scopes" | "Insufficient scope" | "insufficient_scope") => {
                "insufficient_scope"
            }
            Ok("Invalid access token" | "invalid_token") => "invalid_token",
            Ok("RBAC: access denied") => "access_policy_denied",
            Ok("{}") => "empty_json_object",
            _ => "unrecognized",
        };
        return Err(format!(
            "bearer-only license request rejected: HTTP {status}, reason={reason}, response bytes={}",
            license.len()
        )
        .into());
    }
    Ok(license)
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args_os().collect();
    if args.len() < 3
        || args.len() > 9
        || args.iter().skip(3).any(|arg| {
            !matches!(
                arg.to_str(),
                Some(
                    "--v2-compat"
                        | "--bearer-only"
                        | "--webapi-token"
                        | "--widevine-certificate"
                        | "--widevine-license"
                        | "--audible"
                )
            )
        })
    {
        return Err(
            "expected CONFIG_PATH TRACK_BASE62_ID [--v2-compat] [--bearer-only] [--webapi-token] [--widevine-certificate] [--widevine-license]"
                .into(),
        );
    }
    let v2_compat = args
        .iter()
        .skip(3)
        .any(|arg| arg.to_str() == Some("--v2-compat"));
    let use_webapi = args
        .iter()
        .skip(3)
        .any(|arg| arg.to_str() == Some("--webapi-token"));
    let widevine_certificate = args
        .iter()
        .skip(3)
        .any(|arg| arg.to_str() == Some("--widevine-certificate"));
    let widevine_license = args
        .iter()
        .skip(3)
        .any(|arg| arg.to_str() == Some("--widevine-license"));
    let audible = args
        .iter()
        .skip(3)
        .any(|arg| arg.to_str() == Some("--audible"));
    if audible && !widevine_license {
        return Err("--audible requires --widevine-license".into());
    }
    if widevine_license && (widevine_certificate || v2_compat || use_webapi) {
        return Err(
            "native Widevine license mode uses login5 and cannot combine other protocol modes"
                .into(),
        );
    }
    if widevine_certificate && v2_compat {
        return Err("Widevine certificate and PlayPlay v2 modes cannot be combined".into());
    }
    let bearer_only = use_webapi
        || args
            .iter()
            .skip(3)
            .any(|arg| arg.to_str() == Some("--bearer-only"));
    let config: Config = serde_json::from_reader(File::open(&args[1])?)?;
    let oauth_token = if use_webapi {
        let saved_config = config.clone();
        let config_path = args[1].clone();
        Some(
            tokio::task::spawn_blocking(move || {
                webapi_token(&saved_config, Path::new(&config_path)).map_err(|err| err.to_string())
            })
            .await??,
        )
    } else {
        None
    };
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
    if widevine_certificate {
        let session = reference::session::Session::new(Default::default(), None);
        tokio::time::timeout(Duration::from_secs(30), session.connect(credentials, false))
            .await??;
        let endpoint = "/widevine-license/v1/audio/license";
        // Widevine's service-certificate request contains no device keys or media license.
        let request = [8, 4];
        println!(
            "reference probe: requesting Widevine service certificate; no decryption attempted"
        );
        let response = if bearer_only {
            tokio::time::timeout(
                Duration::from_secs(30),
                bearer_license(&session, endpoint, &request, oauth_token.as_deref()),
            )
            .await??
        } else {
            tokio::time::timeout(
                Duration::from_secs(30),
                session
                    .spclient()
                    .request(&http::Method::POST, endpoint, None, Some(&request)),
            )
            .await??
            .to_vec()
        };
        session.shutdown();
        if response.len() <= 128 || response.len() > 65536 || response[..2] != [8, 5] {
            return Err(format!(
                "unexpected service-certificate response, bytes={}",
                response.len()
            )
            .into());
        }
        println!(
            "reference probe: Widevine service certificate received, bytes={}; playback untested",
            response.len()
        );
        return Ok(());
    }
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
    if widevine_license {
        let session = reference::session::Session::new(Default::default(), None);
        tokio::time::timeout(Duration::from_secs(30), session.connect(credentials, false))
            .await??;
        let result = widevine::run(&session, &track, audible).await;
        session.shutdown();
        native.shutdown();
        return result;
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
    println!("reference probe: requesting ordinary AP audio key using original backend");
    match session
        .audio_key()
        .request(
            reference::SpotifyId {
                id: path.item_id.id,
            },
            reference::FileId(path.file_id.0),
        )
        .await
    {
        Ok(key) => {
            let cdn = Cdn::new(native.clone(), None)?;
            let url = cdn.resolve_audio_file_url(path.file_id)?;
            let (_, mut data) = cdn.fetch_file_range(&url.url, 0, 4096)?;
            let mut encrypted = Vec::new();
            data.by_ref().take(4096).read_to_end(&mut encrypted)?;
            let mut decrypted = RemoteAudioDecrypt::new(
                RemoteAudioKey::Aes(psst_core::audio::decrypt::AudioKey(key.0)),
                Cursor::new(encrypted),
            );
            decrypted.seek(SeekFrom::Start(167))?;
            let mut magic = [0; 4];
            decrypted.read_exact(&mut magic)?;
            if &magic != b"OggS" {
                return Err("original AP key did not decrypt an Ogg header".into());
            }
            println!(
                "reference probe: original AP key decrypted audio header; no audio device opened"
            );
            session.shutdown();
            native.shutdown();
            return Ok(());
        }
        Err(err) => {
            println!("reference probe: original backend ordinary AP audio key failed: {err}")
        }
    }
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
    println!("reference probe: license endpoint {endpoint}");
    let spclient = session.spclient();
    let response: Result<Vec<u8>, Box<dyn std::error::Error>> = if bearer_only {
        tokio::time::timeout(
            Duration::from_secs(30),
            bearer_license(&session, &endpoint, &body, oauth_token.as_deref()),
        )
        .await?
    } else {
        tokio::time::timeout(
            Duration::from_secs(30),
            spclient.request(&http::Method::POST, &endpoint, Some(headers), Some(&body)),
        )
        .await?
        .map(|bytes| bytes.to_vec())
        .map_err(|err| Box::new(err) as Box<dyn std::error::Error>)
    };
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
