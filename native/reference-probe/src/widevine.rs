use std::{env, error::Error, path::PathBuf, process::Stdio, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine};
use http_body_util::BodyExt;
use librespot_core_reference::session::Session;
use librespot_protocol::metadata::Track;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct TrackInit {
    pssh: Vec<u8>,
    file_id: String,
    format: u32,
}

fn service_certificate(envelope: &[u8]) -> Result<Vec<u8>> {
    fn varint(bytes: &[u8], position: &mut usize) -> Result<u64> {
        let mut value = 0;
        for shift in (0..70).step_by(7) {
            let byte = *bytes
                .get(*position)
                .ok_or("truncated certificate envelope")?;
            *position += 1;
            if shift == 63 && byte > 1 {
                return Err("certificate varint overflow".into());
            }
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(value);
            }
        }
        Err("certificate varint overflow".into())
    }
    if envelope.len() > 65536 {
        return Err("certificate envelope exceeds bound".into());
    }
    let (mut position, mut kind, mut certificate) = (0, None, None);
    while position < envelope.len() {
        let tag = varint(envelope, &mut position)?;
        if tag >> 3 == 0 || tag >> 3 > 0x1fffffff {
            return Err("invalid certificate field".into());
        }
        if tag == 8 {
            if kind.replace(varint(envelope, &mut position)?).is_some() {
                return Err("duplicate certificate message type".into());
            }
            continue;
        }
        let length = match tag & 7 {
            0 => {
                varint(envelope, &mut position)?;
                continue;
            }
            1 => 8,
            2 => usize::try_from(varint(envelope, &mut position)?)?,
            5 => 4,
            _ => return Err("unsupported certificate field type".into()),
        };
        let end = position
            .checked_add(length)
            .filter(|end| *end <= envelope.len())
            .ok_or("truncated certificate field")?;
        if tag == 18
            && certificate
                .replace(envelope[position..end].to_vec())
                .is_some()
        {
            return Err("duplicate certificate payload".into());
        }
        position = end;
    }
    if kind != Some(5) {
        return Err("expected Widevine service certificate message".into());
    }
    certificate
        .filter(|bytes| !bytes.is_empty())
        .ok_or_else(|| "service certificate payload is missing".into())
}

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

