//! Spotify's own GraphQL API ("pathfinder") on `api-partner.spotify.com`.
//! It takes the session's first-party token, so it needs no Web API client.

/// A persisted GraphQL query.  The server knows each query document by its
/// hash, so a request names only the operation and the hash.  Spotify retires
/// old hashes now and then; a stale one is answered with
/// `PersistedQueryNotFound` or "Invalid query hash", and the current hash can
/// be read from the web player's or desktop client's JavaScript bundle.
#[derive(Clone, Copy, Debug)]
pub struct Query {
    pub name: &'static str,
    pub hash: &'static str,
}

impl Query {
    const fn new(name: &'static str, hash: &'static str) -> Self {
        Self { name, hash }
    }
}

// An album's first page and its further track pages share one document.
const ALBUM_DOCUMENT: &str = "0b6ce3511e1b02e4a40fa95440f992acbe85080eb308af9194322d708fc1914f";

// Both library mutations share one document.
const LIBRARY_MUTATIONS: &str = "896ebcb47815681340860d121cb5d494e157e2a78d3950385cd54e0393c67148";

// Albums, singles and compilations share one document, selected by the
// operation name.
const DISCOGRAPHY: &str = "5e07d323febb57b4a56a42abbf781490e58764aa45feb6e3dc0591564fc56599";

pub const ARTIST_OVERVIEW: Query = Query::new(
    "queryArtistOverview",
    "1ac33ddab5d39a3a9c27802774e6d78b9405cc188c6f75aed007df2a32737c72",
);
pub const ARTIST_ALBUMS: Query = Query::new("queryArtistDiscographyAlbums", DISCOGRAPHY);
pub const ARTIST_SINGLES: Query = Query::new("queryArtistDiscographySingles", DISCOGRAPHY);
pub const ARTIST_COMPILATIONS: Query =
    Query::new("queryArtistDiscographyCompilations", DISCOGRAPHY);
pub const ARTIST_APPEARS_ON: Query = Query::new(
    "queryArtistAppearsOn",
    "9a4bb7a20d6720fe52d7b47bc001cfa91940ddf5e7113761460b4a288d18a4c1",
);
pub const HOME: Query = Query::new(
    "home",
    "e8cedfc1aa7cc8bad7a83a3f39456164fbca7eb92dd626640a5910991ec898c0",
);
pub const HOME_SECTION: Query = Query::new(
    "homeSection",
    "e8cedfc1aa7cc8bad7a83a3f39456164fbca7eb92dd626640a5910991ec898c0",
);
pub const FETCH_PLAYLIST: Query = Query::new(
    "fetchPlaylist",
    "73a3b3470804983e4d55d83cd6cc99715019228fd999d51429cc69473a18789d",
);
pub const LIBRARY: Query = Query::new(
    "libraryV3",
    "83c39c86ce0bd2f045ba068154ef1bf7a75483951fa1c7f1bf28a77b9540f38c",
);
pub const SAVED_TRACKS: Query = Query::new(
    "fetchLibraryTracks",
    "087278b20b743578a6262c2b0b4bcd20d879c503cc359a2285baf083ef944240",
);
pub const ADD_TO_LIBRARY: Query = Query::new("addToLibrary", LIBRARY_MUTATIONS);
pub const REMOVE_FROM_LIBRARY: Query = Query::new("removeFromLibrary", LIBRARY_MUTATIONS);
pub const SEARCH: Query = Query::new(
    "searchDesktop",
    "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
);
pub const PROFILE: Query = Query::new(
    "profileAttributes",
    "08ffb4730af3746e04a8301396f20875dbbce10c75243803091a9274eacc8ac0",
);
pub const TOP_CONTENT: Query = Query::new(
    "userTopContent",
    "61b7353d3625780022dbc63d459eb64cd609e7e5e2a820f9160d65030efe2e15",
);
pub const ARTIST_MINIMAL: Query = Query::new(
    "queryArtistMinimal",
    "53d3f76582c49ad0a05dc685955f20dc2a5f2209b192e5446e5e4e623ce23a48",
);
pub const ALBUM: Query = Query::new("getAlbum", ALBUM_DOCUMENT);
pub const ALBUM_TRACKS: Query = Query::new("queryAlbumTracks", ALBUM_DOCUMENT);
pub const SHOW: Query = Query::new(
    "queryShowMetadataV2",
    "7bf63b90dd8f0390e0973bf9ad40ee340732153ee45d942d251183aaa35d4714",
);
pub const SHOW_EPISODES: Query = Query::new(
    "queryPodcastEpisodes",
    "3539d746cf882f3909660de40b4ef472b3f5893a0761d617c282541de5d412c5",
);
