use std::{
    collections::HashMap,
    fmt::Display,
    io::{self, Read},
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, SystemTime},
};

use druid::{
    im::Vector,
    image::{self, ImageFormat},
    Data, ExtEventSink, ImageBuf, Target,
};

use itertools::Itertools;
use log::info;
use parking_lot::Mutex;
use psst_core::{
    item_id::{ItemId, ItemIdType},
    oauth::{self, WebApiToken},
    session::{
        client_token::{ClientTokenProvider, ClientTokenProviderHandle},
        login5::Login5,
        SessionService,
    },
    system_info::{OS, SPOTIFY_SEMANTIC_VERSION},
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::json;
use std::sync::OnceLock;
use time::{Date, Month};
use ureq::{
    http::{Response, StatusCode},
    Agent, Body,
};

use crate::{
    cmd,
    data::{
        self, utils::sanitize_html_string, Album, AlbumLink, AlbumType, Artist, ArtistAlbums,
        ArtistInfo, ArtistLink, ArtistOverview, ArtistStats, Cached, Copyright, CopyrightType,
        DatePrecision, Episode, EpisodeId, HomeShortcut, Image, MixedView, Nav, Playlist,
        PublicUser, Range, Recommendations, RecommendationsRequest, ResumePoint, SearchResults,
        SearchTopic, Show, ShowLink, SpotifyUrl, Track, TrackId, TrackLines, UserProfile,
    },
    error::Error,
    ui::credits::TrackCredits,
};

use super::{
    cache::WebApiCache,
    local::LocalTrackManager,
    pathfinder::{self, Query},
    shortcuts::{parse_home_shortcuts, HomeResponse},
};
use sanitize_html::{rules::predefined::DEFAULT, sanitize_str};

pub struct WebApi {
    agent: Agent,
    cache: WebApiCache,
    local_track_manager: Mutex<LocalTrackManager>,
    paginated_limit: usize,
    webapi_token: Mutex<Option<WebApiToken>>,
    webapi_client_id: Mutex<Option<String>>,
    // First-party session credentials, used for `api-partner.spotify.com`
    // (pathfinder GraphQL) calls, which reject the Web API OAuth token.
    session: Mutex<Option<SessionService>>,
    login5: Login5,
    client_token_provider: ClientTokenProviderHandle,
    // Hands refreshed tokens to the GUI thread, which owns the config.
    event_sink: OnceLock<ExtEventSink>,
}

impl WebApi {
    pub fn new(
        proxy_url: Option<&str>,
        cache_base: Option<PathBuf>,
        paginated_limit: usize,
    ) -> Self {
        // Statuses are checked in `with_retry`, which needs to see 429s.
        let mut agent = Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false);
        if let Some(proxy_url) = proxy_url {
            let proxy = ureq::Proxy::new(proxy_url).ok();
            agent = agent.proxy(proxy);
        }
        let client_token_provider = ClientTokenProvider::new_shared(proxy_url);
        Self {
            agent: agent.build().into(),
            cache: WebApiCache::new(cache_base),
            local_track_manager: Mutex::new(LocalTrackManager::new()),
            paginated_limit,
            webapi_token: Mutex::new(None),
            webapi_client_id: Mutex::new(None),
            session: Mutex::new(None),
            login5: Login5::new(Some(Arc::clone(&client_token_provider)), proxy_url),
            client_token_provider,
            event_sink: OnceLock::new(),
        }
    }

    // Similar to how librespot does this https://github.com/librespot-org/librespot/blob/dev/core/src/version.rs
    fn user_agent() -> String {
        let platform = match OS {
            "macos" => "OSX",
            "windows" => "Win32",
            _ => "Linux",
        };
        format!(
            "Spotify/{} {}/0 (psst/{})",
            SPOTIFY_SEMANTIC_VERSION,
            platform,
            env!("CARGO_PKG_VERSION")
        )
    }

    /// Update the cached Web API token and client ID (called from GUI on config changes).
    pub fn set_webapi_credentials(&self, client_id: Option<String>, token: Option<WebApiToken>) {
        *self.webapi_client_id.lock() = client_id;
        *self.webapi_token.lock() = token;
    }

    pub fn set_event_sink(&self, sink: ExtEventSink) {
        let _ = self.event_sink.set(sink);
    }

    /// Store a refreshed token in the config, or clear it to ask for a new
    /// login.
    fn persist_webapi_token(&self, token: Option<WebApiToken>) {
        if let Some(sink) = self.event_sink.get() {
            let _ = sink.submit_command(cmd::STORE_WEBAPI_TOKEN, token, Target::Global);
        }
    }

    /// Download a public file (no auth) of at most `limit` bytes.
    pub fn get_bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>, Error> {
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|err| Error::WebApiError(err.to_string()))?;
        if !response.status().is_success() {
            return Err(Error::WebApiStatus(response.status().as_u16()));
        }
        response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|err| Error::WebApiError(err.to_string()))
    }

    /// Install the authenticated core session, used to mint the first-party
    /// tokens that `api-partner.spotify.com` requires.
    pub fn set_session(&self, session: SessionService) {
        *self.session.lock() = Some(session);
    }

    /// Mint the `(bearer, client-token)` pair accepted by `api-partner`.  Uses
    /// the Login5 access token from the core session plus a protobuf client
    /// token — the same credentials the web player and `Cdn` use.
    fn partner_token(&self) -> Result<(String, String), Error> {
        let session =
            self.session.lock().clone().ok_or_else(|| {
                Error::WebApiError("No active session for api-partner".to_string())
            })?;
        let access_token = self
            .login5
            .get_access_token(&session)
            .map_err(|err| Error::WebApiError(err.to_string()))?;
        let client_token = self
            .client_token_provider
            .get()
            .map_err(|err| Error::WebApiError(err.to_string()))?;
        Ok((access_token.access_token, client_token))
    }

    fn access_token(&self) -> Result<String, Error> {
        let mut token_guard = self.webapi_token.lock();
        if let Some(ref token) = *token_guard {
            if !token.is_expired() {
                return Ok(token.access_token.clone());
            }
            // Try to refresh
            let client_id_guard = self.webapi_client_id.lock();
            if let (Some(ref client_id), Some(ref refresh_token)) =
                (&*client_id_guard, &token.refresh_token)
            {
                log::info!("Web API token expired, attempting refresh...");
                match oauth::refresh_webapi_token(client_id, refresh_token) {
                    Ok(new_token) => {
                        let access_token = new_token.access_token.clone();
                        self.persist_webapi_token(Some(new_token.clone()));
                        *token_guard = Some(new_token);
                        return Ok(access_token);
                    }
                    Err(e @ psst_core::error::Error::OAuthInvalidGrant) => {
                        drop(client_id_guard);
                        *token_guard = None;
                        self.persist_webapi_token(None);
                        return Err(Error::WebApiError(e.to_string()));
                    }
                    Err(e) => {
                        log::error!("Failed to refresh Web API token: {e}");
                    }
                }
            }
        }
        Err(Error::WebApiError(
            "Recommendations need a Spotify Developer Client ID. Add one in Preferences and log \
             in again."
                .to_string(),
        ))
    }

    /// Whether the user has logged in with their own Spotify Developer Client
    /// ID, which only Recommendations need.
    pub fn has_webapi_token(&self) -> bool {
        self.webapi_token.lock().is_some()
    }

    fn request(&self, request: &RequestBuilder) -> Result<Response<Body>, Error> {
        // `api-partner.spotify.com` rejects the Web API OAuth token, so those
        // requests carry the first-party Login5 bearer + client-token instead.
        // Credentials are only ever sent to Spotify, not to e.g. image CDNs.
        let (token, client_token) = if !request.base_uri.ends_with(".spotify.com") {
            (None, None)
        } else if request.partner_auth {
            let (bearer, client_token) = self.partner_token()?;
            (Some(bearer), Some(client_token))
        } else {
            (Some(self.access_token()?), None)
        };
        let url = request.build();

        fn configure_request<B>(
            mut req: ureq::RequestBuilder<B>,
            token: Option<&str>,
            client_token: Option<&str>,
            headers: &HashMap<String, String>,
        ) -> ureq::RequestBuilder<B> {
            if let Some(token) = token {
                req = req.header("Authorization", &format!("Bearer {token}"));
            }
            if let Some(client_token) = client_token {
                req = req.header("client-token", client_token);
            }
            headers
                .iter()
                .fold(req, |current_req, (k, v)| current_req.header(k, v))
        }

        let token = token.as_deref();
        let ct = client_token.as_deref();
        let headers = request.get_headers();
        match request.get_method() {
            Method::Get => configure_request(self.agent.get(&url), token, ct, headers)
                .call()
                .map_err(|err| Error::WebApiError(err.to_string())),
            Method::Post => configure_request(self.agent.post(&url), token, ct, headers)
                .send_json(request.get_body())
                .map_err(|err| Error::WebApiError(err.to_string())),
        }
    }

    fn with_retry(f: impl Fn() -> Result<Response<Body>, Error>) -> Result<Response<Body>, Error> {
        let response = Self::retry_rate_limited(f)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Error::WebApiStatus(status.as_u16()));
        }
        Ok(response)
    }

    /// Send a request, waiting and sending it again while Spotify answers 429.
    /// Any other status is returned as is.
    fn retry_rate_limited(
        f: impl Fn() -> Result<Response<Body>, Error>,
    ) -> Result<Response<Body>, Error> {
        const MAX_RETRIES: u32 = 4;
        // Spotify can ask to wait for hours; don't block a worker that long.
        const MAX_RETRY_AFTER_SECS: u64 = 30;

        let mut attempt = 0;
        loop {
            let response = f()?;
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS && attempt < MAX_RETRIES {
                let secs = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|secs| secs.to_str().ok()?.trim().parse::<u64>().ok())
                    .unwrap_or(1 << attempt);
                if secs <= MAX_RETRY_AFTER_SECS {
                    log::warn!("rate limited by Spotify, retrying in {secs}s");
                    thread::sleep(Duration::from_secs(secs));
                    attempt += 1;
                    continue;
                }
            }
            return Ok(response);
        }
    }

    /// A pathfinder GraphQL request for a persisted `query`.
    fn pathfinder_request(query: Query, variables: serde_json::Value) -> RequestBuilder {
        let json = json!({
            "operationName": query.name,
            "variables": variables,
            "extensions": {
                "persistedQuery": { "version": 1, "sha256Hash": query.hash }
            },
        });
        RequestBuilder::new("pathfinder/v2/query", Method::Post, Some(json))
            .set_base_uri("api-partner.spotify.com")
            // Without a client User-Agent, `api-partner` answers 403.
            .header("User-Agent", Self::user_agent())
            // `api-partner` rejects the Web API OAuth token; it needs the
            // first-party Login5 bearer + client-token.
            .partner_auth()
    }

    /// Run a persisted pathfinder GraphQL query and deserialize its response.
    fn query<T: DeserializeOwned>(
        &self,
        query: Query,
        variables: serde_json::Value,
    ) -> Result<T, Error> {
        let (body, _) = self.query_body(query, variables, None)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// Like `query`, but keeps the response in the cache `bucket` under `key`.
    fn query_cached<T: Data + DeserializeOwned>(
        &self,
        query: Query,
        variables: serde_json::Value,
        bucket: &str,
        key: &str,
    ) -> Result<Cached<T>, Error> {
        let (body, cached_at) = self.query_body(query, variables, Some((bucket, key)))?;
        let value = serde_json::from_slice(&body)?;
        Ok(match cached_at {
            Some(at) => Cached::new(value, at),
            None => Cached::fresh(value),
        })
    }

    /// The raw response to a query, from the cache `(bucket, key)` when it has
    /// one, along with when it was cached.
    fn query_body(
        &self,
        query: Query,
        variables: serde_json::Value,
        cache: Option<(&str, &str)>,
    ) -> Result<(Vec<u8>, Option<SystemTime>), Error> {
        if let Some((bucket, key)) = cache {
            if let Some(mut file) = self.cache.get(bucket, key) {
                let cached_at = file.metadata()?.modified()?;
                let mut body = Vec::new();
                file.read_to_end(&mut body)?;
                return Ok((body, Some(cached_at)));
            }
        }
        let request = Self::pathfinder_request(query, variables);
        let response = Self::retry_rate_limited(|| self.request(&request))?;
        let status = response.status();
        let body = {
            let mut reader = response.into_body().into_reader();
            let mut body = Vec::new();
            reader.read_to_end(&mut body)?;
            body
        };
        Self::check_query_response(query, status, &body)?;
        if let Some((bucket, key)) = cache {
            self.cache.set(bucket, key, &body);
        }
        Ok((body, None))
    }

    /// Turn a failed GraphQL response into an error, and say loudly when the
    /// failure is a retired query hash, which needs a code change to fix.
    fn check_query_response(query: Query, status: StatusCode, body: &[u8]) -> Result<(), Error> {
        let text = String::from_utf8_lossy(body);
        if text.contains("PersistedQueryNotFound") || text.contains("Invalid query hash") {
            log::error!(
                "Spotify no longer knows the {} query hash {}; it needs updating in \
                 webapi/pathfinder.rs",
                query.name,
                query.hash
            );
            return Err(Error::WebApiError(format!(
                "Spotify rejected the {} query (stale query hash)",
                query.name
            )));
        }
        if !status.is_success() {
            log::warn!("{} failed with HTTP {status}: {text:.300}", query.name);
            return Err(Error::WebApiStatus(status.as_u16()));
        }
        // GraphQL reports errors in the body of a 200 response.  Partial data
        // is still usable, so only fail when there is no data at all.
        #[derive(Deserialize)]
        struct Errors {
            data: Option<serde_json::Value>,
            #[serde(default)]
            errors: Vec<serde_json::Value>,
        }
        if let Ok(response) = serde_json::from_slice::<Errors>(body) {
            if !response.errors.is_empty() {
                log::warn!("{} returned errors: {:?}", query.name, response.errors);
                if response.data.is_none_or(|data| data.is_null()) {
                    return Err(Error::WebApiError(format!("{} failed", query.name)));
                }
            }
        }
        Ok(())
    }

    /// Send a request with an empty JSON object, throw away the response body.
    /// Use for POST requests.
    fn send_empty_json(&self, request: &RequestBuilder) -> Result<(), Error> {
        Self::with_retry(|| self.request(request)).map(|_| ())
    }

    /// Send a request and return the deserialized JSON body.  Use for GET
    /// requests.
    fn load<T: DeserializeOwned>(&self, request: &RequestBuilder) -> Result<T, Error> {
        let mut response = Self::with_retry(|| self.request(request))?;
        response
            .body_mut()
            .read_json()
            .map_err(|err| Error::WebApiError(err.to_string()))
    }

    /// Send a request using `self.load()`, but only if it isn't already present
    /// in cache.
    fn load_cached<T: Data + DeserializeOwned>(
        &self,
        request: &RequestBuilder,
        bucket: &str,
        key: &str,
    ) -> Result<Cached<T>, Error> {
        if let Some(file) = self.cache.get(bucket, key) {
            let cached_at = file.metadata()?.modified()?;
            let value = serde_json::from_reader(file)?;
            Ok(Cached::new(value, cached_at))
        } else {
            let response = Self::with_retry(|| self.request(request))?;
            let body = {
                let mut reader = response.into_body().into_reader();
                let mut body = Vec::new();
                reader.read_to_end(&mut body)?;
                body
            };
            let value = serde_json::from_slice(&body)?;
            self.cache.set(bucket, key, &body);
            Ok(Cached::fresh(value))
        }
    }

    /// Collect a result set that pathfinder pages by offset.  `load` gets the
    /// offset and limit and returns one page's items with the total count.
    fn load_by_offset<T>(
        &self,
        limit: usize,
        mut load: impl FnMut(usize, usize) -> Result<(Vec<T>, usize), Error>,
    ) -> Result<Vec<T>, Error> {
        let mut items = Vec::new();
        let mut offset = 0;
        loop {
            let (page, total) = load(offset, limit)?;
            let count = page.len();
            items.extend(page);
            offset += limit;
            if count == 0 || offset >= total.min(self.paginated_limit) {
                break Ok(items);
            }
        }
    }

    /// Load local track files from the official client's database.
    pub fn load_local_tracks(&self, username: &str) {
        if let Err(err) = self
            .local_track_manager
            .lock()
            .load_tracks_for_user(username)
        {
            log::error!("failed to read local tracks: {err}");
        }
    }

    fn load_and_return_home_section(
        &self,
        variables: serde_json::Value,
    ) -> Result<MixedView, Error> {
        #[derive(Deserialize)]
        pub struct Welcome {
            data: WelcomeData,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct WelcomeData {
            home_sections: HomeSections,
        }

        #[derive(Deserialize)]
        pub struct HomeSections {
            sections: Vec<Section>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct Section {
            data: SectionData,
            section_items: SectionItems,
        }

        #[derive(Deserialize)]
        pub struct SectionData {
            title: Title,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct Title {
            text: String,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct SectionItems {
            items: Vec<Item>,
        }

        #[derive(Deserialize)]
        pub struct Item {
            content: Content,
        }

        #[derive(Deserialize)]
        pub struct Content {
            data: ContentData,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct ContentData {
            #[serde(rename = "__typename")]
            typename: DataTypename,
            name: Option<String>,
            uri: Option<String>,

            // Playlist-specific fields
            attributes: Option<Vec<Attribute>>,
            description: Option<String>,
            images: Option<Images>,
            owner_v2: Option<OwnerV2>,

            // Artist-specific fields
            artists: Option<Artists>,
            profile: Option<Profile>,
            visuals: Option<Visuals>,

            // Show-specific fields
            cover_art: Option<CoverArt>,
            publisher: Option<Publisher>,
            total_episodes: Option<usize>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct Visuals {
            avatar_image: CoverArt,
        }

        #[derive(Deserialize)]
        pub struct Artists {
            items: Vec<ArtistsItem>,
        }

        #[derive(Deserialize)]
        pub struct ArtistsItem {
            profile: Profile,
            uri: String,
        }

        #[derive(Deserialize)]
        pub struct Profile {
            name: String,
        }

        #[derive(Deserialize)]
        pub struct Attribute {
            key: String,
            value: String,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct CoverArt {
            sources: Vec<Source>,
        }

        #[derive(Deserialize)]
        pub struct Source {
            url: String,
        }

        #[derive(Deserialize)]
        #[allow(dead_code)]
        pub enum MediaType {
            #[serde(rename = "AUDIO")]
            Audio,
            #[serde(rename = "MIXED")]
            Mixed,
        }

        #[derive(Deserialize)]
        pub struct Publisher {
            name: String,
        }

        #[derive(Deserialize)]
        pub enum DataTypename {
            Podcast,
            Playlist,
            Artist,
            Album,
            NotFound,
        }

        #[derive(Deserialize)]
        pub struct Images {
            items: Vec<ImagesItem>,
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct ImagesItem {
            sources: Vec<Source>,
        }

        #[derive(Deserialize)]
        pub struct OwnerV2 {
            data: OwnerV2Data,
        }

        #[derive(Deserialize)]
        pub struct OwnerV2Data {
            #[serde(rename = "__typename")]
            name: String,
        }

        // Extract the playlists
        let result: Welcome = match self.query(pathfinder::HOME_SECTION, variables) {
            Ok(res) => res,
            Err(e) => {
                info!("Error loading home section: {e}");
                return Err(e);
            }
        };

        let mut title: Arc<str> = Arc::from("");
        let mut playlist: Vector<Playlist> = Vector::new();
        let mut album: Vector<Arc<Album>> = Vector::new();
        let mut artist: Vector<Artist> = Vector::new();
        let mut show: Vector<Arc<Show>> = Vector::new();

        result
            .data
            .home_sections
            .sections
            .iter()
            .for_each(|section| {
                title = section.data.title.text.clone().into();

                section.section_items.items.iter().for_each(|item| {
                    let Some(uri) = &item.content.data.uri else {
                        return;
                    };
                    let id = uri.split(':').next_back().unwrap_or("").to_string();

                    match item.content.data.typename {
                        DataTypename::Playlist => {
                            playlist.push_back(Playlist {
                                id: id.into(),
                                name: Arc::from(item.content.data.name.clone().unwrap()),
                                images: Some(item.content.data.images.as_ref().map_or_else(
                                    Vector::new,
                                    |images| {
                                        images
                                            .items
                                            .iter()
                                            .map(|img| data::utils::Image {
                                                url: Arc::from(
                                                    img.sources
                                                        .first()
                                                        .map(|s| s.url.as_str())
                                                        .unwrap_or_default(),
                                                ),
                                                width: None,
                                                height: None,
                                            })
                                            .collect()
                                    },
                                )),
                                description: {
                                    let desc = sanitize_html_string(
                                        item.content
                                            .data
                                            .description
                                            .as_deref()
                                            .unwrap_or_default(),
                                    );

                                    // This is roughly 3 lines of description, truncated if too long
                                    if desc.chars().count() > 55 {
                                        Arc::from(desc.chars().take(52).collect::<String>() + "...")
                                    } else {
                                        desc
                                    }
                                },
                                track_count: item.content.data.attributes.as_ref().and_then(
                                    |attrs| {
                                        attrs
                                            .iter()
                                            .find(|attr| attr.key == "track_count")
                                            .and_then(|attr| attr.value.parse().ok())
                                    },
                                ),
                                owner: PublicUser {
                                    id: Arc::from(""),
                                    display_name: Arc::from(
                                        item.content
                                            .data
                                            .owner_v2
                                            .as_ref()
                                            .map(|owner| owner.data.name.as_str())
                                            .unwrap_or_default(),
                                    ),
                                },
                                collaborative: false,
                                public: None,
                            });
                        }
                        DataTypename::Artist => artist.push_back(Artist {
                            id: id.into(),
                            name: Arc::from(
                                item.content.data.profile.as_ref().unwrap().name.clone(),
                            ),
                            images: item.content.data.visuals.as_ref().map_or_else(
                                Vector::new,
                                |images| {
                                    images
                                        .avatar_image
                                        .sources
                                        .iter()
                                        .map(|img| data::utils::Image {
                                            url: Arc::from(img.url.as_str()),
                                            width: None,
                                            height: None,
                                        })
                                        .collect()
                                },
                            ),
                        }),
                        DataTypename::Album => album.push_back(Arc::new(Album {
                            id: id.into(),
                            name: Arc::from(item.content.data.name.clone().unwrap()),
                            album_type: AlbumType::Album,
                            images: item.content.data.cover_art.as_ref().map_or_else(
                                Vector::new,
                                |images| {
                                    images
                                        .sources
                                        .iter()
                                        .map(|src| data::utils::Image {
                                            url: Arc::from(src.url.clone()),
                                            width: None,
                                            height: None,
                                        })
                                        .collect()
                                },
                            ),
                            artists: item.content.data.artists.as_ref().map_or_else(
                                Vector::new,
                                |artists| {
                                    artists
                                        .items
                                        .iter()
                                        .map(|artist| ArtistLink {
                                            id: Arc::from(
                                                artist
                                                    .uri
                                                    .split(':')
                                                    .next_back()
                                                    .unwrap_or("")
                                                    .to_string(),
                                            ),
                                            name: Arc::from(artist.profile.name.clone()),
                                        })
                                        .collect()
                                },
                            ),
                            copyrights: Vector::new(),
                            label: "".into(),
                            tracks: Vector::new(),
                            release_date: None,
                            release_date_precision: None,
                        })),
                        DataTypename::Podcast => show.push_back(Arc::new(Show {
                            id: id.into(),
                            name: Arc::from(item.content.data.name.clone().unwrap()),
                            images: item.content.data.cover_art.as_ref().map_or_else(
                                Vector::new,
                                |images| {
                                    images
                                        .sources
                                        .iter()
                                        .map(|src| data::utils::Image {
                                            url: Arc::from(src.url.clone()),
                                            width: None,
                                            height: None,
                                        })
                                        .collect()
                                },
                            ),
                            publisher: Arc::from(
                                item.content
                                    .data
                                    .publisher
                                    .as_ref()
                                    .map(|p| p.name.as_str())
                                    .unwrap_or(""),
                            ),
                            description: Arc::from(
                                item.content.data.description.as_deref().unwrap_or(""),
                            ),
                            total_episodes: item.content.data.total_episodes,
                        })),
                        // For section items we don't cover yet
                        DataTypename::NotFound => {}
                    }
                });
            });

        Ok(MixedView {
            title,
            playlists: playlist,
            artists: artist,
            albums: album,
            shows: show,
        })
    }
}

static GLOBAL_WEBAPI: OnceLock<Arc<WebApi>> = OnceLock::new();

/// Global instance.
impl WebApi {
    pub fn install_as_global(self) {
        GLOBAL_WEBAPI
            .set(Arc::new(self))
            .map_err(|_| "Cannot install more than once")
            .unwrap()
    }

    pub fn global() -> Arc<Self> {
        GLOBAL_WEBAPI.get().unwrap().clone()
    }
}

// `profileAttributes` response.
#[derive(Deserialize)]
struct ProfileResponse {
    data: ProfileData,
}

#[derive(Deserialize)]
struct ProfileData {
    me: ProfileMe,
}

#[derive(Deserialize)]
struct ProfileMe {
    profile: Profile,
}

#[derive(Deserialize)]
struct Profile {
    username: Arc<str>,
    name: Option<Arc<str>>,
}

// `userTopContent` response.
#[derive(Deserialize)]
struct TopContentResponse {
    data: TopContentData,
}

#[derive(Deserialize)]
struct TopContentData {
    me: TopContentMe,
}

#[derive(Deserialize)]
struct TopContentMe {
    profile: TopContentProfile,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TopContentProfile {
    #[serde(default)]
    top_artists: Option<SearchPage<Wrapped<PartnerEntity>>>,
    #[serde(default)]
    top_tracks: Option<SearchPage<Wrapped<PartnerEntity>>>,
}

/// User endpoints.
impl WebApi {
    /// The user's name.  Spotify's own profile query has no email address,
    /// so that stays empty.
    pub fn get_user_profile(&self) -> Result<UserProfile, Error> {
        let response: ProfileResponse = self.query(pathfinder::PROFILE, json!({}))?;
        let profile = response.data.me.profile;
        Ok(UserProfile {
            display_name: profile
                .name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| profile.username.clone()),
            email: "".into(),
            id: profile.username,
        })
    }

    /// The user's top tracks or artists of the last four weeks.
    fn top_content(&self, tracks: bool, limit: usize) -> Result<Vec<PartnerEntity>, Error> {
        let input = |count: usize| {
            json!({
                "offset": 0,
                "limit": count,
                "sortBy": "AFFINITY",
                "timeRange": "SHORT_TERM",
            })
        };
        let variables = json!({
            "includeTopArtists": !tracks,
            "topArtistsInput": input(if tracks { 0 } else { limit }),
            "includeTopTracks": tracks,
            "topTracksInput": input(if tracks { limit } else { 0 }),
        });
        let response: TopContentResponse = self.query(pathfinder::TOP_CONTENT, variables)?;
        let profile = response.data.me.profile;
        let page = if tracks {
            profile.top_tracks
        } else {
            profile.top_artists
        };
        Ok(page
            .unwrap_or_default()
            .items
            .into_iter()
            .map(|item| item.data)
            .collect())
    }

    pub fn get_user_top_tracks(&self) -> Result<Vector<Arc<Track>>, Error> {
        let mut tracks = Vector::new();
        for entity in self.top_content(true, 30)? {
            if let PartnerEntity::Track(track) = entity {
                tracks.extend(track.to_track(tracks.len()).map(Arc::new));
            }
        }
        Ok(tracks)
    }

    pub fn get_user_top_artist(&self) -> Result<Vector<Artist>, Error> {
        Ok(self
            .top_content(false, 10)?
            .into_iter()
            .filter_map(|entity| match entity {
                PartnerEntity::Artist(artist) => Some(artist.to_artist()),
                _ => None,
            })
            .collect())
    }
}

// Shape of the `queryArtistDiscography*` / `queryArtistAppearsOn` responses.
// Each operation populates a different field, so all are optional and the
// caller selects the one it wants.
#[derive(Deserialize)]
struct DiscographyResponse {
    data: DiscographyData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscographyData {
    artist_union: DiscographyUnion,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscographyUnion {
    #[serde(default)]
    discography: Discography,
    #[serde(default)]
    related_content: RelatedContent,
}

#[derive(Default, Deserialize)]
struct Discography {
    #[serde(default)]
    albums: Option<DiscographySection>,
    #[serde(default)]
    singles: Option<DiscographySection>,
    #[serde(default)]
    compilations: Option<DiscographySection>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RelatedContent {
    #[serde(default)]
    appears_on: Option<DiscographySection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscographySection {
    #[serde(default)]
    total_count: i64,
    #[serde(default)]
    items: Vec<ReleaseHolder>,
}

#[derive(Deserialize)]
struct ReleaseHolder {
    releases: Releases,
}

#[derive(Deserialize)]
struct Releases {
    #[serde(default)]
    items: Vec<Release>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    id: Arc<str>,
    name: Arc<str>,
    #[serde(default)]
    cover_art: CoverArt,
    #[serde(default)]
    date: Option<ReleaseDate>,
    #[serde(rename = "type", default)]
    release_type: Option<String>,
    #[serde(default)]
    artists: ReleaseArtists,
}

#[derive(Default, Deserialize)]
struct CoverArt {
    #[serde(default)]
    sources: Vector<Image>,
}

impl CoverArt {
    /// The sources, largest first, which is the order `Image::at_least_of_size`
    /// expects.  Pathfinder sends them in no particular order.
    fn images(&self) -> Vector<Image> {
        sorted_images(self.sources.clone())
    }
}

fn sorted_images(images: Vector<Image>) -> Vector<Image> {
    let mut images: Vec<Image> = images.into_iter().collect();
    images.sort_by_key(|image| std::cmp::Reverse(image.width.unwrap_or(0)));
    images.into_iter().collect()
}

// An album in a pathfinder list (library, search).  `date` is either an ISO
// string with a precision, or just a year.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerAlbumEntity {
    uri: String,
    #[serde(default)]
    name: Arc<str>,
    #[serde(default)]
    artists: ReleaseArtists,
    #[serde(default)]
    cover_art: CoverArt,
    date: Option<PartnerDate>,
    #[serde(rename = "type")]
    album_type: Option<String>,
}

impl PartnerAlbumEntity {
    fn to_album(&self) -> Album {
        let (release_date, release_date_precision) = self
            .date
            .as_ref()
            .map(PartnerDate::to_date)
            .unwrap_or((None, None));
        Album {
            id: uri_id(&self.uri),
            name: self.name.clone(),
            album_type: album_type(self.album_type.as_deref()),
            images: self.cover_art.images(),
            artists: self.artists.to_links(),
            copyrights: Vector::new(),
            label: "".into(),
            tracks: Vector::new(),
            release_date,
            release_date_precision,
        }
    }
}

fn album_type(kind: Option<&str>) -> AlbumType {
    match kind {
        Some("SINGLE") | Some("EP") => AlbumType::Single,
        Some("COMPILATION") => AlbumType::Compilation,
        _ => AlbumType::Album,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerDate {
    iso_string: Option<String>,
    precision: Option<String>,
    year: Option<i32>,
}

impl PartnerDate {
    fn to_date(&self) -> (Option<Date>, Option<DatePrecision>) {
        // "2024-11-07T00:00:00Z": only the date part matters.
        let mut parts = self
            .iso_string
            .as_deref()
            .unwrap_or_default()
            .split(['-', 'T']);
        let year = parts
            .next()
            .and_then(|year| year.parse().ok())
            .or(self.year);
        let month = parts.next().and_then(|month| month.parse().ok());
        let day = parts.next().and_then(|day| day.parse().ok());
        let precision = match self.precision.as_deref() {
            Some("YEAR") => Some("YEAR"),
            Some("MONTH") => Some("MONTH"),
            Some(_) => Some("DAY"),
            None if self.year.is_some() => Some("YEAR"),
            None => None,
        };
        ReleaseDate {
            year,
            month,
            day,
            precision: precision.map(String::from),
        }
        .to_date()
    }
}

// An artist in a pathfinder list (library, search, top artists).
#[derive(Deserialize)]
struct PartnerArtist {
    uri: String,
    profile: ReleaseArtistProfile,
    visuals: Option<PartnerVisuals>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerVisuals {
    avatar_image: Option<CoverArt>,
}

impl PartnerArtist {
    fn to_artist(&self) -> Artist {
        Artist {
            id: uri_id(&self.uri),
            name: self.profile.name.clone(),
            images: self
                .visuals
                .as_ref()
                .and_then(|visuals| visuals.avatar_image.as_ref())
                .map(CoverArt::images)
                .unwrap_or_default(),
        }
    }
}

/// Any entity a pathfinder list can hold, told apart by `__typename`.
/// Anything psst doesn't show (pre-releases, genres, unavailable items)
/// becomes `Other`.
#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum PartnerEntity {
    Track(Box<PartnerTrack>),
    Album(Box<PartnerAlbumEntity>),
    Artist(Box<PartnerArtist>),
    Playlist(Box<PartnerPlaylist>),
    Podcast(Box<PartnerShow>),
    #[serde(other)]
    Other,
}

/// `{ "data": ... }`, the wrapper around every pathfinder list item.
#[derive(Deserialize)]
struct Wrapped<T> {
    data: T,
}

// A page of `searchDesktop` results.  Tracks have one more level of nesting
// than the other kinds.
#[derive(Deserialize)]
struct SearchPage<T> {
    #[serde(default = "Vec::new")]
    items: Vec<T>,
}

impl<T> Default for SearchPage<T> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

#[derive(Deserialize)]
struct SearchResponse {
    data: SearchData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchData {
    search_v2: SearchV2,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchV2 {
    #[serde(default)]
    tracks_v2: SearchPage<SearchTrackItem>,
    #[serde(default)]
    albums_v2: SearchPage<Wrapped<PartnerEntity>>,
    #[serde(default)]
    artists: SearchPage<Wrapped<PartnerEntity>>,
    #[serde(default)]
    playlists: SearchPage<Wrapped<PartnerEntity>>,
    #[serde(default)]
    podcasts: SearchPage<Wrapped<PartnerEntity>>,
}

#[derive(Deserialize)]
struct SearchTrackItem {
    item: Wrapped<PartnerEntity>,
}

// A show in a pathfinder list or page.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerShow {
    uri: String,
    #[serde(default)]
    name: Arc<str>,
    #[serde(default)]
    cover_art: CoverArt,
    publisher: Option<PartnerPublisher>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct PartnerPublisher {
    #[serde(default)]
    name: Arc<str>,
}

impl PartnerShow {
    fn to_show(&self) -> Show {
        Show {
            id: uri_id(&self.uri),
            name: self.name.clone(),
            images: self.cover_art.images(),
            publisher: self
                .publisher
                .as_ref()
                .map_or_else(|| "".into(), |publisher| publisher.name.clone()),
            description: sanitize_html_string(self.description.as_deref().unwrap_or_default()),
            total_episodes: None,
        }
    }
}

#[derive(Deserialize)]
struct ReleaseDate {
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    month: Option<u8>,
    #[serde(default)]
    day: Option<u8>,
    #[serde(default)]
    precision: Option<String>,
}

#[derive(Default, Deserialize)]
struct ReleaseArtists {
    #[serde(default)]
    items: Vec<ReleaseArtist>,
}

impl ReleaseArtists {
    fn to_links(&self) -> Vector<ArtistLink> {
        self.items
            .iter()
            .map(|artist| ArtistLink {
                id: uri_id(&artist.uri),
                name: artist.profile.name.clone(),
            })
            .collect()
    }
}

/// The bare ID at the end of a `spotify:kind:id` URI.
fn uri_id(uri: &str) -> Arc<str> {
    uri.rsplit(':').next().unwrap_or_default().into()
}

#[derive(Deserialize)]
struct ReleaseArtist {
    uri: String,
    profile: ReleaseArtistProfile,
}

#[derive(Deserialize)]
struct ReleaseArtistProfile {
    name: Arc<str>,
}

impl Release {
    fn to_album(&self, default_type: AlbumType) -> Album {
        let album_type = match self.release_type.as_deref() {
            Some("ALBUM") => AlbumType::Album,
            Some("SINGLE") => AlbumType::Single,
            Some("COMPILATION") => AlbumType::Compilation,
            _ => default_type,
        };
        let (release_date, release_date_precision) = self
            .date
            .as_ref()
            .map(ReleaseDate::to_date)
            .unwrap_or((None, None));

        Album {
            id: self.id.clone(),
            name: self.name.clone(),
            album_type,
            images: self.cover_art.sources.clone(),
            artists: self.artists.to_links(),
            copyrights: Vector::new(),
            label: "".into(),
            tracks: Vector::new(),
            release_date,
            release_date_precision,
        }
    }
}

impl ReleaseDate {
    fn to_date(&self) -> (Option<Date>, Option<DatePrecision>) {
        let precision = match self.precision.as_deref() {
            Some("DAY") => Some(DatePrecision::Day),
            Some("MONTH") => Some(DatePrecision::Month),
            Some("YEAR") => Some(DatePrecision::Year),
            _ => None,
        };
        // Only the year is required; month/day default to 1 so we can still form
        // a valid `Date` even when precision is coarser than a full day.
        let date = self.year.and_then(|year| {
            let month = self
                .month
                .and_then(|month| Month::try_from(month).ok())
                .unwrap_or(Month::January);
            let day = self.day.filter(|day| *day >= 1).unwrap_or(1);
            Date::from_calendar_date(year, month, day).ok()
        });
        (date, precision)
    }
}

/// Artist endpoints.
impl WebApi {
    /// An artist's name and picture, for opening a link to them.
    pub fn get_artist(&self, id: &str) -> Result<Artist, Error> {
        #[derive(Deserialize)]
        struct Response {
            data: ResponseData,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ResponseData {
            artist_union: ArtistUnion,
        }
        #[derive(Deserialize)]
        struct ArtistUnion {
            profile: Option<ReleaseArtistProfile>,
            visuals: Option<PartnerVisuals>,
        }

        let variables = json!({ "uri": format!("spotify:artist:{id}") });
        let response: Response = self.query(pathfinder::ARTIST_MINIMAL, variables)?;
        let union = response.data.artist_union;
        let profile = union
            .profile
            .ok_or_else(|| Error::WebApiError(format!("Artist {id} not found")))?;
        Ok(PartnerArtist {
            uri: id.to_string(),
            profile,
            visuals: union.visuals,
        }
        .to_artist())
    }

    // Albums, singles, compilations and appears-on each come from a separate
    // pathfinder discography operation on `api-partner.spotify.com`, paginated
    // independently.
    pub fn get_artist_albums(&self, id: &str) -> Result<ArtistAlbums, Error> {
        Ok(ArtistAlbums {
            albums: self.artist_releases(
                id,
                pathfinder::ARTIST_ALBUMS,
                true,
                AlbumType::Album,
                |union| union.discography.albums.as_ref(),
            )?,
            singles: self.artist_releases(
                id,
                pathfinder::ARTIST_SINGLES,
                true,
                AlbumType::Single,
                |union| union.discography.singles.as_ref(),
            )?,
            compilations: self.artist_releases(
                id,
                pathfinder::ARTIST_COMPILATIONS,
                true,
                AlbumType::Compilation,
                |union| union.discography.compilations.as_ref(),
            )?,
            appears_on: self.artist_releases(
                id,
                pathfinder::ARTIST_APPEARS_ON,
                false,
                AlbumType::Album,
                |union| union.related_content.appears_on.as_ref(),
            )?,
        })
    }

    /// Fetch one discography section, paging until `totalCount` is exhausted.
    /// `select` picks the section out of the response, `default_type` fills in
    /// releases that omit their `type`, and `order` sends `DATE_DESC` (which the
    /// appears-on operation rejects).
    fn artist_releases(
        &self,
        id: &str,
        query: Query,
        order: bool,
        default_type: AlbumType,
        select: impl Fn(&DiscographyUnion) -> Option<&DiscographySection>,
    ) -> Result<Vector<Arc<Album>>, Error> {
        const PAGE: usize = 50;

        let mut releases = Vector::new();
        let mut offset = 0;
        loop {
            let mut variables = json!({
                "uri": format!("spotify:artist:{id}"),
                "offset": offset,
                "limit": PAGE,
            });
            if order {
                variables["order"] = json!("DATE_DESC");
            }
            let response: DiscographyResponse = self.query(query, variables)?;
            let union = response.data.artist_union;
            let Some(section) = select(&union) else {
                break;
            };

            for holder in &section.items {
                if let Some(release) = holder.releases.items.first() {
                    releases.push_back(Arc::new(release.to_album(default_type.clone())));
                }
            }

            offset += PAGE;
            if section.items.is_empty() || offset >= section.total_count.max(0) as usize {
                break;
            }
        }
        Ok(releases)
    }

    // Artist bio, stats, image, external links and related artists, from the
    // pathfinder GraphQL `queryArtistOverview` operation.  One response feeds
    // the whole artist page, so it is fetched, cached and parsed as one.
    pub fn get_artist_overview(&self, id: &str) -> Result<Cached<ArtistOverview>, Error> {
        #[derive(Clone, Data, Deserialize)]
        struct Welcome {
            data: WelcomeData,
        }
        #[derive(Clone, Data, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct WelcomeData {
            artist_union: ArtistUnion,
        }
        // Sparse artists (no monthly listeners yet) omit `profile`, `stats`,
        // `visuals` and `relatedContent` entirely, so every branch must
        // tolerate their absence.
        #[derive(Clone, Data, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ArtistUnion {
            profile: Option<Profile>,
            stats: Option<Stats>,
            visuals: Option<Visuals>,
            related_content: Option<RelatedContent>,
        }
        #[derive(Clone, Data, Default, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Profile {
            biography: Option<Biography>,
            #[serde(default)]
            external_links: ExternalLinks,
        }
        #[derive(Clone, Data, Deserialize)]
        struct Biography {
            text: Option<String>,
        }
        #[derive(Clone, Data, Default, Deserialize)]
        struct ExternalLinks {
            #[serde(default)]
            items: Vector<ExternalLinksItem>,
        }
        #[derive(Clone, Data, Deserialize)]
        struct ExternalLinksItem {
            url: String,
        }
        // Individual counters can also be null even when `stats` is present.
        #[derive(Clone, Data, Default, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Stats {
            followers: Option<i64>,
            monthly_listeners: Option<i64>,
            world_rank: Option<i64>,
        }
        #[derive(Clone, Data, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Visuals {
            avatar_image: Option<AvatarImage>,
        }
        #[derive(Clone, Data, Deserialize)]
        struct AvatarImage {
            #[serde(default)]
            sources: Vector<Image>,
        }
        #[derive(Clone, Data, Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RelatedContent {
            #[serde(default)]
            related_artists: RelatedArtists,
        }
        #[derive(Clone, Data, Default, Deserialize)]
        struct RelatedArtists {
            #[serde(default)]
            items: Vector<RelatedArtist>,
        }
        // Related artists carry the same `visuals` shape as the artist itself.
        #[derive(Clone, Data, Deserialize)]
        struct RelatedArtist {
            id: Arc<str>,
            profile: RelatedProfile,
            visuals: Option<Visuals>,
        }
        #[derive(Clone, Data, Deserialize)]
        struct RelatedProfile {
            name: Arc<str>,
        }

        let variables = json!({
            "locale": "",
            "uri": format!("spotify:artist:{id}"),
        });
        // The cache has no versioning, so the bucket name is effectively the
        // schema version: changing the shape parsed here needs a new one.
        let result: Cached<Welcome> = self.query_cached(
            pathfinder::ARTIST_OVERVIEW,
            variables,
            "artist-overview",
            id,
        )?;
        Ok(result.map(|welcome| {
            let union = welcome.data.artist_union;

            let main_image = union
                .visuals
                .and_then(|visuals| visuals.avatar_image)
                .and_then(|image| image.sources.into_iter().next())
                .map(|source| source.url)
                .unwrap_or_else(|| Arc::from(""));

            let profile = union.profile.unwrap_or_default();
            let stats = union.stats.unwrap_or_default();

            let bio = profile
                .biography
                .and_then(|biography| biography.text)
                .map(|text| {
                    let sanitized = sanitize_str(&DEFAULT, &text).unwrap_or_default();
                    sanitized.replace("&amp;", "&")
                })
                .unwrap_or_default();

            let artist_links = profile
                .external_links
                .items
                .into_iter()
                .map(|link| link.url)
                .collect();

            let related = union
                .related_content
                .map(|content| content.related_artists.items)
                .unwrap_or_default()
                .into_iter()
                .map(|artist| Artist {
                    id: artist.id,
                    name: artist.profile.name,
                    images: artist
                        .visuals
                        .and_then(|visuals| visuals.avatar_image)
                        .map(|image| image.sources)
                        .unwrap_or_default(),
                })
                .collect();

            ArtistOverview {
                info: ArtistInfo {
                    main_image,
                    stats: ArtistStats {
                        followers: stats.followers.unwrap_or(0),
                        monthly_listeners: stats.monthly_listeners.unwrap_or(0),
                        world_rank: stats.world_rank.unwrap_or(0),
                    },
                    bio,
                    artist_links,
                },
                related,
            }
        }))
    }
}

// `getAlbum` / `queryAlbumTracks` response.
#[derive(Deserialize)]
struct AlbumResponse {
    data: AlbumResponseData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumResponseData {
    album_union: AlbumUnion,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum AlbumUnion {
    Album(Box<PartnerAlbumPage>),
    #[serde(other)]
    NotFound,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerAlbumPage {
    #[serde(flatten)]
    album: PartnerAlbumEntity,
    label: Option<Arc<str>>,
    copyright: Option<PartnerCopyrights>,
    #[serde(default)]
    tracks_v2: PartnerAlbumTracks,
}

#[derive(Deserialize)]
struct PartnerCopyrights {
    #[serde(default)]
    items: Vec<PartnerCopyright>,
}

#[derive(Deserialize)]
struct PartnerCopyright {
    #[serde(default)]
    text: Arc<str>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerAlbumTracks {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    items: Vec<PartnerAlbumTrack>,
}

#[derive(Deserialize)]
struct PartnerAlbumTrack {
    track: Option<PartnerTrack>,
}

/// Album endpoints.
impl WebApi {
    fn fetch_album(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<PartnerAlbumPage, Error> {
        let query = if offset == 0 {
            pathfinder::ALBUM
        } else {
            pathfinder::ALBUM_TRACKS
        };
        let variables = json!({
            "uri": format!("spotify:album:{id}"),
            "locale": "",
            "offset": offset,
            "limit": limit,
        });
        let response: AlbumResponse = self.query(query, variables)?;
        match response.data.album_union {
            AlbumUnion::Album(album) => Ok(*album),
            AlbumUnion::NotFound => Err(Error::WebApiError(format!("Album {id} not found"))),
        }
    }

    pub fn get_album(&self, id: &str) -> Result<Cached<Arc<Album>>, Error> {
        const PAGE: usize = 50;

        let page = self.fetch_album(id, 0, PAGE)?;
        let mut album = page.album.to_album();
        album.label = page.label.unwrap_or_else(|| "".into());
        album.copyrights = page
            .copyright
            .map(|copyright| copyright.items)
            .unwrap_or_default()
            .into_iter()
            .map(|copyright| Copyright {
                text: copyright.text,
                kind: match copyright.kind.as_deref() {
                    Some("P") => CopyrightType::Performance,
                    _ => CopyrightType::Copyright,
                },
            })
            .collect();

        let total = page.tracks_v2.total_count;
        let mut items = page.tracks_v2.items;
        while items.len() < total {
            let more = self.fetch_album(id, items.len(), PAGE)?.tracks_v2.items;
            if more.is_empty() {
                break;
            }
            items.extend(more);
        }
        album.tracks = items
            .into_iter()
            .filter_map(|item| item.track)
            .enumerate()
            .filter_map(|(pos, track)| track.to_track(pos).map(Arc::new))
            .collect();
        Ok(Cached::fresh(Arc::new(album)))
    }
}

// `queryShowMetadataV2` / `queryPodcastEpisodes` response.
#[derive(Deserialize)]
struct ShowResponse {
    data: ShowResponseData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShowResponseData {
    podcast_union_v2: ShowUnion,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum ShowUnion {
    Podcast(Box<PartnerShowPage>),
    #[serde(other)]
    NotFound,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerShowPage {
    #[serde(flatten)]
    show: PartnerShow,
    episodes_v2: Option<PartnerEpisodes>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerEpisodes {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    items: Vec<PartnerEpisodeItem>,
}

#[derive(Deserialize)]
struct PartnerEpisodeItem {
    entity: Wrapped<PartnerEpisodeEntity>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum PartnerEpisodeEntity {
    Episode(Box<PartnerEpisode>),
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerEpisode {
    uri: String,
    #[serde(default)]
    name: Arc<str>,
    description: Option<String>,
    duration: Option<PartnerDuration>,
    #[serde(default)]
    cover_art: CoverArt,
    release_date: Option<PartnerDate>,
    played_state: Option<PartnerPlayedState>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerPlayedState {
    #[serde(default)]
    play_position_milliseconds: u64,
    #[serde(default)]
    state: String,
}

impl PartnerEpisode {
    fn to_episode(&self, show: &ShowLink) -> Option<Episode> {
        let id = ItemId::from_base62(&uri_id(&self.uri), ItemIdType::Podcast)?;
        let (release_date, release_date_precision) = self
            .release_date
            .as_ref()
            .map(PartnerDate::to_date)
            .unwrap_or((None, None));
        Some(Episode {
            id: EpisodeId(id),
            name: self.name.clone(),
            show: show.clone(),
            images: self.cover_art.images(),
            description: sanitize_html_string(self.description.as_deref().unwrap_or_default()),
            languages: Vector::new(),
            duration: Duration::from_millis(
                self.duration.as_ref().map_or(0, |d| d.total_milliseconds),
            ),
            release_date,
            release_date_precision,
            resume_point: self.played_state.as_ref().map(|played| ResumePoint {
                fully_played: played.state == "COMPLETED",
                resume_position: Duration::from_millis(played.play_position_milliseconds),
            }),
        })
    }
}

/// Show endpoints. (Podcasts)
impl WebApi {
    fn fetch_show(
        &self,
        query: Query,
        variables: serde_json::Value,
    ) -> Result<PartnerShowPage, Error> {
        let response: ShowResponse = self.query(query, variables)?;
        match response.data.podcast_union_v2 {
            ShowUnion::Podcast(show) => Ok(*show),
            ShowUnion::NotFound => Err(Error::WebApiError("Show not found".to_string())),
        }
    }

    pub fn get_show(&self, id: &str) -> Result<Cached<Arc<Show>>, Error> {
        let variables = json!({
            "uri": format!("spotify:show:{id}"),
            "includeContentCapabilityTrait": false,
            "includeEpisodeContentRatingsV2": false,
        });
        let page = self.fetch_show(pathfinder::SHOW, variables)?;
        let mut show = page.show.to_show();
        show.total_episodes = page.episodes_v2.map(|episodes| episodes.total_count);
        Ok(Cached::fresh(Arc::new(show)))
    }

    pub fn get_show_episodes(&self, link: &ShowLink) -> Result<Vector<Arc<Episode>>, Error> {
        let items = self.load_by_offset(50, |offset, limit| {
            let variables = json!({
                "uri": format!("spotify:show:{}", link.id),
                "offset": offset,
                "limit": limit,
                "includeEpisodeContentRatingsV2": false,
            });
            let episodes = self
                .fetch_show(pathfinder::SHOW_EPISODES, variables)?
                .episodes_v2
                .ok_or_else(|| Error::WebApiError("Show has no episode list".to_string()))?;
            Ok((episodes.items, episodes.total_count))
        })?;
        Ok(items
            .into_iter()
            .filter_map(|item| match item.entity.data {
                PartnerEpisodeEntity::Episode(episode) => episode.to_episode(link).map(Arc::new),
                PartnerEpisodeEntity::Other => None,
            })
            .collect())
    }
}

/// Track endpoints.
impl WebApi {
    pub fn get_track_credits(&self, track_id: &str) -> Result<TrackCredits, Error> {
        let request = &RequestBuilder::new(
            format!("track-credits-view/v0/experimental/{track_id}/credits"),
            Method::Get,
            None,
        )
        .set_base_uri("spclient.wg.spotify.com")
        .partner_auth();
        let result: TrackCredits = self.load(request)?;
        Ok(result)
    }

    pub fn get_lyrics(&self, track_id: String) -> Result<Vector<TrackLines>, Error> {
        #[derive(Default, Debug, Clone, PartialEq, Deserialize, Data)]
        #[serde(rename_all = "camelCase")]
        pub struct Root {
            pub lyrics: Lyrics,
        }

        #[derive(Default, Debug, Clone, PartialEq, Deserialize, Data)]
        #[serde(rename_all = "camelCase")]
        pub struct Lyrics {
            pub lines: Vector<TrackLines>,
            pub provider: String,
            pub provider_lyrics_id: String,
        }

        let request = &RequestBuilder::new(
            format!("color-lyrics/v2/track/{track_id}"),
            Method::Get,
            None,
        )
        .set_base_uri("spclient.wg.spotify.com")
        .partner_auth()
        .query("format", "json")
        .query("vocalRemoval", "false")
        .query("market", "from_token")
        .header("app-platform", "WebPlayer");

        let lyrics: Cached<Root> = self.load_cached(request, "lyrics", &track_id)?;
        Ok(lyrics.data.lyrics.lines)
    }
}

/// Library endpoints.
impl WebApi {
    /// Add `uri` to the user's library, or take it out.
    fn set_saved(&self, uri: &str, saved: bool) -> Result<(), Error> {
        let query = if saved {
            pathfinder::ADD_TO_LIBRARY
        } else {
            pathfinder::REMOVE_FROM_LIBRARY
        };
        let variables = json!({ "libraryItemUris": [uri], "interactionId": null });
        self.query::<serde_json::Value>(query, variables)?;
        Ok(())
    }

    pub fn get_saved_albums(&self) -> Result<Vector<Arc<Album>>, Error> {
        Ok(self
            .library_items("Albums")?
            .into_iter()
            .filter_map(|entity| match entity {
                LibraryEntity::Album(album) => Some(Arc::new(album.to_album())),
                _ => None,
            })
            .collect())
    }

    pub fn save_album(&self, id: &str) -> Result<(), Error> {
        self.set_saved(&format!("spotify:album:{id}"), true)
    }

    pub fn unsave_album(&self, id: &str) -> Result<(), Error> {
        self.set_saved(&format!("spotify:album:{id}"), false)
    }

    pub fn get_saved_tracks(&self) -> Result<Vector<Arc<Track>>, Error> {
        let items = self.load_by_offset(50, |offset, limit| {
            let variables = json!({ "offset": offset, "limit": limit });
            let response: SavedTracksResponse = self.query(pathfinder::SAVED_TRACKS, variables)?;
            let page = response.data.me.library.tracks;
            Ok((page.items, page.total_count))
        })?;
        Ok(items
            .into_iter()
            .filter_map(|item| {
                let mut track = item.track.data?;
                track.uri = item.track.uri;
                Some(track)
            })
            .enumerate()
            .filter_map(|(pos, track)| track.to_track(pos).map(Arc::new))
            .collect())
    }

    pub fn get_saved_shows(&self) -> Result<Vector<Arc<Show>>, Error> {
        Ok(self
            .library_items("Podcasts & Shows")?
            .into_iter()
            .filter_map(|entity| match entity {
                LibraryEntity::Podcast(show) => Some(Arc::new(show.to_show())),
                _ => None,
            })
            .collect())
    }

    pub fn save_track(&self, id: &str) -> Result<(), Error> {
        self.set_saved(&format!("spotify:track:{id}"), true)
    }

    pub fn unsave_track(&self, id: &str) -> Result<(), Error> {
        self.set_saved(&format!("spotify:track:{id}"), false)
    }

    pub fn save_show(&self, id: &str) -> Result<(), Error> {
        self.set_saved(&format!("spotify:show:{id}"), true)
    }

    pub fn unsave_show(&self, id: &str) -> Result<(), Error> {
        self.set_saved(&format!("spotify:show:{id}"), false)
    }
}

/// View endpoints.
impl WebApi {
    /// Country (from the session) and IANA time zone for the home sections.
    fn get_user_info(&self) -> (String, String) {
        let country = self
            .session
            .lock()
            .as_ref()
            .and_then(|session| session.connected().ok()?.get_country_code())
            .unwrap_or_else(|| "US".to_string());
        let time_zone = iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_string());
        (country, time_zone)
    }

    pub fn get_section(&self, section_uri: &str) -> Result<MixedView, Error> {
        let (country, time_zone) = self.get_user_info();
        // `sp_t` is the web player's device cookie; the desktop client sends
        // an empty one, and so does psst.
        let variables = json!({
            "sectionItemsLimit": 20,
            "sectionItemsOffset": 0,
            "sp_t": "",
            "timeZone": time_zone,
            "country": country,
            "uri": section_uri
        });
        self.load_and_return_home_section(variables)
    }

    /// The shortcuts grid at the top of Home (DJ, Daily Mixes, recently played).
    pub fn get_home_shortcuts(&self) -> Result<Vector<HomeShortcut>, Error> {
        let (_, time_zone) = self.get_user_info();
        let variables = json!({
            "timeZone": time_zone,
            "sp_t": "",
            "facet": "",
            "sectionItemsLimit": 10,
            "homeEndUserIntegration": "INTEGRATION_WEB_PLAYER",
            "includeHomeChapterVideoCards": false,
            "includeEpisodeContentRatingsV2": false
        });
        let response: HomeResponse = self.query(pathfinder::HOME, variables).inspect_err(|e| {
            info!("Error loading home shortcuts: {e}");
        })?;
        Ok(parse_home_shortcuts(&response))
    }

    pub fn get_made_for_you(&self) -> Result<MixedView, Error> {
        // 0JQ5DAUnp4wcj0bCb3wh3S -> Made for you
        self.get_section("spotify:section:0JQ5DAUnp4wcj0bCb3wh3S")
    }

    pub fn get_top_mixes(&self) -> Result<MixedView, Error> {
        // 0JQ5DAnM3wGh0gz1MXnu89 -> Top mixes
        self.get_section("spotify:section:0JQ5DAnM3wGh0gz1MXnu89")
    }

    pub fn recommended_stations(&self) -> Result<MixedView, Error> {
        // 0JQ5DAnM3wGh0gz1MXnu3R -> Recommended stations
        self.get_section("spotify:section:0JQ5DAnM3wGh0gz1MXnu3R")
    }

    pub fn uniquely_yours(&self) -> Result<MixedView, Error> {
        // 0JQ5DAUnp4wcj0bCb3wh3S -> Uniquely yours
        self.get_section("spotify:section:0JQ5DAUnp4wcj0bCb3wh3S")
    }

    pub fn best_of_artists(&self) -> Result<MixedView, Error> {
        // 0JQ5DAnM3wGh0gz1MXnu3n -> Best of artists
        self.get_section("spotify:section:0JQ5DAnM3wGh0gz1MXnu3n")
    }

    // Need to make a mix of it!
    pub fn jump_back_in(&self) -> Result<MixedView, Error> {
        // 0JQ5DAIiKWzVFULQfUm85X -> Jump back in
        self.get_section("spotify:section:0JQ5DAIiKWzVFULQfUm85X")
    }

    // Shows
    pub fn your_shows(&self) -> Result<MixedView, Error> {
        // 0JQ5DAnM3wGh0gz1MXnu3N -> Your shows
        self.get_section("spotify:section:0JQ5DAnM3wGh0gz1MXnu3N")
    }

    pub fn shows_that_you_might_like(&self) -> Result<MixedView, Error> {
        // 0JQ5DAnM3wGh0gz1MXnu3P -> Shows that you might like
        self.get_section("spotify:section:0JQ5DAnM3wGh0gz1MXnu3P")
    }
}

// `fetchPlaylist` response.  Spotify-generated playlists leave many fields
// unset, so everything the UI can do without is optional.
#[derive(Deserialize)]
struct FetchPlaylistResponse {
    data: FetchPlaylistData,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchPlaylistData {
    playlist_v2: PartnerPlaylist,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerPlaylist {
    uri: String,
    #[serde(default)]
    name: Arc<str>,
    description: Option<String>,
    #[serde(default)]
    images: PartnerImages,
    owner_v2: Option<PartnerOwner>,
    #[serde(default)]
    collaborative: bool,
    // Only `fetchPlaylist` sends the items; library and search lists don't.
    content: Option<PartnerContent>,
}

#[derive(Default, Deserialize)]
struct PartnerImages {
    #[serde(default)]
    items: Vec<CoverArt>,
}

#[derive(Deserialize)]
struct PartnerOwner {
    data: PartnerOwnerData,
}

#[derive(Deserialize)]
struct PartnerOwnerData {
    #[serde(default)]
    username: Arc<str>,
    #[serde(default)]
    name: Arc<str>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerContent {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    items: Vec<PartnerContentItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerContentItem {
    item_v2: Option<PartnerItem>,
}

// Episodes fall into `Unsupported` instead of failing the page.
#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum PartnerItem {
    #[serde(rename = "TrackResponseWrapper")]
    Track { data: Box<PartnerTrack> },
    #[serde(rename = "LocalTrackResponseWrapper")]
    LocalTrack { data: PartnerLocalTrack },
    #[serde(other)]
    Unsupported,
}

// A file from the user's own computer, which Spotify only knows by its tags.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerLocalTrack {
    #[serde(default)]
    name: Arc<str>,
    album_name: Option<Arc<str>>,
    artist_name: Option<Arc<str>>,
    local_track_duration: Option<PartnerDuration>,
}

impl PartnerLocalTrack {
    /// The shape `LocalTrackManager::find_local_track` matches on.
    fn to_json(&self) -> serde_json::Value {
        json!({
            "name": self.name,
            "album": self.album_name.as_ref().map(|name| json!({ "name": name })),
            "artists": self
                .artist_name
                .iter()
                .map(|name| json!({ "name": name }))
                .collect::<Vec<_>>(),
            "duration_ms": self
                .local_track_duration
                .as_ref()
                .map_or(0, |d| d.total_milliseconds),
            "disc_number": 0,
            "track_number": 0,
            "explicit": false,
            "is_local": true,
            "popularity": null,
        })
    }
}

// A track in any pathfinder response.  Playlists call the duration
// `trackDuration`, everything else `duration`.  Saved tracks leave out `uri`;
// their wrapper has it as `_uri` instead.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerTrack {
    #[serde(default)]
    uri: String,
    #[serde(default)]
    name: Arc<str>,
    #[serde(alias = "duration")]
    track_duration: Option<PartnerDuration>,
    album_of_track: Option<PartnerAlbum>,
    #[serde(default)]
    artists: ReleaseArtists,
    #[serde(default)]
    disc_number: usize,
    #[serde(default)]
    track_number: usize,
    playability: Option<PartnerPlayability>,
    content_rating: Option<PartnerContentRating>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerDuration {
    total_milliseconds: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartnerAlbum {
    uri: String,
    #[serde(default)]
    name: Arc<str>,
    #[serde(default)]
    cover_art: CoverArt,
}

#[derive(Deserialize)]
struct PartnerPlayability {
    #[serde(default)]
    playable: bool,
}

#[derive(Deserialize)]
struct PartnerContentRating {
    #[serde(default)]
    label: String,
}

impl PartnerPlaylist {
    fn to_playlist(&self) -> Playlist {
        Playlist {
            id: uri_id(&self.uri),
            name: self.name.clone(),
            images: Some(sorted_images(
                self.images
                    .items
                    .iter()
                    .flat_map(|image| image.sources.iter().cloned())
                    .collect(),
            )),
            description: sanitize_html_string(self.description.as_deref().unwrap_or_default()),
            track_count: self.content.as_ref().map(|content| content.total_count),
            owner: self.owner_v2.as_ref().map_or_else(
                || PublicUser {
                    id: "".into(),
                    display_name: "".into(),
                },
                |owner| PublicUser {
                    id: owner.data.username.clone(),
                    display_name: owner.data.name.clone(),
                },
            ),
            collaborative: self.collaborative,
            public: None,
        }
    }
}

impl PartnerTrack {
    fn to_track(&self, track_pos: usize) -> Option<Track> {
        Some(Track {
            id: TrackId::try_from(uri_id(&self.uri).to_string()).ok()?,
            name: self.name.clone(),
            album: self.album_of_track.as_ref().map(|album| AlbumLink {
                id: uri_id(&album.uri),
                name: album.name.clone(),
                images: album.cover_art.images(),
            }),
            artists: self.artists.to_links(),
            duration: Duration::from_millis(
                self.track_duration
                    .as_ref()
                    .map_or(0, |d| d.total_milliseconds),
            ),
            disc_number: self.disc_number,
            track_number: self.track_number,
            explicit: self
                .content_rating
                .as_ref()
                .is_some_and(|rating| rating.label != "NONE"),
            is_local: false,
            local_path: None,
            is_playable: self.playability.as_ref().map(|p| p.playable),
            popularity: None,
            track_pos,
            lyrics: None,
        })
    }
}

// `libraryV3` response: one page of the user's library, of one kind.
#[derive(Deserialize)]
struct LibraryResponse {
    data: LibraryData,
}

#[derive(Deserialize)]
struct LibraryData {
    me: LibraryMe,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LibraryMe {
    library_v3: LibraryPage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LibraryPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    items: Vec<LibraryItem>,
}

#[derive(Deserialize)]
struct LibraryItem {
    item: LibraryItemWrapper,
}

#[derive(Deserialize)]
struct LibraryItemWrapper {
    data: LibraryEntity,
}

// Liked Songs, folders and anything unavailable fall into `Other`.
#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum LibraryEntity {
    Playlist(Box<PartnerPlaylist>),
    Album(Box<PartnerAlbumEntity>),
    Podcast(Box<PartnerShow>),
    #[serde(other)]
    Other,
}

// `fetchLibraryTracks` response: one page of Liked Songs.
#[derive(Deserialize)]
struct SavedTracksResponse {
    data: SavedTracksData,
}

#[derive(Deserialize)]
struct SavedTracksData {
    me: SavedTracksMe,
}

#[derive(Deserialize)]
struct SavedTracksMe {
    library: SavedTracksLibrary,
}

#[derive(Deserialize)]
struct SavedTracksLibrary {
    tracks: SavedTracksPage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedTracksPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    items: Vec<SavedTrackItem>,
}

#[derive(Deserialize)]
struct SavedTrackItem {
    track: SavedTrackWrapper,
}

#[derive(Deserialize)]
struct SavedTrackWrapper {
    #[serde(rename = "_uri")]
    uri: String,
    data: Option<PartnerTrack>,
}

/// Playlist endpoints.
impl WebApi {
    /// Every item in one section of the user's library.  `filter` is the
    /// section's name in Spotify's library view, like "Playlists".
    fn library_items(&self, filter: &str) -> Result<Vec<LibraryEntity>, Error> {
        self.load_by_offset(50, |offset, limit| {
            let variables = json!({
                "filters": [filter],
                "order": null,
                "textFilter": null,
                "features": [],
                "limit": limit,
                "offset": offset,
                "flatten": true,
                "expandedFolders": [],
                "folderUri": null,
                "includeFoldersWhenFlattening": false,
            });
            let response: LibraryResponse = self.query(pathfinder::LIBRARY, variables)?;
            let page = response.data.me.library_v3;
            let items = page.items.into_iter().map(|item| item.item.data).collect();
            Ok((items, page.total_count))
        })
    }

    /// Read one page of a playlist through pathfinder.  Development-mode apps
    /// get a 404 for Spotify-generated playlists and a 403 for other users'
    /// playlists on the Web API, but pathfinder serves both.
    fn fetch_playlist(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<PartnerPlaylist, Error> {
        let variables = json!({
            "uri": format!("spotify:playlist:{id}"),
            "offset": offset,
            "limit": limit,
        });
        let response: FetchPlaylistResponse = self.query(pathfinder::FETCH_PLAYLIST, variables)?;
        Ok(response.data.playlist_v2)
    }

    fn fetch_playlist_tracks(&self, id: &str) -> Result<Vector<Arc<Track>>, Error> {
        const PAGE: usize = 100;

        let mut tracks = Vector::new();
        let mut offset = 0;
        loop {
            let playlist = self.fetch_playlist(id, offset, PAGE)?;
            let content = playlist.content.unwrap_or_default();
            for item in &content.items {
                let track = match &item.item_v2 {
                    Some(PartnerItem::Track { data }) => data.to_track(tracks.len()).map(Arc::new),
                    Some(PartnerItem::LocalTrack { data }) => self
                        .local_track_manager
                        .lock()
                        .find_local_track(data.to_json())
                        .map(|mut track| {
                            Arc::make_mut(&mut track).track_pos = tracks.len();
                            track
                        }),
                    _ => None,
                };
                tracks.extend(track);
            }
            offset += PAGE;
            if content.items.is_empty() || offset >= content.total_count.min(self.paginated_limit) {
                break Ok(tracks);
            }
        }
    }

    /// The playlists in the user's library, most recently played first.
    pub fn get_playlists(&self) -> Result<Vector<Playlist>, Error> {
        Ok(self
            .library_items("Playlists")?
            .into_iter()
            .filter_map(|entity| match entity {
                LibraryEntity::Playlist(playlist) => Some(playlist.to_playlist()),
                _ => None,
            })
            .collect())
    }

    /// Send one change to Spotify's playlist service: `path` is a playlist
    /// (`playlist/{id}`) or the user's playlist list (`user/{name}/rootlist`).
    fn change_playlist(&self, path: &str, op: serde_json::Value) -> Result<(), Error> {
        let body = json!({
            "deltas": [{
                "ops": [op],
                "info": { "source": { "client": "WEBPLAYER" } },
            }],
            "wantResultingRevisions": false,
            "wantSyncResult": false,
            "nonces": [],
        });
        let request = &RequestBuilder::new(
            format!("playlist/v2/{path}/changes"),
            Method::Post,
            Some(body),
        )
        .set_base_uri("spclient.wg.spotify.com")
        .header("User-Agent", Self::user_agent())
        .partner_auth();
        self.send_empty_json(request)
    }

    /// An item to add to a playlist or the playlist list.
    fn playlist_item(uri: &str) -> serde_json::Value {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        json!({
            "uri": uri,
            "attributes": {
                "timestamp": timestamp.to_string(),
                "formatAttributes": [],
                "availableSignals": [],
            },
        })
    }

    /// The user's playlist list lives under their username.
    fn rootlist_path(&self) -> Result<String, Error> {
        let username = self.get_user_profile()?.id;
        Ok(format!("user/{}/rootlist", urlencoding::encode(&username)))
    }

    pub fn follow_playlist(&self, id: &str) -> Result<(), Error> {
        let item = Self::playlist_item(&format!("spotify:playlist:{id}"));
        self.change_playlist(
            &self.rootlist_path()?,
            json!({ "kind": "ADD", "add": { "addFirst": true, "items": [item] } }),
        )
    }

    pub fn unfollow_playlist(&self, id: &str) -> Result<(), Error> {
        self.change_playlist(
            &self.rootlist_path()?,
            json!({
                "kind": "REM",
                "rem": { "itemsAsKey": true, "items": [{ "uri": format!("spotify:playlist:{id}") }] },
            }),
        )
    }

    pub fn get_playlist(&self, id: &str) -> Result<Playlist, Error> {
        Ok(self.fetch_playlist(id, 0, 1)?.to_playlist())
    }

    pub fn get_playlist_tracks(&self, id: &str) -> Result<Vector<Arc<Track>>, Error> {
        self.fetch_playlist_tracks(id)
    }

    pub fn change_playlist_details(&self, id: &str, name: &str) -> Result<(), Error> {
        self.change_playlist(
            &format!("playlist/{id}"),
            json!({
                "kind": "UPDATE_LIST_ATTRIBUTES",
                "updateListAttributes": {
                    "newAttributes": {
                        "values": { "name": name, "formatAttributes": [], "pictureSize": [] },
                        "noValue": [],
                    },
                },
            }),
        )
    }

    pub fn add_track_to_playlist(&self, playlist_id: &str, track_uri: &str) -> Result<(), Error> {
        self.change_playlist(
            &format!("playlist/{playlist_id}"),
            json!({
                "kind": "ADD",
                "add": { "addLast": true, "items": [Self::playlist_item(track_uri)] },
            }),
        )
    }

    /// Remove every occurrence of `track_uri` from the playlist.
    pub fn remove_track_from_playlist(
        &self,
        playlist_id: &str,
        track_uri: &str,
    ) -> Result<(), Error> {
        self.change_playlist(
            &format!("playlist/{playlist_id}"),
            json!({
                "kind": "REM",
                "rem": { "itemsAsKey": true, "items": [{ "uri": track_uri }] },
            }),
        )
    }
}

/// Search endpoints.
impl WebApi {
    /// Search with Spotify's own `searchDesktop` query, which answers for
    /// every kind at once.  `limit` applies to each kind.
    pub fn search(
        &self,
        query: &str,
        topics: &[SearchTopic],
        limit: usize,
    ) -> Result<SearchResults, Error> {
        let variables = json!({
            "searchTerm": query,
            "offset": 0,
            "limit": limit,
            "numberOfTopResults": 5,
            "includeAudiobooks": false,
            "includeArtistHasConcertsField": false,
            "includePreReleases": false,
            "includeAlbumPreReleases": false,
            "includeAuthors": false,
            "includeEpisodeContentRatingsV2": false,
            "isPrefix": null,
            "sectionFilters": ["GENERIC"],
        });
        let response: SearchResponse = self.query(pathfinder::SEARCH, variables)?;
        let result = response.data.search_v2;

        let wants = |topic| topics.contains(&topic);
        let mut artists = Vector::new();
        let mut albums = Vector::new();
        let mut tracks = Vector::new();
        let mut playlists = Vector::new();
        let mut shows = Vector::new();
        let entities = result
            .tracks_v2
            .items
            .into_iter()
            .map(|item| item.item)
            .chain(result.albums_v2.items)
            .chain(result.artists.items)
            .chain(result.playlists.items)
            .chain(result.podcasts.items);
        for entity in entities {
            match entity.data {
                PartnerEntity::Track(track) if wants(SearchTopic::Track) => {
                    tracks.extend(track.to_track(tracks.len()).map(Arc::new));
                }
                PartnerEntity::Album(album) if wants(SearchTopic::Album) => {
                    albums.push_back(Arc::new(album.to_album()));
                }
                PartnerEntity::Artist(artist) if wants(SearchTopic::Artist) => {
                    artists.push_back(artist.to_artist());
                }
                PartnerEntity::Playlist(playlist) if wants(SearchTopic::Playlist) => {
                    playlists.push_back(playlist.to_playlist());
                }
                PartnerEntity::Podcast(show) if wants(SearchTopic::Show) => {
                    shows.push_back(Arc::new(show.to_show()));
                }
                _ => {}
            }
        }
        let topic = (topics.len() == 1).then_some(topics[0]);

        Ok(SearchResults {
            query: query.into(),
            topic,
            artists,
            albums,
            tracks,
            playlists,
            shows,
        })
    }

    pub fn load_spotify_link(&self, link: &SpotifyUrl) -> Result<Nav, Error> {
        let nav = match link {
            SpotifyUrl::Playlist(id) => Nav::PlaylistDetail(self.get_playlist(id)?.link()),
            SpotifyUrl::Artist(id) => Nav::ArtistDetail(self.get_artist(id)?.link()),
            SpotifyUrl::Album(id) => Nav::AlbumDetail(self.get_album(id)?.data.link(), None),
            SpotifyUrl::Show(id) => Nav::ShowDetail(self.get_show(id)?.data.link()),
            SpotifyUrl::Track(id) => {
                let track = self.get_track_metadata(id, 0)?;
                let album = track.album.clone().ok_or_else(|| {
                    Error::WebApiError("Track was found but has no album".to_string())
                })?;
                Nav::AlbumDetail(album, Some(track.id))
            }
        };
        Ok(nav)
    }
}

/// Recommendation endpoints.  Spotify's own API has no equivalent with tunable
/// audio features, so this is the one call left on the public Web API, and
/// it needs the user's Developer Client ID.
impl WebApi {
    // https://developer.spotify.com/documentation/web-api/reference/get-recommendations
    pub fn get_recommendations(
        &self,
        data: Arc<RecommendationsRequest>,
    ) -> Result<Recommendations, Error> {
        let seed_artists = data.seed_artists.iter().map(|link| &link.id).join(", ");
        let seed_tracks = data
            .seed_tracks
            .iter()
            .map(|track| track.0.to_base62())
            .join(", ");

        let mut request = RequestBuilder::new("v1/recommendations", Method::Get, None)
            .query("market", "from_token")
            .query("limit", "100")
            .query("seed_artists", &seed_artists)
            .query("seed_tracks", &seed_tracks);

        fn add_range_param(
            req: RequestBuilder,
            r: Range<impl ToString>,
            s: &str,
        ) -> RequestBuilder {
            let mut req = req;
            if let Some(v) = r.min {
                req = req.query(format!("min_{s}"), v.to_string());
            }
            if let Some(v) = r.max {
                req = req.query(format!("max_{s}"), v.to_string());
            }
            if let Some(v) = r.target {
                req = req.query(format!("target_{s}"), v.to_string());
            }
            req
        }

        request = add_range_param(request, data.params.duration_ms, "duration_ms");
        request = add_range_param(request, data.params.popularity, "popularity");
        request = add_range_param(request, data.params.key, "key");
        request = add_range_param(request, data.params.mode, "mode");
        request = add_range_param(request, data.params.tempo, "tempo");
        request = add_range_param(request, data.params.time_signature, "time_signature");
        request = add_range_param(request, data.params.acousticness, "acousticness");
        request = add_range_param(request, data.params.danceability, "danceability");
        request = add_range_param(request, data.params.energy, "energy");
        request = add_range_param(request, data.params.instrumentalness, "instrumentalness");
        request = add_range_param(request, data.params.liveness, "liveness");
        request = add_range_param(request, data.params.loudness, "loudness");
        request = add_range_param(request, data.params.speechiness, "speechiness");
        request = add_range_param(request, data.params.valence, "valence");

        let mut result: Recommendations = self.load(&request)?;
        result.request = data;
        Ok(result)
    }
}

/// Image endpoints.
impl WebApi {
    pub fn get_cached_image(&self, uri: &Arc<str>) -> Option<ImageBuf> {
        self.cache.get_image(uri)
    }

    pub fn get_image(&self, uri: Arc<str>) -> Result<ImageBuf, Error> {
        if let Some(cached_image) = self.cache.get_image(&uri) {
            return Ok(cached_image);
        }

        if let Some(disk_cached_image) = self.cache.get_image_from_disk(&uri) {
            self.cache.set_image(uri.clone(), disk_cached_image.clone());
            return Ok(disk_cached_image);
        }

        // Split the URI into its components
        let uri_clone = uri.clone();
        let parsed = url::Url::parse(&uri_clone).unwrap();

        let protocol = parsed.scheme();
        let base_uri = parsed.host_str().unwrap();
        let path = parsed.path().trim_start_matches('/');

        let mut queries = std::collections::HashMap::new();
        for (k, v) in parsed.query_pairs() {
            queries.insert(k.to_string(), v.to_string());
        }

        let request = RequestBuilder::new(path, Method::Get, None)
            .set_protocol(protocol)
            .set_base_uri(base_uri);

        let response = Self::with_retry(|| self.request(&request))?;
        let mut body = Vec::new();
        response.into_body().into_reader().read_to_end(&mut body)?;

        let format = match infer::get(body.as_slice()) {
            Some(kind) if kind.mime_type() == "image/jpeg" => Some(ImageFormat::Jpeg),
            Some(kind) if kind.mime_type() == "image/png" => Some(ImageFormat::Png),
            Some(kind) if kind.mime_type() == "image/webp" => Some(ImageFormat::WebP),
            _ => None,
        };

        // Save raw image data to disk cache
        self.cache.save_image_to_disk(&uri, &body);

        let image = if let Some(format) = format {
            image::load_from_memory_with_format(&body, format)?
        } else {
            image::load_from_memory(&body)?
        };
        let image_buf = ImageBuf::from_dynamic_image(image);
        self.cache.set_image(uri, image_buf.clone());
        Ok(image_buf)
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Error::WebApiError(err.to_string())
    }
}

impl From<ureq::Error> for Error {
    fn from(err: ureq::Error) -> Self {
        Error::WebApiError(err.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Self {
        Error::WebApiError(err.to_string())
    }
}

impl From<image::ImageError> for Error {
    fn from(err: image::ImageError) -> Self {
        Error::WebApiError(err.to_string())
    }
}

#[derive(Debug, Clone)]
enum Method {
    Post,
    Get,
}

// Creating a new URI builder so aid in the creation of uris with extendable queries.
#[derive(Debug, Clone)]
struct RequestBuilder {
    protocol: String,
    base_uri: String,
    path: String,
    queries: HashMap<String, String>,
    headers: HashMap<String, String>,
    method: Method,
    body: Option<serde_json::Value>,
    // When set, authenticate with the first-party Login5 bearer + client-token
    // (for `api-partner.spotify.com`) instead of the Web API OAuth token.
    partner_auth: bool,
}

impl RequestBuilder {
    // By default, we use https and the api.spotify.com
    fn new(path: impl Display, method: Method, body: Option<serde_json::Value>) -> Self {
        Self {
            protocol: "https".to_string(),
            base_uri: "api.spotify.com".to_string(),
            path: path.to_string(),
            queries: HashMap::new(),
            headers: HashMap::new(),
            method,
            body,
            partner_auth: false,
        }
    }

    /// Authenticate this request with the first-party Login5 bearer +
    /// client-token, as required by `api-partner.spotify.com`.
    fn partner_auth(mut self) -> Self {
        self.partner_auth = true;
        self
    }

    fn query(mut self, key: impl Display, value: impl Display) -> Self {
        self.queries.insert(key.to_string(), value.to_string());
        self
    }

    fn header(mut self, key: impl Display, value: impl Display) -> Self {
        self.headers.insert(key.to_string(), value.to_string());
        self
    }

    fn set_protocol(mut self, protocol: impl Display) -> Self {
        self.protocol = protocol.to_string();
        self
    }
    fn get_headers(&self) -> &HashMap<String, String> {
        &self.headers
    }
    fn get_body(&self) -> Option<&serde_json::Value> {
        self.body.as_ref()
    }
    fn get_method(&self) -> &Method {
        &self.method
    }
    fn set_base_uri(mut self, url: impl Display) -> Self {
        self.base_uri = url.to_string();
        self
    }
    fn build(&self) -> String {
        let mut url = format!("{}://{}/{}", self.protocol, self.base_uri, self.path);
        if !self.queries.is_empty() {
            url.push('?');
            url.push_str(
                &self
                    .queries
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("&"),
            );
        }
        url
    }
}

/// Spotify DJ (`spotify:playlist:37i9dQZF1EYkqdzj48dyYq`) is a playlist only
/// in name: the Spotify apps read its `lexicon_context_url` attribute and load
/// the songs from Spotify's DJ session service instead, one short segment at
/// a time.
const DJ_FIRST_PAGE: &str =
    "lexicon-session-provider/context-resolve/v2/session?contextUri=spotify:playlist:37i9dQZF1EYkqdzj48dyYq";

/// One segment of DJ: its songs and spoken lines, in play order, and where
/// the next segment is.
#[derive(Clone, Debug)]
pub struct DjPage {
    pub tracks: Vector<Arc<Track>>,
    pub next: Option<Arc<str>>,
}

/// The track shown for a spoken DJ line: an "DJ" row whose audio is the
/// synthesized clip on disk.
fn dj_line_track(path: PathBuf, title: &str, duration_hint: u64, image: &str) -> Arc<Track> {
    Arc::new(Track {
        id: TrackId(ItemId::from_speech(path)),
        name: title.into(),
        album: Some(AlbumLink {
            id: "".into(),
            name: "DJ".into(),
            images: std::iter::once(Image {
                url: image.into(),
                width: Some(300),
                height: Some(300),
            })
            .collect(),
        }),
        artists: std::iter::once(ArtistLink {
            id: "".into(),
            name: "DJ X".into(),
        })
        .collect(),
        duration: Duration::from_millis(duration_hint),
        disc_number: 0,
        track_number: 0,
        explicit: false,
        is_local: false,
        local_path: None,
        is_playable: Some(true),
        popularity: None,
        track_pos: 0,
        lyrics: None,
    })
}

#[derive(Deserialize)]
struct DjSession {
    #[serde(default)]
    pages: Vec<DjSessionPage>,
}

#[derive(Deserialize)]
struct DjSessionPage {
    #[serde(default)]
    next_page_url: Option<String>,
    #[serde(default)]
    tracks: Vec<DjSessionTrack>,
}

#[derive(Deserialize)]
struct DjSessionTrack {
    uri: String,
    #[serde(default)]
    metadata: HashMap<String, String>,
}

/// One spoken DJ line, as the session describes it.
struct DjLine {
    ssml: String,
    voice: u64,
    provider: u64,
    sample_rate: u64,
}

impl DjLine {
    /// The `narration.<slot>.*` line on a DJ song, if it has one.
    fn read(metadata: &HashMap<String, String>, slot: &str) -> Option<Self> {
        let get = |key: &str| metadata.get(&format!("narration.{slot}.{key}"));
        let ssml = get("ssml")?.clone();
        // Enum numbers from Spotify's `spotify.narration.proto.ResolveRequest`.
        let voice = get("voice")
            .and_then(|voice| voice.strip_prefix("VOICE")?.parse().ok())
            .unwrap_or(1);
        let provider = match get("tts_provider").map(String::as_str) {
            Some("CLOUD_TTS") => 1,
            Some("READSPEAKER") => 2,
            Some("POLLY") => 3,
            Some("WELL_SAID") => 4,
            Some("SONANTIC_DEPRECATED") => 5,
            Some("OPENAI") => 7,
            Some("SONANTIC_LARGE") => 8,
            Some("ELEVEN_LABS") => 9,
            _ => 6, // SONANTIC_FAST, what DJ uses
        };
        let sample_rate = get("sample_rate")
            .and_then(|rate| rate.parse().ok())
            .unwrap_or(44100);
        Some(Self {
            ssml,
            voice,
            provider,
            sample_rate,
        })
    }

    /// `spotify.narration.proto.TtsRequest`, encoded by hand: ssml = 2,
    /// audio_format = 3 (MP3 = 5), language = 4, tts_voice = 5,
    /// tts_provider = 6, sample_rate_hz = 7.
    fn request(&self) -> Vec<u8> {
        fn varint(out: &mut Vec<u8>, mut value: u64) {
            while value >= 0x80 {
                out.push((value as u8) | 0x80);
                value >>= 7;
            }
            out.push(value as u8);
        }
        fn text(out: &mut Vec<u8>, field: u64, value: &str) {
            varint(out, field << 3 | 2);
            varint(out, value.len() as u64);
            out.extend_from_slice(value.as_bytes());
        }
        fn number(out: &mut Vec<u8>, field: u64, value: u64) {
            varint(out, field << 3);
            varint(out, value);
        }
        let language = self
            .ssml
            .split("xml:lang=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or("en-US");
        let mut out = Vec::new();
        text(&mut out, 2, &self.ssml);
        number(&mut out, 3, 5);
        text(&mut out, 4, language);
        number(&mut out, 5, self.voice);
        number(&mut out, 6, self.provider);
        number(&mut out, 7, self.sample_rate);
        out
    }
}

// The subset of `metadata/4/track` that a queue row needs.
#[derive(Deserialize)]
struct MetadataTrack {
    #[serde(default)]
    name: Arc<str>,
    album: Option<MetadataAlbum>,
    #[serde(default)]
    artist: Vec<MetadataArtist>,
    #[serde(default)]
    number: usize,
    #[serde(default)]
    disc_number: usize,
    #[serde(default)]
    duration: u64,
    #[serde(default)]
    explicit: bool,
    #[serde(default)]
    popularity: Option<u32>,
}

#[derive(Deserialize)]
struct MetadataAlbum {
    gid: String,
    #[serde(default)]
    name: Arc<str>,
    cover_group: Option<MetadataCoverGroup>,
}

#[derive(Deserialize)]
struct MetadataCoverGroup {
    #[serde(default)]
    image: Vec<MetadataImage>,
}

#[derive(Deserialize)]
struct MetadataImage {
    file_id: String,
    width: Option<usize>,
    height: Option<usize>,
}

#[derive(Deserialize)]
struct MetadataArtist {
    gid: String,
    #[serde(default)]
    name: Arc<str>,
}

/// Base62 for a hex `gid`, as `metadata/4` names albums and artists.
fn gid_to_base62(gid: &str, id_type: ItemIdType) -> Arc<str> {
    ItemId::from_base16(gid, id_type)
        .map(|id| id.to_base62())
        .unwrap_or_default()
        .into()
}

impl WebApi {
    /// Read one DJ segment: `url` is a segment's `next_page_url`, or `None`
    /// for a fresh session.
    pub fn get_dj_page(&self, url: Option<&str>) -> Result<DjPage, Error> {
        let path = url
            .map(|url| url.trim_start_matches("hm://").to_string())
            .unwrap_or_else(|| DJ_FIRST_PAGE.to_string());
        let request = &RequestBuilder::new(path, Method::Get, None)
            .set_base_uri("spclient.wg.spotify.com")
            .header("Accept", "application/json")
            .partner_auth();
        let session: DjSession = self.load(request)?;
        let page = session
            .pages
            .into_iter()
            .next()
            .ok_or_else(|| Error::WebApiError("DJ sent no songs".to_string()))?;
        // Each song, with its intro line before it and its outro line after.
        enum Slot<'a> {
            Song(&'a str, usize),
            Line(DjLine, &'static str),
        }
        let mut slots = Vec::new();
        for (pos, track) in page.tracks.iter().enumerate() {
            let Some(id) = track.uri.strip_prefix("spotify:track:") else {
                continue;
            };
            if let Some(line) = DjLine::read(&track.metadata, "intro") {
                slots.push(Slot::Line(line, "Up next"));
            }
            slots.push(Slot::Song(id, pos));
            if let Some(line) = DjLine::read(&track.metadata, "outro") {
                slots.push(Slot::Line(line, "DJ"));
            }
        }
        // A segment is a handful of items, so fetch them side by side.
        let tracks = std::thread::scope(|scope| {
            let handles: Vec<_> = slots
                .iter()
                .map(|slot| {
                    scope.spawn(move || match slot {
                        Slot::Song(id, pos) => self.get_track_metadata(id, *pos),
                        Slot::Line(line, title) => self.get_dj_line(line, title),
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| match handle.join() {
                    Ok(Ok(track)) => Some(track),
                    Ok(Err(err)) => {
                        log::warn!("skipping a DJ item: {err}");
                        None
                    }
                    Err(_) => None,
                })
                .collect()
        });
        Ok(DjPage {
            tracks,
            next: page.next_page_url.map(Arc::from),
        })
    }

    /// Synthesize one DJ line with Spotify's own voice service and keep the
    /// MP3 in the cache, where the player reads it like a local file.
    fn get_dj_line(&self, line: &DjLine, title: &str) -> Result<Arc<Track>, Error> {
        use std::hash::{Hash, Hasher};
        let body = line.request();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        body.hash(&mut hasher);
        let dir = data::Config::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("dj-voice");
        let path = dir.join(format!("{:016x}.mp3", hasher.finish()));
        if !path.exists() {
            let (bearer, client_token) = self.partner_token()?;
            let mut response = self
                .agent
                .post("https://spclient.wg.spotify.com/client-tts/v1/fulfill")
                .header("Authorization", &format!("Bearer {bearer}"))
                .header("client-token", &client_token)
                .header("Content-Type", "application/x-protobuf")
                .header("User-Agent", &Self::user_agent())
                .send(&body[..])
                .map_err(|err| Error::WebApiError(err.to_string()))?;
            if !response.status().is_success() {
                return Err(Error::WebApiStatus(response.status().as_u16()));
            }
            let audio = response
                .body_mut()
                .with_config()
                .limit(16 * 1024 * 1024)
                .read_to_vec()
                .map_err(|err| Error::WebApiError(err.to_string()))?;
            std::fs::create_dir_all(&dir).map_err(|err| Error::WebApiError(err.to_string()))?;
            std::fs::write(&path, &audio).map_err(|err| Error::WebApiError(err.to_string()))?;
        }
        // 320 kbps mono MP3: 40 bytes a millisecond.
        let length = std::fs::metadata(&path).map(|m| m.len() / 40).unwrap_or(0);
        Ok(dj_line_track(
            path,
            title,
            length,
            "https://lexicon-assets.spotifycdn.com/Your-DJ-Cover-Art-300.png",
        ))
    }

    /// A track's details from Spotify's own metadata service, which needs
    /// only the account's session, not a Web API client.
    pub fn get_track_metadata(&self, id: &str, track_pos: usize) -> Result<Arc<Track>, Error> {
        let item_id = ItemId::from_base62(id, ItemIdType::Track)
            .ok_or_else(|| Error::WebApiError(format!("invalid track id {id}")))?;
        let request = &RequestBuilder::new(
            format!("metadata/4/track/{}", item_id.to_base16()),
            Method::Get,
            None,
        )
        .set_base_uri("spclient.wg.spotify.com")
        .query("market", "from_token")
        .header("Accept", "application/json")
        .partner_auth();
        let meta: MetadataTrack = self.load(request)?;
        Ok(Arc::new(Track {
            id: TrackId(item_id),
            name: meta.name,
            album: meta.album.map(|album| AlbumLink {
                id: gid_to_base62(&album.gid, ItemIdType::Unknown),
                name: album.name,
                images: album
                    .cover_group
                    .map(|group| {
                        group
                            .image
                            .into_iter()
                            .map(|image| Image {
                                url: format!("https://i.scdn.co/image/{}", image.file_id).into(),
                                width: image.width,
                                height: image.height,
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            }),
            artists: meta
                .artist
                .into_iter()
                .map(|artist| ArtistLink {
                    id: gid_to_base62(&artist.gid, ItemIdType::Unknown),
                    name: artist.name,
                })
                .collect(),
            duration: Duration::from_millis(meta.duration),
            disc_number: meta.disc_number,
            track_number: meta.number,
            explicit: meta.explicit,
            is_local: false,
            local_path: None,
            is_playable: Some(true),
            popularity: meta.popularity,
            track_pos,
            lyrics: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic responses, shaped like Spotify's but with made-up content.

    #[test]
    fn parses_library_items() {
        let body = json!({"data": {"me": {"libraryV3": {
            "__typename": "LibraryPage",
            "totalCount": 3,
            "items": [
                {"item": {"__typename": "LibraryPseudoPlaylistResponseWrapper",
                    "data": {"__typename": "PseudoPlaylist", "name": "Liked Songs",
                        "uri": "spotify:collection:tracks", "count": 3}}},
                {"item": {"__typename": "PlaylistResponseWrapper", "data": {
                    "__typename": "Playlist", "uri": "spotify:playlist:abc", "name": "Mix",
                    "description": "", "images": {"items": [{"sources": [
                        {"url": "https://example.com/s", "width": 64, "height": 64},
                        {"url": "https://example.com/l", "width": 640, "height": 640}]}]},
                    "ownerV2": {"data": {"__typename": "User", "name": "Someone",
                        "username": "someone"}}}}},
                {"item": {"__typename": "AlbumResponseWrapper", "data": {
                    "__typename": "Album", "uri": "spotify:album:xyz", "name": "Record",
                    "type": "SINGLE", "artists": {"items": [{"uri": "spotify:artist:a1",
                        "profile": {"name": "Band"}}]},
                    "coverArt": {"sources": []},
                    "date": {"isoString": "2024-11-07T00:00:00Z", "precision": "DAY"}}}}
            ]
        }}}});
        let response: LibraryResponse = serde_json::from_value(body).unwrap();
        let items = response.data.me.library_v3.items;
        assert!(matches!(items[0].item.data, LibraryEntity::Other));
        let LibraryEntity::Playlist(playlist) = &items[1].item.data else {
            panic!("expected a playlist");
        };
        let playlist = playlist.to_playlist();
        assert_eq!(&*playlist.id, "abc");
        assert_eq!(&*playlist.owner.id, "someone");
        assert_eq!(playlist.track_count, None);
        assert_eq!(&*playlist.images.unwrap()[0].url, "https://example.com/l");
        let LibraryEntity::Album(album) = &items[2].item.data else {
            panic!("expected an album");
        };
        let album = album.to_album();
        assert_eq!(album.album_type, AlbumType::Single);
        assert_eq!(album.release(), "November 07, 2024");
        assert_eq!(&*album.artists[0].id, "a1");
    }

    #[test]
    fn parses_saved_tracks() {
        let body = json!({"data": {"me": {"library": {"tracks": {
            "totalCount": 1,
            "items": [{"track": {"_uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "data": {
                "__typename": "Track", "name": "Song",
                "duration": {"totalMilliseconds": 1000},
                "albumOfTrack": {"uri": "spotify:album:xyz", "name": "Record",
                    "coverArt": {"sources": []}},
                "artists": {"items": [{"uri": "spotify:artist:a1", "profile": {"name": "Band"}}]},
                "contentRating": {"label": "EXPLICIT"},
                "discNumber": 1, "trackNumber": 2, "playability": {"playable": true}}}}]
        }}}}});
        let response: SavedTracksResponse = serde_json::from_value(body).unwrap();
        let item = response
            .data
            .me
            .library
            .tracks
            .items
            .into_iter()
            .next()
            .unwrap();
        let mut track = item.track.data.unwrap();
        track.uri = item.track.uri;
        let track = track.to_track(0).unwrap();
        assert_eq!(track.id.0.to_base62(), "4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(track.duration, Duration::from_millis(1000));
        assert!(track.explicit);
        assert_eq!(track.track_number, 2);
    }

    #[test]
    fn parses_search_results() {
        let body = json!({"data": {"searchV2": {
            "tracksV2": {"items": [{"item": {"__typename": "TrackResponseWrapper", "data": {
                "__typename": "Track", "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
                "name": "Song", "duration": {"totalMilliseconds": 1000},
                "albumOfTrack": {"uri": "spotify:album:xyz", "name": "Record",
                    "coverArt": {"sources": []}},
                "artists": {"items": []}}}}]},
            "albumsV2": {"items": [{"__typename": "AlbumResponseWrapper", "data": {
                "__typename": "PreRelease", "uri": "spotify:prerelease:p"}}]},
            "artists": {"items": [{"data": {"__typename": "Artist",
                "uri": "spotify:artist:a1", "profile": {"name": "Band"},
                "visuals": {"avatarImage": null}}}]},
            "playlists": {"items": []},
            "podcasts": {"items": [{"data": {"__typename": "Podcast",
                "uri": "spotify:show:s1", "name": "Talk", "coverArt": {"sources": []},
                "publisher": {"name": "Host"}}}]},
            "genres": {"items": []}
        }}});
        let response: SearchResponse = serde_json::from_value(body).unwrap();
        let result = response.data.search_v2;
        assert_eq!(result.tracks_v2.items.len(), 1);
        assert!(matches!(
            result.albums_v2.items[0].data,
            PartnerEntity::Other
        ));
        let PartnerEntity::Artist(artist) = &result.artists.items[0].data else {
            panic!("expected an artist");
        };
        assert_eq!(&*artist.to_artist().name, "Band");
        let PartnerEntity::Podcast(show) = &result.podcasts.items[0].data else {
            panic!("expected a show");
        };
        assert_eq!(&*show.to_show().publisher, "Host");
    }

    #[test]
    fn parses_episodes() {
        let body = json!({"data": {"podcastUnionV2": {
            "__typename": "Podcast", "uri": "spotify:show:s1", "name": "Talk",
            "episodesV2": {"totalCount": 1, "items": [{"entity": {"data": {
                "__typename": "Episode", "uri": "spotify:episode:4uLU6hMCjMI75M1A2tKUQC",
                "name": "Ep 1", "description": "About things",
                "duration": {"totalMilliseconds": 5000},
                "coverArt": {"sources": []},
                "releaseDate": {"isoString": "2026-12-02T18:00:00Z", "precision": "MINUTE"},
                "playedState": {"playPositionMilliseconds": 2000, "state": "IN_PROGRESS"}}}}]}
        }}});
        let response: ShowResponse = serde_json::from_value(body).unwrap();
        let ShowUnion::Podcast(page) = response.data.podcast_union_v2 else {
            panic!("expected a show");
        };
        let link = page.show.to_show().link();
        let episodes = page.episodes_v2.unwrap();
        let PartnerEpisodeEntity::Episode(episode) = &episodes.items[0].entity.data else {
            panic!("expected an episode");
        };
        let episode = episode.to_episode(&link).unwrap();
        assert_eq!(episode.release_date_precision, Some(DatePrecision::Day));
        let resume = episode.resume_point.unwrap();
        assert!(!resume.fully_played);
        assert_eq!(resume.resume_position, Duration::from_millis(2000));
    }

    #[test]
    fn parses_top_content() {
        let body = json!({"data": {"me": {"profile": {
            "topArtists": {"items": [{"data": {"__typename": "Artist",
                "uri": "spotify:artist:a1", "profile": {"name": "Band"},
                "visuals": {"avatarImage": {"sources": [
                    {"url": "https://example.com/a", "width": 640, "height": 640}]}}}}]},
            "topTracks": {"items": []}
        }}}});
        let response: TopContentResponse = serde_json::from_value(body).unwrap();
        let artists = response.data.me.profile.top_artists.unwrap().items;
        assert!(matches!(artists[0].data, PartnerEntity::Artist(_)));
    }

    #[test]
    fn reads_album_not_found() {
        let body = json!({"data": {"albumUnion": {"__typename": "NotFound"}}});
        let response: AlbumResponse = serde_json::from_value(body).unwrap();
        assert!(matches!(response.data.album_union, AlbumUnion::NotFound));
    }

    #[test]
    fn detects_stale_query_hash() {
        let result = WebApi::check_query_response(
            pathfinder::SEARCH,
            StatusCode::BAD_REQUEST,
            br#"{"errors":[{"message":"PersistedQueryNotFound"}]}"#,
        );
        assert!(matches!(result, Err(Error::WebApiError(_))));
        let ok =
            WebApi::check_query_response(pathfinder::SEARCH, StatusCode::OK, br#"{"data":{}}"#);
        assert!(ok.is_ok());
    }
}
