use std::{env, error::Error, path::PathBuf, process::Stdio, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::BodyExt;
use librespot_core_reference::session::Session;
use librespot_protocol::metadata::Track;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

async fn license(session: &Session, body: &[u8]) -> Result<Vec<u8>> {
    tokio::time::timeout(
        Duration::from_secs(30),
        super::bearer_license(session, "/widevine-license/v1/audio/license", body, None),
    )
    .await?
}

async fn seektable(session: &Session, file: &str) -> Result<Option<Vec<u8>>> {
    let request = http::Request::builder()
        .uri(format!("https://seektables.scdn.co/seektable/{file}.json"))
        .body(bytes::Bytes::new())?;
    let mut response = session.http_client().request_fut(request)?.await?;
    if response.status() == http::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(format!("seektable HTTP {}", response.status()).into());
    }
    let mut bytes = Vec::new();
    while let Some(frame) = response.body_mut().frame().await {
        if let Some(data) = frame?.data_ref() {
            if bytes.len() + data.len() > 1024 * 1024 {
                return Err("seektable exceeds bound".into());
            }
            bytes.extend_from_slice(data);
        }
    }
    let table: serde_json::Value = serde_json::from_slice(&bytes)?;
    let pssh = table["pssh_widevine"].as_str().or(table["pssh"].as_str());
    match pssh {
        Some(value) => {
            let pssh = STANDARD.decode(value)?;
            if pssh.is_empty() || pssh.len() > 65536 {
                return Err("PSSH exceeds bound".into());
            }
            if pssh.len() >= 8 && &pssh[4..8] == b"pssh" {
                Ok(Some(pssh))
            } else {
                // Some seektables provide the PSSH payload without the ISO BMFF box.
                let mut boxed = Vec::with_capacity(32 + pssh.len());
                boxed.extend_from_slice(&((32 + pssh.len()) as u32).to_be_bytes());
                boxed.extend_from_slice(b"pssh\0\0\0\0");
                boxed.extend_from_slice(&[
                    0xed, 0xef, 0x8b, 0xa9, 0x79, 0xd6, 0x4a, 0xce, 0xa3, 0xc8, 0x27, 0xdc, 0xd5,
                    0x1d, 0x21, 0xed,
                ]);
                boxed.extend_from_slice(&(pssh.len() as u32).to_be_bytes());
                boxed.extend_from_slice(&pssh);
                Ok(Some(boxed))
            }
        }
        None => Ok(None),
    }
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.len() > 65536 {
        return Err("CDM input frame exceeds bound".into());
    }
    writer.write_u32_le(bytes.len() as u32).await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let length = reader.read_u32_le().await? as usize;
    if length == 0 || length > 65536 {
        return Err("CDM output frame exceeds bound".into());
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}

fn metadata_files<'a>(
    metadata: &'a serde_json::Value,
    country: &str,
) -> Vec<&'a serde_json::Value> {
    let allowed = |track: &serde_json::Value| {
        track["restriction"].as_array().is_none_or(|restrictions| {
            restrictions.iter().all(|restriction| {
                let contains_country = |countries: &str| {
                    countries
                        .as_bytes()
                        .chunks_exact(2)
                        .any(|code| code == country.as_bytes())
                };
                if let Some(countries) = restriction["countries_allowed"].as_str() {
                    country.len() == 2 && contains_country(countries)
                } else if let Some(countries) = restriction["countries_forbidden"].as_str() {
                    country.len() == 2 && !contains_country(countries)
                } else {
                    true
                }
            })
        })
    };
    std::iter::once(metadata)
        .chain(metadata["alternative"].as_array().into_iter().flatten())
        .filter(|track| allowed(track))
        .flat_map(|track| track["file"].as_array().into_iter().flatten())
        .collect()
}

fn manifest_files<'a>(
    manifest: &'a serde_json::Value,
    uri: &str,
) -> Result<Vec<&'a serde_json::Value>> {
    let media = manifest["media"]
        .as_object()
        .ok_or("playback manifest has no media map")?;
    let item = media
        .get(uri)
        .or_else(|| {
            // A single-track request can be relinked to one regional recording.
            if media.len() == 1 {
                media.values().next()
            } else {
                None
            }
        })
        .ok_or("playback manifest does not identify the requested track")?;
    let files = item["item"]["manifest"]["file_ids_mp4"]
        .as_array()
        .ok_or("playback manifest has no CENC MP4 files")?;
    Ok(files
        .iter()
        .filter(|file| {
            matches!(file["format"].as_str(), Some("10" | "11"))
                || matches!(file["format"].as_u64(), Some(10 | 11))
        })
        .collect())
}

