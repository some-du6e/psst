use std::{
    io::Read,
    sync::Arc,
    time::{Duration, Instant},
};

use librespot_protocol::storage_resolve::StorageResolveResponse;
use parking_lot::Mutex;
use protobuf::Message;

use crate::{
    connection::Transport,
    error::Error,
    item_id::FileId,
    session::{
        client_token::{ClientTokenProvider, ClientTokenProviderHandle},
        login5::Login5,
        SessionService,
    },
    util::default_ureq_agent_builder,
};

pub type CdnHandle = Arc<Cdn>;

pub struct Cdn {
    session: SessionService,
    agent: ureq::Agent,
    login5: Login5,
    client_token_provider: ClientTokenProviderHandle,
    spclient_base: Mutex<Option<String>>,
    proxy_url: Option<String>,
}

impl Cdn {
    pub fn new(session: SessionService, proxy_url: Option<&str>) -> Result<CdnHandle, Error> {
        let agent = default_ureq_agent_builder(proxy_url).build();
        // Share a single ClientTokenProvider between Login5 and Cdn to avoid
        // redundant round-trips to the client token API.
        let client_token_provider = ClientTokenProvider::new_shared(proxy_url);
        Ok(Arc::new(Self {
            session,
            agent: agent.into(),
            login5: Login5::new(Some(Arc::clone(&client_token_provider)), proxy_url),
            client_token_provider,
            spclient_base: Mutex::new(None),
            proxy_url: proxy_url.map(String::from),
        }))
    }

    /// Resolve and cache the spclient base URL (e.g. "https://gew1-spclient.spotify.com:443").
    fn get_spclient_base(&self) -> Result<String, Error> {
        let mut cached = self.spclient_base.lock();
        if let Some(ref url) = *cached {
            return Ok(url.clone());
        }
        let hosts = Transport::resolve_spclient(self.proxy_url.as_deref())?;
        let host = hosts.first().ok_or(Error::UnexpectedResponse)?;
        let base = format!("https://{host}");
        log::info!("using spclient base URL: {base}");
        *cached = Some(base.clone());
        Ok(base)
    }

    pub fn resolve_audio_file_url(&self, id: FileId) -> Result<CdnUrl, Error> {
        let spclient_base = self.get_spclient_base()?;
        // The spclient endpoint returns protobuf natively and does not require
        // the query parameters that the old api.spotify.com/v1/storage-resolve
        // JSON endpoint needed (?alt=json&version=10000000&product=9&platform=39).
        // This matches librespot's implementation.
        let locations_uri = format!(
            "{spclient_base}/storage-resolve/files/audio/interactive/{}",
            id.to_base16()
        );
        let access_token = self.login5.get_access_token(&self.session)?;
        let client_token = self.client_token_provider.get()?;
        let mut response = self
            .agent
            .get(&locations_uri)
            .header(
                "Authorization",
                &format!("Bearer {}", access_token.access_token),
            )
            .header("client-token", &client_token)
            .call()?;

        // Parse the protobuf StorageResolveResponse.
        let bytes = response.body_mut().read_to_vec()?;
        let msg = StorageResolveResponse::parse_from_bytes(&bytes)
            .map_err(|e| Error::AudioFetchingError(Box::new(e)))?;

        // Pick a file URL from the returned CDN list.
        let file_uri = msg
            .cdnurl
            .into_iter()
            .next()
            .ok_or(Error::UnexpectedResponse)?;

        let uri = CdnUrl::new(file_uri);
        Ok(uri)
    }

    pub fn fetch_file_range(
        &self,
        uri: &str,
        offset: u64,
        length: u64,
    ) -> Result<(u64, impl Read), Error> {
        let response = self
            .agent
            .get(uri)
            .header("Range", &range_header(offset, length))
            .call()?;
        let total_length = parse_total_content_length(&response);
        let data_reader = response.into_body().into_reader();
        Ok((total_length, data_reader))
    }