async fn read_bounded_frame(
    reader: &mut (impl AsyncRead + Unpin),
    bound: usize,
) -> Result<Vec<u8>> {
    let length = reader.read_u32_le().await? as usize;
    if length == 0 || length > bound {
        return Err("CDM output frame exceeds bound".into());
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    read_bounded_frame(reader, 65536).await
}

async fn play_sample(bytes: Vec<u8>, samples: u32, rate: u32, channels: u32) -> Result<()> {
    use psst_core::audio::{
        output::{cpal::CpalOutput, AudioOutput, AudioSink},
        resample::ResamplingQuality,
        source::{AudioSource, ResampledSource},
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct Pcm {
        data: Vec<f32>,
        position: usize,
        channels: usize,
        output_channels: usize,
        rate: u32,
        consumed: Arc<AtomicUsize>,
    }
    impl AudioSource for Pcm {
        fn channel_count(&self) -> usize {
            self.output_channels
        }
        fn sample_rate(&self) -> u32 {
            self.rate
        }
        fn write(&mut self, output: &mut [f32]) -> usize {
            let frames = ((self.data.len() - self.position) / self.channels)
                .min(output.len() / self.output_channels);
            for frame in 0..frames {
                let source = &self.data[self.position..self.position + self.channels];
                for channel in 0..self.output_channels {
                    output[frame * self.output_channels + channel] =
                        if self.output_channels == 1 && self.channels > 1 {
                            (source[0] + source[1]) * 0.5
                        } else {
                            source
                                .get(channel)
                                .copied()
                                .unwrap_or(if self.channels == 1 { source[0] } else { 0.0 })
                        };
                }
                self.position += self.channels;
            }
            self.consumed.store(self.position, Ordering::Relaxed);
            frames * self.output_channels
        }
    }
    if !(8000..=384000).contains(&rate)
        || !(1..=8).contains(&channels)
        || bytes.len() != samples as usize * channels as usize * 4
    {
        return Err("decoded PCM dimensions are invalid".into());
    }
    let data: Vec<_> = bytes
        .chunks_exact(4)
        .map(|value| f32::from_le_bytes(value.try_into().unwrap()))
        .collect();
    if !data.iter().all(|value| value.is_finite()) {
        return Err("decoded PCM contains non-finite samples".into());
    }
    let peak = data
        .iter()
        .fold(0.0f32, |peak, value| peak.max(value.abs()));
    let total = data.len();
    let consumed = Arc::new(AtomicUsize::new(0));
    let output = CpalOutput::open()?;
    let sink = output.sink();
    if sink.channel_count() == 0 || sink.channel_count() > 8 {
        return Err("unsupported output channel count".into());
    }
    let source = Pcm {
        data,
        position: 0,
        channels: channels as usize,
        output_channels: sink.channel_count(),
        rate,
        consumed: consumed.clone(),
    };
    sink.set_volume(0.15);
    sink.play(ResampledSource::new(
        source,
        sink.sample_rate(),
        ResamplingQuality::SincFastest,
    ));
    sink.resume();
    println!(
        "native Widevine probe: playing decoded sample through psst Windows output, peak={peak:.5}"
    );
    tokio::time::sleep(Duration::from_secs_f64(samples as f64 / rate as f64 + 0.5)).await;
    sink.stop();
    sink.close();
    if consumed.load(Ordering::Relaxed) != total {
        return Err("Windows output did not consume the complete sample".into());
    }
    println!("native Widevine probe: Windows output consumed all {total} decoded PCM values");
    Ok(())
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
    let mut files: Vec<_> = files
        .iter()
        .filter(|file| {
            matches!(file["format"].as_str(), Some("10" | "11"))
                || matches!(file["format"].as_u64(), Some(10 | 11))
        })
        .collect();
    files.sort_by_key(|file| {
        if file["format"].as_str() == Some("10") || file["format"].as_u64() == Some(10) {
            0
        } else {
            1
        }
    });
    Ok(files)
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
) -> Result<Option<TrackInit>> {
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
    let mut files = manifest_files(&manifest, &uri)?;
    if let Ok(format) = env::var("PSST_WIDEVINE_FORMAT") {
        if !matches!(format.as_str(), "10" | "11") {
            return Err("unsupported requested Widevine format".into());
        }
        files.retain(|file| {
            file["format"].as_str() == Some(format.as_str())
                || file["format"].as_u64().map(|value| value.to_string()) == Some(format.clone())
        });
    }
    println!(
        "native Widevine probe: playback manifest CENC MP4 candidates={}",
        files.len()
    );
    for file in files {
        let format = file["format"]
            .as_u64()
            .map(|value| value as u32)
            .or_else(|| file["format"].as_str().and_then(|value| value.parse().ok()))
            .ok_or("manifest format is invalid")?;
        let file_id = file["file_id"]
            .as_str()
            .ok_or("manifest file ID is missing")?;
        if file_id.len() != 40 || !file_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("manifest file ID is not hexadecimal".into());
        }
        if let Some(pssh) =
            tokio::time::timeout(Duration::from_secs(20), seektable(session, file_id)).await??
        {
            return Ok(Some(TrackInit {
                pssh,
                file_id: file_id.to_owned(),
                format,
            }));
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
            return Ok(Some(TrackInit {
                pssh,
                file_id: file_id.to_owned(),
                format,
            }));
        }
    }
    Ok(None)
}

async fn modern_pssh(session: &Session, track: &Track) -> Result<Option<TrackInit>> {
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
        let code = match format {
            "MP4_128" => 10,
            "MP4_256" => 11,
            "AAC_24" => 8,
            "AAC_48" => 9,
            _ => continue,
        };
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
            return Ok(Some(TrackInit {
                pssh,
                file_id: id.to_owned(),
                format: code,
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, PartialEq)]
struct HlsPart {
    uri: String,
    range: Option<(u64, u64)>,
}

fn hls_parts(playlist: &m3u8_rs::MediaPlaylist) -> Result<Vec<HlsPart>> {
    let map = playlist
        .segments
        .first()
        .and_then(|segment| segment.map.as_ref())
        .ok_or("HLS media playlist has no initialization map")?;
    let mut parts = vec![HlsPart {
        uri: map.uri.clone(),
        range: map
            .byte_range
            .as_ref()
            .map(|range| (range.offset.unwrap_or(0), range.length)),
    }];
    let mut previous: Option<(String, u64)> = None;
    for segment in playlist.segments.iter().take(8) {
        if segment.discontinuity {
            return Err("HLS sample crosses a discontinuity".into());
        }
        if let Some(next_map) = &segment.map {
            if next_map.uri != map.uri || next_map.byte_range != map.byte_range {
                return Err("HLS sample changes its initialization map".into());
            }
        }
        let range = if let Some(range) = &segment.byte_range {
            let offset = match range.offset {
                Some(offset) => offset,
                None => previous
                    .as_ref()
                    .filter(|(uri, _)| uri == &segment.uri)
                    .map(|(_, end)| *end)
                    .ok_or("implicit HLS byte range has no preceding range for the same URI")?,
            };
            let end = offset
                .checked_add(range.length)
                .ok_or("HLS byte range overflow")?;
            if range.length == 0 {
                return Err("HLS byte range is empty".into());
            }
            previous = Some((segment.uri.clone(), end));
            Some((offset, range.length))
        } else {
            previous = None;
            None
        };
        parts.push(HlsPart {
            uri: segment.uri.clone(),
            range,
        });
    }
    Ok(parts)
}

async fn media_sample(session: &Session, selected: &mut TrackInit) -> Result<Vec<u8>> {
    let endpoint = format!("/sneaktables/v2/hls/1/{}/audio.m3u8", selected.file_id);
    let base = url::Url::parse(&format!("https://spclient.wg.spotify.com{endpoint}"))?;
    println!(
        "native Widevine probe: requesting global HLS mode 1 manifest, format={}",
        selected.format
    );
    let token = session.login5().auth_token().await?;
    let mut request = http::Request::builder()
        .uri(base.as_str())
        .header(
            http::header::AUTHORIZATION,
            format!("{} {}", token.token_type, token.access_token),
        )
        .header(http::header::ACCEPT, "application/vnd.apple.mpegurl")
        .header("app-platform", "WebPlayer")
        .header(http::header::REFERER, "https://open.spotify.com/");
    if env::var("PSST_HLS_CLIENT_TOKEN").as_deref() != Ok("0") {
        request = request.header("client-token", session.spclient().client_token().await?);
    }
    let request = request.body(bytes::Bytes::new())?;
    let fetch = async {
        let mut response = session.http_client().request_fut(request)?.await?;
        println!(
            "native Widevine probe: global HLS manifest HTTP {}",
            response.status()
        );
        if !response.status().is_success() {
            return Err::<Vec<u8>, Box<dyn Error>>(
                format!("global HLS manifest returned HTTP {}", response.status()).into(),
            );
        }
        let mut playlist = Vec::new();
        while let Some(frame) = response.body_mut().frame().await {
            if let Some(data) = frame?.data_ref() {
                if playlist.len() + data.len() > 1024 * 1024 {
                    return Err("HLS playlist exceeds bound".into());
                }
                playlist.extend_from_slice(data);
            }
        }
        Ok(playlist)
    };
    let playlist = tokio::time::timeout(Duration::from_secs(20), fetch).await??;
    selected.pssh = hls_pssh(std::str::from_utf8(&playlist)?)?
        .ok_or("HLS mode 1 has no Widevine initialization data")?;
    let playlist =
        m3u8_rs::parse_media_playlist_res(&playlist).map_err(|_| "invalid HLS media playlist")?;
    let parts = hls_parts(&playlist)?;
    const LIMIT: usize = 16 * 1024 * 1024;
    let mut sample = Vec::new();
    for part in &parts {
        let uri = base.join(&part.uri)?;
        if uri.scheme() != "https" {
            return Err("HLS media URI is not HTTPS".into());
        }
        let mut request = http::Request::builder().uri(uri.as_str());
        if let Some((offset, length)) = part.range {
            let end = offset
                .checked_add(length)
                .and_then(|end| end.checked_sub(1))
                .ok_or("invalid HLS byte range")?;
            request = request.header(http::header::RANGE, format!("bytes={offset}-{end}"));
        }
        if uri.origin() == base.origin() {
            let token = session.login5().auth_token().await?;
            request = request.header(
                http::header::AUTHORIZATION,
                format!("{} {}", token.token_type, token.access_token),
            );
        }
        let mut response = session
            .http_client()
            .request_fut(request.body(bytes::Bytes::new())?)?
            .await?;
        if !response.status().is_success()
            || (part.range.is_some() && response.status() != http::StatusCode::PARTIAL_CONTENT)
        {
            return Err(format!("HLS media part returned HTTP {}", response.status()).into());
        }
        let start = sample.len();
        while let Some(frame) = response.body_mut().frame().await {
            if let Some(data) = frame?.data_ref() {
                if sample.len() + data.len() > LIMIT {
                    return Err("HLS sample exceeds bound".into());
                }
                sample.extend_from_slice(data);
            }
        }
        if sample.len() == start
            || part
                .range
                .is_some_and(|(_, length)| sample.len() - start != length as usize)
        {
            return Err("HLS media part length does not match playlist".into());
        }
    }
    if sample.is_empty() {
        return Err("encrypted MP4 sample is empty".into());
    }
    println!(
        "native Widevine probe: fetched HLS mode 1 sample, format={}, parts={}, bytes={}",
        selected.format,
        parts.len(),
        sample.len()
    );
    Ok(sample)
}

#[cfg(test)]
mod tests {
    use super::{
        hls_parts, hls_pssh, manifest_files, metadata_files, service_certificate, HlsPart,
    };
    use serde_json::json;

    #[test]
    fn hls_sample_includes_init_and_resolves_implicit_byte_ranges() {
        let text = b"#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"512@0\"\n#EXTINF:5,\n#EXT-X-BYTERANGE:100@512\nmedia.mp4\n#EXTINF:5,\n#EXT-X-BYTERANGE:100\nmedia.mp4\n#EXT-X-ENDLIST\n";
        let playlist = m3u8_rs::parse_media_playlist_res(text).unwrap();
        assert_eq!(
            hls_parts(&playlist).unwrap(),
            vec![
                HlsPart {
                    uri: "init.mp4".into(),
                    range: Some((0, 512))
                },
                HlsPart {
                    uri: "media.mp4".into(),
                    range: Some((512, 100))
                },
                HlsPart {
                    uri: "media.mp4".into(),
                    range: Some((612, 100))
                },
            ]
        );
        let changed = String::from_utf8(text.to_vec()).unwrap().replace(
            "#EXT-X-BYTERANGE:100\nmedia.mp4",
            "#EXT-X-BYTERANGE:100\nother.mp4",
        );
        let playlist = m3u8_rs::parse_media_playlist_res(changed.as_bytes()).unwrap();
        assert!(hls_parts(&playlist).is_err());
    }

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
            "file_ids_mp4":[{"format":"11", "file_id":"high"}, {"format":"10", "file_id":"cenc"}, {"format":"14", "file_id":"wrong"}],
            "file_ids_mp4_cbcs":[{"format":"14", "file_id":"cbcs"}]
        }}}}});
        let files = manifest_files(&manifest, "spotify:track:requested").unwrap();
        assert_eq!(files.len(), 2);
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

    #[test]
    fn service_certificate_unwraps_only_the_expected_message_type() {
        let envelope = [8, 5, 18, 3, 10, 1, 42];
        assert_eq!(service_certificate(&envelope).unwrap(), vec![10, 1, 42]);
        for length in 0..envelope.len() {
            assert!(service_certificate(&envelope[..length]).is_err());
        }
        assert!(service_certificate(&[8, 1, 18, 1, 42]).is_err());
        assert!(service_certificate(&[8, 5, 18, 1, 42, 18, 1, 43]).is_err());
        assert!(
            service_certificate(&[8, 5, 18, 255, 255, 255, 255, 255, 255, 255, 255, 255, 2])
                .is_err()
        );
    }
}

