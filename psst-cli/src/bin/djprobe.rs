//! Temporary DJ probe: mints a first-party token from stored credentials and
//! prints what Spotify's DJ endpoints answer. Not for merging.
use psst_core::{
    connection::Credentials,
    session::{client_token::ClientTokenProvider, login5::Login5, SessionConfig, SessionService},
};
use std::{env, io::Read};

const DJ: &str = "spotify:playlist:37i9dQZF1EYkqdzj48dyYq";

fn main() {
    env_logger::init();
    let username = env::var("DJ_USER").expect("DJ_USER");
    let auth = env::var("DJ_AUTH").expect("DJ_AUTH");
    let auth_type = env::var("DJ_AUTH_TYPE")
        .ok()
        .and_then(|t| t.parse::<i32>().ok())
        .unwrap_or(1);
    let data = data_encoding::BASE64
        .decode(auth.as_bytes())
        .unwrap_or_else(|_| auth.into_bytes());
    let creds = Credentials {
        username: Some(username),
        auth_data: data,
        auth_type: protobuf::Enum::from_i32(auth_type).unwrap_or_default(),
    };
    let session = SessionService::with_config(SessionConfig {
        login_creds: creds,
        proxy_url: None,
    });
    let ctp = ClientTokenProvider::new_shared(None);
    let login5 = Login5::new(Some(ctp.clone()), None);
    let token = login5
        .get_access_token(&session)
        .expect("login5")
        .access_token;
    let client_token = ctp.get().expect("client token");
    eprintln!("got first-party token ({} chars)", token.len());
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();

    let get = |url: &str, accept: &str| {
        let mut r = agent
            .get(url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("client-token", &client_token)
            .header("Accept", accept)
            .header(
                "User-Agent",
                &format!(
                    "Spotify/{} Win32/0 (psst/0.1.0)",
                    psst_core::system_info::SPOTIFY_SEMANTIC_VERSION
                ),
            )
            .call()
            .expect("request");
        let mut body = Vec::new();
        let _ = r.body_mut().as_reader().read_to_end(&mut body);
        println!(
            "=== GET {url} [{accept}] -> {} ({} bytes)",
            r.status(),
            body.len()
        );
        dump(&body);
        body
    };
    let post = |url: &str, json: serde_json::Value| {
        let mut r = agent
            .post(url)
            .header("Authorization", &format!("Bearer {token}"))
            .header("client-token", &client_token)
            .header(
                "User-Agent",
                &format!(
                    "Spotify/{} Win32/0 (psst/0.1.0)",
                    psst_core::system_info::SPOTIFY_SEMANTIC_VERSION
                ),
            )
            .header("Content-Type", "application/json")
            .send(json.to_string())
            .expect("request");
        let mut body = Vec::new();
        let _ = r.body_mut().as_reader().read_to_end(&mut body);
        println!("=== POST {url} -> {} ({} bytes)", r.status(), body.len());
        dump(&body);
        body
    };

    let sp = "https://spclient.wg.spotify.com";
    let id = DJ.rsplit(':').next().unwrap();
    get(
        &format!("{sp}/playlist/v2/playlist/{id}"),
        "application/json",
    );
    get(
        &format!(
            "{sp}/playlist/v2/playlist/{id}?decorate=attributes,length,format_list_attributes"
        ),
        "application/x-protobuf",
    );
    post(
        "https://api-partner.spotify.com/pathfinder/v2/query",
        serde_json::json!({"operationName":"fetchPlaylist","variables":{"uri":DJ,"offset":0,"limit":5,"enableWatchFeedEntrypoint":false},
            "extensions":{"persistedQuery":{"version":1,"sha256Hash":"73a3b3470804983e4d55d83cd6cc99715019228fd999d51429cc69473a18789d"}}}),
    );
    for path in [
        format!("context-resolve/v1/{DJ}"),
        format!("lexicon-session-provider/context-resolve/v2/session?contextUri={DJ}"),
        format!("lexicon-session-provider/context-resolve/v2/session?context_uri={DJ}"),
        "lexicon-session-provider/context-resolve/v2/session".to_string(),
    ] {
        get(&format!("{sp}/{path}"), "application/json");
    }
    // Track metadata without the Web API: hex gid of spotify:track:64rqvMhAPLLEag310IG3z9.
    let gid = psst_core::item_id::ItemId::from_base62(
        "64rqvMhAPLLEag310IG3z9",
        psst_core::item_id::ItemIdType::Track,
    )
    .unwrap()
    .to_base16();
    get(
        &format!("{sp}/metadata/4/track/{gid}?market=from_token"),
        "application/json",
    );
    // Full DJ session, untruncated, for the narration and paging fields.
    let full = get(
        &format!("{sp}/lexicon-session-provider/context-resolve/v2/session?contextUri={DJ}"),
        "application/json",
    );
    let _ = std::fs::write(std::env::temp_dir().join("dj-session.json"), &full);
    // DJ voice: spotify.narration.proto.TtsRequest, hand-encoded.
    fn field_str(out: &mut Vec<u8>, n: u8, v: &str) {
        out.push(n << 3 | 2);
        let mut len = v.len();
        loop {
            let b = (len & 0x7f) as u8;
            len >>= 7;
            if len == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
        out.extend_from_slice(v.as_bytes());
    }
    fn field_int(out: &mut Vec<u8>, n: u8, mut v: u64) {
        out.push(n << 3);
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    let mut tts = Vec::new();
    field_str(
        &mut tts,
        2,
        "<speak xml:lang=\"en-US\">Hey, it's your DJ, testing one two.</speak>",
    );
    field_int(&mut tts, 3, 4); // VORBIS
    field_str(&mut tts, 4, "en-US");
    field_int(&mut tts, 5, 1); // VOICE1
    field_int(&mut tts, 6, 6); // SONANTIC_FAST
    field_int(&mut tts, 7, 44100);
    for (path, ctype) in [
        ("client-tts/v1/fulfill", "application/x-protobuf"),
        ("client-tts/v1/fulfill", "application/protobuf"),
    ] {
        let mut r = agent
            .post(&format!("{sp}/{path}"))
            .header("Authorization", &format!("Bearer {token}"))
            .header("client-token", &client_token)
            .header(
                "User-Agent",
                &format!(
                    "Spotify/{} Win32/0 (psst/0.1.0)",
                    psst_core::system_info::SPOTIFY_SEMANTIC_VERSION
                ),
            )
            .header("Content-Type", ctype)
            .header("Accept", "application/x-protobuf")
            .send(&tts[..])
            .expect("request");
        let mut body = Vec::new();
        let _ = r.body_mut().as_reader().read_to_end(&mut body);
        println!(
            "=== POST {path} [{ctype}] -> {} {:?} ({} bytes) head {:02x?}",
            r.status(),
            r.headers().get("content-type"),
            body.len(),
            &body[..body.len().min(24)]
        );
        let _ = std::fs::write(std::env::temp_dir().join("dj-voice.bin"), &body);
        break;
        // The response is TtsResponse { url = 1 }: fetch the audio it names.
        if let Some(start) = body.iter().position(|b| *b == b'h') {
            let url = String::from_utf8_lossy(&body[start..]).to_string();
            if url.starts_with("http") {
                let mut a = agent.get(&url).call().expect("audio");
                let mut audio = Vec::new();
                let _ = a.body_mut().as_reader().read_to_end(&mut audio);
                println!(
                    "=== audio -> {} {:?} ({} bytes) head {:02x?}",
                    a.status(),
                    a.headers().get("content-type"),
                    audio.len(),
                    &audio[..audio.len().min(16)]
                );
                let _ = std::fs::write(std::env::temp_dir().join("dj-voice.bin"), &audio);
                break;
            }
        }
    }
    // Response captures for the no-Client-ID migration. Each op's body is
    // saved to %TEMP%\psst-capture\<op>.json for writing parsers.
    let cap = std::env::temp_dir().join("psst-capture");
    let _ = std::fs::create_dir_all(&cap);
    let gql = |op: &str, hash: &str, vars: serde_json::Value| {
        let body = post(
            "https://api-partner.spotify.com/pathfinder/v2/query",
            serde_json::json!({"operationName":op,"variables":vars,
                "extensions":{"persistedQuery":{"version":1,"sha256Hash":hash}}}),
        );
        let _ = std::fs::write(cap.join(format!("{op}.json")), &body);
    };
    gql(
        "searchDesktop",
        "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
        serde_json::json!({"searchTerm":"the wombats","offset":0,"limit":10,"numberOfTopResults":5,"includeAudiobooks":false,"includeArtistHasConcertsField":false,"includePreReleases":false,"includeLocalConcertsField":false,"includeAuthors":false,"includeEpisodeContentRatingsV2":false}),
    );
    gql(
        "searchTracks",
        "b02683192a98dde7966b5e6655a79eeb62713eab703eda990cbf8f6bfc6fa5ea",
        serde_json::json!({"searchTerm":"the wombats","offset":0,"limit":10,"numberOfTopResults":5,"includeAudiobooks":false,"includePreReleases":false,"includeAuthors":false}),
    );
    gql(
        "profileAttributes",
        "08ffb4730af3746e04a8301396f20875dbbce10c75243803091a9274eacc8ac0",
        serde_json::json!({}),
    );
    gql(
        "userTopContent",
        "61b7353d3625780022dbc63d459eb64cd609e7e5e2a820f9160d65030efe2e15",
        serde_json::json!({"includeTopArtists":true,"topArtistsInput":{"offset":0,"limit":10,"sortBy":"AFFINITY","timeRange":"SHORT_TERM"},"includeTopTracks":true,"topTracksInput":{"offset":0,"limit":10,"sortBy":"AFFINITY","timeRange":"SHORT_TERM"}}),
    );
    gql(
        "fetchLibraryTracks",
        "087278b20b743578a6262c2b0b4bcd20d879c503cc359a2285baf083ef944240",
        serde_json::json!({"offset":0,"limit":5}),
    );
    for filter in ["Albums", "Artists", "Playlists", "Podcasts & Shows"] {
        let body = post(
            "https://api-partner.spotify.com/pathfinder/v2/query",
            serde_json::json!({"operationName":"libraryV3","variables":{"filters":[filter],"order":null,"textFilter":null,"features":["LIKED_SONGS","YOUR_EPISODES"],"limit":5,"offset":0,"flatten":true,"expandedFolders":[],"folderUri":null,"includeFoldersWhenFlattening":true},
                "extensions":{"persistedQuery":{"version":1,"sha256Hash":"83c39c86ce0bd2f045ba068154ef1bf7a75483951fa1c7f1bf28a77b9540f38c"}}}),
        );
        let _ = std::fs::write(
            cap.join(format!(
                "libraryV3-{}.json",
                filter.replace(' ', "").replace('&', "")
            )),
            &body,
        );
    }
    gql(
        "getAlbum",
        "0b6ce3511e1b02e4a40fa95440f992acbe85080eb308af9194322d708fc1914f",
        serde_json::json!({"uri":"spotify:album:4Y0iT0IBtTzZ9HD5mo7dxD","locale":"","offset":0,"limit":5}),
    );
    gql(
        "queryShowMetadataV2",
        "7bf63b90dd8f0390e0973bf9ad40ee340732153ee45d942d251183aaa35d4714",
        serde_json::json!({"uri":"spotify:show:4rOoJ6Egrf8K2IrywzwOMk","includeContentCapabilityTrait":false,"includeEpisodeContentRatingsV2":false}),
    );
    gql(
        "queryPodcastEpisodes",
        "3539d746cf882f3909660de40b4ef472b3f5893a0761d617c282541de5d412c5",
        serde_json::json!({"uri":"spotify:show:4rOoJ6Egrf8K2IrywzwOMk","offset":0,"limit":3,"includeEpisodeContentRatingsV2":false}),
    );
    if let Ok(extra) = env::var("DJ_URL") {
        get(
            &extra.replace("hm://", &format!("{sp}/")),
            "application/json",
        );
    }
}

fn dump(body: &[u8]) {
    match std::str::from_utf8(body) {
        Ok(text) => println!("{}", &text[..text.len().min(4000)]),
        Err(_) => {
            // Protobuf: show printable runs so URLs and attribute names surface.
            let mut run = String::new();
            for &b in body {
                if (0x20..0x7f).contains(&b) {
                    run.push(b as char);
                } else {
                    if run.len() >= 4 {
                        println!("  {run}");
                    }
                    run.clear();
                }
            }
            if run.len() >= 4 {
                println!("  {run}");
            }
        }
    }
}