fn hls_pssh(playlist: &str) -> Result<Option<Vec<u8>>> {
    if !playlist.starts_with("#EXTM3U") {
        return Err("invalid HLS playlist".into());
    }
    for line in playlist.lines() {
        if !line.starts_with("#EXT-X-KEY:")
            || !line.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed")
        {
            continue;
        }
        let Some(uri) = line
            .split("URI=\"")
            .nth(1)
            .and_then(|value| value.split('"').next())
        else {
            continue;
        };
        let Some((kind, data)) = uri.split_once(";base64,") else {
            continue;
        };
        if !kind.starts_with("data:") || data.len() > 65536 {
            return Err("invalid HLS Widevine init data".into());
        }
        let bytes = STANDARD.decode(data)?;
        if bytes.is_empty() {
            return Err("empty HLS Widevine init data".into());
        }
        return Ok(Some(bytes));
    }
    Ok(None)
}

async fn playback_pssh(
    session: &Session,
    id: psst_core::item_id::ItemId,
) -> Result<Option<Vec<u8>>> {
    let uri = format!("spotify:track:{}", id.to_base62());
    let endpoint = format!("/track-playback/v1/media/{uri}?manifestFileFormat=file_ids_mp4");
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("application/json"),
    );
    headers.insert("app-platform", http::HeaderValue::from_static("WebPlayer"));
    println!("native Widevine probe: requesting CENC MP4 playback manifest");
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        session
            .spclient()
            .request(&http::Method::GET, &endpoint, Some(headers), None),
    )
    .await??;
    if response.len() > 1024 * 1024 {
        return Err("playback manifest exceeds bound".into());
    }
    let manifest: serde_json::Value = serde_json::from_slice(&response)?;
    let files = manifest_files(&manifest, &uri)?;
    println!(
        "native Widevine probe: playback manifest CENC MP4 candidates={}",
        files.len()
    );
    for file in files {
        let file_id = file["file_id"]
            .as_str()
            .ok_or("manifest file ID is missing")?;
        if file_id.len() != 40 || !file_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("manifest file ID is not hexadecimal".into());
        }
        if let Some(pssh) =
            tokio::time::timeout(Duration::from_secs(20), seektable(session, file_id)).await??
        {
            return Ok(Some(pssh));
        }
        let endpoint = format!("/sneaktables/v2/hls/1/{file_id}/audio.m3u8");
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::ACCEPT,
            http::HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        let playlist = tokio::time::timeout(
            Duration::from_secs(20),
            session
                .spclient()
                .request(&http::Method::GET, &endpoint, Some(headers), None),
        )
        .await??;
        if playlist.len() > 1024 * 1024 {
            return Err("HLS playlist exceeds bound".into());
        }
        if let Some(pssh) = hls_pssh(std::str::from_utf8(&playlist)?)? {
            println!("native Widevine probe: real track PSSH found through playback manifest and HLS, bytes={}", pssh.len());
            return Ok(Some(pssh));
        }
    }
    Ok(None)
}

async fn modern_pssh(session: &Session, track: &Track) -> Result<Option<Vec<u8>>> {
    let id = psst_core::item_id::ItemId::from_raw(
        track.gid.as_deref().ok_or("track ID is missing")?,
        psst_core::item_id::ItemIdType::Track,
    )
    .ok_or("invalid track ID")?;
    let endpoint = format!("/metadata/4/track/{}", id.to_base16());
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("application/json"),
    );
    headers.insert("app-platform", http::HeaderValue::from_static("WebPlayer"));
    println!("native Widevine probe: requesting version 4 metadata with MP4 format support");
    let response = tokio::time::timeout(
        Duration::from_secs(30),
        session
            .spclient()
            .request(&http::Method::GET, &endpoint, Some(headers), None),
    )
    .await??;
    if response.len() > 1024 * 1024 {
        return Err("modern metadata exceeds bound".into());
    }
    let metadata: serde_json::Value = serde_json::from_slice(&response)?;
    let fields: Vec<_> = metadata
        .as_object()
        .into_iter()
        .flat_map(|object| object.keys())
        .collect();
    println!("native Widevine probe: version 4 metadata fields={fields:?}");
    let files = metadata_files(&metadata, &session.country());
    if files.is_empty() {
        return playback_pssh(session, id).await;
    }
    let formats: Vec<_> = files
        .iter()
        .filter_map(|file| file["format"].as_str())
        .collect();
    println!("native Widevine probe: version 4 metadata formats={formats:?}");
    for file in files {
        let format = file["format"].as_str().unwrap_or_default();
        if !format.starts_with("MP4_") && !format.starts_with("AAC_") {
            continue;
        }
        let id = file["file_id"]
            .as_str()
            .ok_or("modern metadata file ID is missing")?;
        if id.len() != 40 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("modern metadata file ID is not hexadecimal".into());
        }
        if let Some(pssh) =
            tokio::time::timeout(Duration::from_secs(20), seektable(session, id)).await??
        {
            println!("native Widevine probe: real track PSSH found through version 4 metadata, format={format}, bytes={}", pssh.len());
            return Ok(Some(pssh));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{hls_pssh, manifest_files, metadata_files};
    use serde_json::json;

    #[test]
    fn alternative_files_follow_region_restrictions() {
        let metadata = json!({"alternative": [
            {"restriction": [{"countries_allowed": "USCA"}], "file": [{"file_id": "allowed"}]},
            {"restriction": [{"countries_forbidden": "USCA"}], "file": [{"file_id": "forbidden"}]}
        ]});
        let us = metadata_files(&metadata, "US");
        assert_eq!(us.len(), 1);
        assert_eq!(us[0]["file_id"], "allowed");
        let gb = metadata_files(&metadata, "GB");
        assert_eq!(gb.len(), 1);
        assert_eq!(gb[0]["file_id"], "forbidden");
        assert!(metadata_files(&metadata, "").is_empty());
    }

    #[test]
    fn unrestricted_root_files_and_empty_responses_are_supported() {
        let metadata = json!({"file": [{"file_id": "root"}]});
        assert_eq!(metadata_files(&metadata, "US")[0]["file_id"], "root");
        assert!(metadata_files(&json!({}), "US").is_empty());
    }

    #[test]
    fn playback_manifest_uses_only_cenc_files_and_allows_single_relink() {
        let manifest = json!({"media":{"spotify:track:regional":{"item":{"manifest":{
            "file_ids_mp4":[{"format":"10", "file_id":"cenc"}, {"format":"14", "file_id":"wrong"}],
            "file_ids_mp4_cbcs":[{"format":"14", "file_id":"cbcs"}]
        }}}}});
        let files = manifest_files(&manifest, "spotify:track:requested").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["file_id"], "cenc");
        let ambiguous = json!({"media":{"a":{},"b":{}}});
        assert!(manifest_files(&ambiguous, "spotify:track:requested").is_err());
    }

    #[test]
    fn hls_init_data_requires_widevine_key_format() {
        let playlist = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"data:text/plain;base64,AQID\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"\n";
        assert_eq!(hls_pssh(playlist).unwrap(), Some(vec![1, 2, 3]));
        assert!(hls_pssh(
            "#EXTM3U\n#EXT-X-KEY:URI=\"skd://asset\",KEYFORMAT=\"com.apple.streamingkeydelivery\""
        )
        .unwrap()
        .is_none());
        assert!(hls_pssh("not a playlist").is_err());
    }
}