pub async fn run(session: &Session, track: &Track, audible: bool) -> Result<()> {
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
                pssh = Some(TrackInit {
                    pssh: data,
                    file_id: id.to_base16(),
                    format: format as u32,
                });
                break;
            }
        }
        if pssh.is_some() {
            break;
        }
    }
    let mut pssh = match pssh {
        Some(pssh) => pssh,
        None => modern_pssh(session, track)
            .await?
            .ok_or("track metadata contains no usable Widevine PSSH")?,
    };
    let media =
        tokio::time::timeout(Duration::from_secs(45), media_sample(session, &mut pssh)).await??;
    let certificate = service_certificate(&license(session, &[8, 4]).await?)?;
    println!(
        "native Widevine probe: unwrapped signed service certificate, bytes={}",
        certificate.len()
    );
    let helper = env::current_exe()?
        .parent()
        .ok_or("probe directory is missing")?
        .join("psst-widevine-probe.exe");
    let mut command = tokio::process::Command::new(helper);
    command
        .arg(module)
        .arg(if audible {
            "--decode-pcm"
        } else {
            "--decode-sample"
        })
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
        write_frame(&mut input, &pssh.pssh).await?;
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
        input.write_u32_le(media.len() as u32).await?;
        input.write_all(&media).await?;
        input.flush().await?;
        let stats = read_frame(&mut output).await?;
        if stats.len() != 16 {
            return Err("invalid native decode statistics".into());
        }
        let values: Vec<_> = stats
            .chunks_exact(4)
            .map(|value| u32::from_le_bytes(value.try_into().unwrap()))
            .collect();
        if values.contains(&0) {
            return Err("native sample decode reported no usable audio".into());
        }
        println!("native Widevine probe: decrypted_packets={} decoded_samples={} sample_rate={} channels={}; no audio device opened", values[0], values[1], values[2], values[3]);
        if audible {
            let pcm = read_bounded_frame(&mut output, 4 * 1024 * 1024).await?;
            play_sample(pcm, values[1], values[2], values[3]).await?;
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(55), exchange).await??;
    drop(input);
    let exit = tokio::time::timeout(Duration::from_secs(5), child.wait()).await??;
    if !exit.success() {
        return Err("native CDM host exited unsuccessfully".into());
    }
    println!("native Widevine probe: real track samples decrypted by installed CDM and decoded as AAC; Windows output tested={audible}");
    Ok(())
}
