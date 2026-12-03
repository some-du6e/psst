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
            .header("App-Platform", "Win32_x86_64")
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
            .header("App-Platform", "Win32_x86_64")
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