    pub fn request_playplay_license(
        &self,
        file: FileId,
        version: u32,
        token: &[u8; 16],
    ) -> Result<Vec<u8>, Error> {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Error::ConfigError("System clock is before Unix epoch".into()))?
            .as_secs();
        let body = crate::audio::playplay::request_body(
            version,
            token,
            crate::system_info::device_id().as_bytes(),
            seconds,
        );
        let base = self.get_spclient_base()?;
        let url = format!("{base}/playplay/v1/key/{}", file.to_base16());
        log::info!("native PlayPlay: acquiring access token");
        let access_token = self.login5.get_access_token(&self.session).map_err(|err| {
            Error::ConfigError(format!("PlayPlay access token acquisition failed: {err}"))
        })?;
        let client_token = self.client_token_provider.get().map_err(|err| {
            Error::ConfigError(format!("PlayPlay client token acquisition failed: {err}"))
        })?;
        let country = self
            .session
            .connected()?
            .get_country_code()
            .unwrap_or_default();
        let user_agent = format!(
            "Spotify/{} {}/0 (psst)",
            crate::system_info::SPOTIFY_PROTOCOL_VERSION,
            if cfg!(windows) { "Win32" } else { "Linux" }
        );
        log::info!("native PlayPlay: requesting file license");
        let mut response = self
            .agent
            .post(&url)
            .query("product", "0")
            .query("country", &country)
            .query("salt", rand::random::<u32>().to_string())
            .header(
                "Authorization",
                &format!("Bearer {}", access_token.access_token),
            )
            .header("client-token", &client_token)
            .header("User-Agent", &user_agent)
            .header("Content-Type", "application/x-protobuf")
            .config()
            .http_status_as_error(false)
            .build()
            .send(body)
            .map_err(|err| {
                Error::AudioFetchingError(Box::new(std::io::Error::other(format!(
                    "PlayPlay license request failed: {err}"
                ))))
            })?;
        let status = response.status().as_u16();
        let mut license = Vec::new();
        response
            .body_mut()
            .as_reader()
            .take(65537)
            .read_to_end(&mut license)?;
        if license.len() > 65536 {
            return Err(Error::UnexpectedResponse);
        }
        if !(200..300).contains(&status) {
            return Err(playplay_http_error(status, &license));
        }
        Ok(license)
    }
}

fn playplay_http_error(status: u16, body: &[u8]) -> Error {
    // Keep server explanations useful without dumping binary licenses or request material.
    let explanation = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|json| {
            json.pointer("/error/message")
                .or_else(|| json.get("error_description"))
                .and_then(|value| value.as_str())
                .map(|text| {
                    text.chars()
                        .filter(|c| !c.is_control())
                        .take(256)
                        .collect::<String>()
                })
        });
    let suffix = explanation
        .map(|text| format!(": {text}"))
        .unwrap_or_default();
    Error::AudioFetchingError(Box::new(std::io::Error::other(format!(
        "PlayPlay license request rejected: HTTP {status}{suffix} (response bytes: {})",
        body.len()
    ))))
}

#[cfg(test)]
mod playplay_tests {
    use super::playplay_http_error;

    #[test]
    fn license_error_reports_status_and_known_json_explanation() {
        let err = playplay_http_error(
            403,
            br#"{"error":{"message":"license denied"},"token":"private"}"#,
        );
        let message = err.to_string();
        assert!(message.contains("HTTP 403: license denied"));
        assert!(!message.contains("private"));
        assert!(!playplay_http_error(403, &[0xaa; 16])
            .to_string()
            .contains("170"));
    }
}

#[derive(Clone)]
pub struct CdnUrl {
    pub url: String,
    pub expires: Instant,
}

impl CdnUrl {
    // In case we fail to parse the expiration time from URL, this default is used.
    const DEFAULT_EXPIRATION: Duration = Duration::from_secs(60 * 30);

    // Consider URL expired even before the official expiration time.
    const EXPIRATION_TIME_THRESHOLD: Duration = Duration::from_secs(5);

    fn new(url: String) -> Self {
        let expires_in = parse_expiration(&url).unwrap_or_else(|| {
            log::warn!("failed to parse expiration time from URL {:?}", url);
            Self::DEFAULT_EXPIRATION
        });
        let expires = Instant::now() + expires_in;
        Self { url, expires }
    }

    pub fn is_expired(&self) -> bool {
        self.expires.saturating_duration_since(Instant::now()) < Self::EXPIRATION_TIME_THRESHOLD
    }
}

impl From<ureq::Error> for Error {
    fn from(err: ureq::Error) -> Self {
        Error::AudioFetchingError(Box::new(err))
    }
}

/// Constructs a Range header value for given offset and length.
fn range_header(offfset: u64, length: u64) -> String {
    let last_byte = offfset + length - 1; // Offset of the last byte of the range is inclusive.
    format!("bytes={offfset}-{last_byte}")
}

/// Parses a total content length from a Content-Range response header.
///
/// For example, returns 146515 for a response with header
/// "Content-Range: bytes 0-1023/146515".
fn parse_total_content_length(response: &ureq::http::response::Response<ureq::Body>) -> u64 {
    response
        .headers()
        .get("Content-Range")
        .expect("Content-Range header not found")
        .to_str()
        .expect("Failed to parse Content-Range Header")
        .split('/')
        .next_back()
        .expect("Failed to parse Content-Range Header")
        .parse()
        .expect("Failed to parse Content-Range Header")
}

/// Parses an expiration of an audio file URL.
fn parse_expiration(url: &str) -> Option<Duration> {
    let token_exp = url.split("__token__=exp=").nth(1);
    let expires_millis = if let Some(token_exp) = token_exp {
        // Parse from the expiration token param
        token_exp.split('~').next()?
    } else if let Some(verify_exp) = url.split("verify=").nth(1) {
        // Parse from verify parameter (new spotifycdn.com format)
        verify_exp.split('-').next()?
    } else {
        // Parse from the first param
        let first_param = url.split('?').nth(1)?;
        first_param.split('_').next()?
    };
    let expires_millis = expires_millis.parse().ok()?;
    let expires = Duration::from_millis(expires_millis);
    Some(expires)
}