pub async fn run(session: &Session, track: &Track) -> Result<()> {
    let module = env::var_os("PSST_WIDEVINE_CDM").ok_or("PSST_WIDEVINE_CDM is not set")?;
    let module = PathBuf::from(module);
    if !module.is_absolute() || !module.is_file() {
        return Err("CDM path must name an installed absolute DLL path".into());
    }
    let formats: Vec<_> = track
        .file
        .iter()
        .filter_map(|file| file.format.map(|f| f.value()))
        .collect();
    println!("native Widevine probe: available metadata format codes={formats:?}");
    let mut pssh = None;
    // Spotify's MP4 formats occupy wire values absent from the public metadata enum.
    for format in [12, 11, 10, 13, 14, 15, 8, 9] {
        for file in &track.file {
            if file.format.map(|value| value.value()) != Some(format) {
                continue;
            }
            let id = file.file_id.as_deref().ok_or("audio file ID is missing")?;
            if id.len() != 20 {
                continue;
            }
            let id = psst_core::item_id::FileId::from_raw(id).ok_or("invalid audio file ID")?;
            if let Some(data) =
                tokio::time::timeout(Duration::from_secs(20), seektable(session, &id.to_base16()))
                    .await??
            {
                println!(
                    "native Widevine probe: real track PSSH found, format={format}, bytes={}",
                    data.len()
                );
                pssh = Some(data);
                break;
            }
        }
        if pssh.is_some() {
            break;
        }
    }
    let pssh = match pssh {
        Some(pssh) => pssh,
        None => modern_pssh(session, track)
            .await?
            .ok_or("track metadata contains no usable Widevine PSSH")?,
    };
    let certificate = license(session, &[8, 4]).await?;
    let helper = env::current_exe()?
        .parent()
        .ok_or("probe directory is missing")?
        .join("psst-widevine-probe.exe");
    let mut command = tokio::process::Command::new(helper);
    command
        .arg(module)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000);
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().ok_or("helper stdin is missing")?;
    let mut output = child.stdout.take().ok_or("helper stdout is missing")?;
    let exchange = async {
        write_frame(&mut input, &certificate).await?;
        write_frame(&mut input, &pssh).await?;
        let challenge = read_frame(&mut output).await?;
        println!(
            "native Widevine probe: requesting real track license, challenge bytes={}",
            challenge.len()
        );
        let response = license(session, &challenge).await?;
        write_frame(&mut input, &response).await?;
        if read_frame(&mut output).await? != [1] {
            return Err::<(), Box<dyn Error>>("CDM did not confirm a usable license".into());
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(55), exchange).await??;
    drop(input);
    let exit = tokio::time::timeout(Duration::from_secs(5), child.wait()).await??;
    if !exit.success() {
        return Err("native CDM host exited unsuccessfully".into());
    }
    println!("native Widevine probe: real track license installed in CDM; audio decryption and playback untested");
    Ok(())
}
