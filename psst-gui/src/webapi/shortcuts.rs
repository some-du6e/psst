//! Parsing for the shortcuts grid at the top of Spotify's Home, which comes
//! from the `home` pathfinder query.

use std::sync::Arc;

use druid::im::Vector;
use log::info;
use serde::Deserialize;

use crate::data::{
    AlbumLink, ArtistLink, HomeShortcut, Nav, PlaylistLink, ShortcutTarget, ShowLink,
};

pub const DJ_URI: &str = "spotify:playlist:37i9dQZF1EYkqdzj48dyYq";
const DJ_IMAGE: &str = "https://lexicon-assets.spotifycdn.com/DJ-Beta-CoverArt-300.jpg";
const LIKED_SONGS_IMAGE: &str = "https://misc.scdn.co/liked-songs/liked-songs-300.png";
const MAX_SHORTCUTS: usize = 8;

#[derive(Deserialize)]
pub struct HomeResponse {
    data: HomeData,
}

#[derive(Deserialize)]
struct HomeData {
    home: Home,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Home {
    section_container: SectionContainer,
}

#[derive(Deserialize)]
struct SectionContainer {
    sections: Sections,
}

#[derive(Deserialize)]
struct Sections {
    items: Vec<Section>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Section {
    data: Option<Typed>,
    section_items: Option<SectionItems>,
}

#[derive(Deserialize)]
struct Typed {
    #[serde(rename = "__typename", default)]
    typename: String,
}

/// Items stay raw until the shortcuts section is found, so an item shape we
/// don't know in some other section can't fail the whole response.
#[derive(Deserialize)]
struct SectionItems {
    items: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Item {
    uri: String,
    content: Option<Content>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    data: Option<ContentData>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContentData {
    #[serde(rename = "__typename")]
    typename: String,
    name: Option<String>,
    images: Option<Images>,
    cover_art: Option<Sources>,
    profile: Option<Profile>,
    visuals: Option<Visuals>,
    album_of_track: Option<AlbumOfTrack>,
    podcast_v2: Option<PodcastV2>,
}

#[derive(Deserialize)]
struct Images {
    items: Vec<Sources>,
}

#[derive(Deserialize)]
struct Sources {
    sources: Vec<Source>,
}

#[derive(Deserialize)]
struct Source {
    url: String,
    width: Option<u32>,
}

#[derive(Deserialize)]
struct Profile {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Visuals {
    avatar_image: Option<Sources>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumOfTrack {
    uri: String,
    name: Option<String>,
    cover_art: Option<Sources>,
}

#[derive(Deserialize)]
struct PodcastV2 {
    data: PodcastData,
}

#[derive(Deserialize)]
struct PodcastData {
    uri: String,
    name: Option<String>,
}

/// Picks a source big enough for a small tile on a HiDPI screen, or the
/// largest one there is.
fn pick_image(sources: Option<&Sources>) -> Option<Arc<str>> {
    let sources = &sources?.sources;
    let mut sized: Vec<&Source> = sources.iter().filter(|s| s.width.is_some()).collect();
    sized.sort_by_key(|s| s.width);
    sized
        .iter()
        .find(|s| s.width >= Some(128))
        .or(sized.last())
        .copied()
        .or(sources.first())
        .map(|s| Arc::from(s.url.as_str()))
}

fn id_of(uri: &str) -> Arc<str> {
    Arc::from(uri.rsplit(':').next().unwrap_or_default())
}

fn is_liked_songs(uri: &str) -> bool {
    uri.starts_with("spotify:user:") && uri.ends_with(":collection")
}

fn parse_item(item: &Item) -> Option<HomeShortcut> {
    let content = item.content.as_ref()?;
    let Some(data) = &content.data else {
        if is_liked_songs(&item.uri) {
            return Some(HomeShortcut {
                name: "Liked Songs".into(),
                image: Some(LIKED_SONGS_IMAGE.into()),
                target: ShortcutTarget::Nav(Nav::SavedTracks),
            });
        }
        info!(
            "skipping home shortcut {} of type {:?}",
            item.uri, content.typename
        );
        return None;
    };
    let name: Arc<str> = match data.typename.as_str() {
        "Artist" => data.profile.as_ref()?.name.as_str().into(),
        _ => data.name.as_deref()?.into(),
    };
    let (image, target) = match data.typename.as_str() {
        "Playlist" if item.uri == DJ_URI => (
            pick_image(data.images.as_ref().and_then(|i| i.items.first()))
                .or_else(|| Some(DJ_IMAGE.into())),
            ShortcutTarget::Dj,
        ),
        "Playlist" => (
            pick_image(data.images.as_ref().and_then(|i| i.items.first())),
            ShortcutTarget::Nav(Nav::PlaylistDetail(PlaylistLink {
                id: id_of(&item.uri),
                name: name.clone(),
            })),
        ),
        "Album" => (
            pick_image(data.cover_art.as_ref()),
            ShortcutTarget::Nav(Nav::AlbumDetail(
                AlbumLink {
                    id: id_of(&item.uri),
                    name: name.clone(),
                    images: Vector::new(),
                },
                None,
            )),
        ),
        "Artist" => (
            pick_image(data.visuals.as_ref()?.avatar_image.as_ref()),
            ShortcutTarget::Nav(Nav::ArtistDetail(ArtistLink {
                id: id_of(&item.uri),
                name: name.clone(),
            })),
        ),
        "Podcast" => (
            pick_image(data.cover_art.as_ref()),
            ShortcutTarget::Nav(Nav::ShowDetail(ShowLink {
                id: id_of(&item.uri),
                name: name.clone(),
            })),
        ),
        "Track" => {
            let album = data.album_of_track.as_ref()?;
            (
                pick_image(album.cover_art.as_ref()),
                ShortcutTarget::Nav(Nav::AlbumDetail(
                    AlbumLink {
                        id: id_of(&album.uri),
                        name: album.name.as_deref().unwrap_or_default().into(),
                        images: Vector::new(),
                    },
                    None,
                )),
            )
        }
        "Episode" => {
            let show = &data.podcast_v2.as_ref()?.data;
            (
                pick_image(data.cover_art.as_ref()),
                ShortcutTarget::Nav(Nav::ShowDetail(ShowLink {
                    id: id_of(&show.uri),
                    name: show.name.as_deref().unwrap_or_default().into(),
                })),
            )
        }
        other => {
            info!("skipping home shortcut {} of type {other}", item.uri);
            return None;
        }
    };
    Some(HomeShortcut {
        name,
        image,
        target,
    })
}

/// Returns the tiles of the `HomeShortsSectionData` section, at most eight.
pub fn parse_home_shortcuts(response: &HomeResponse) -> Vector<HomeShortcut> {
    let Some(section) = response
        .data
        .home
        .section_container
        .sections
        .items
        .iter()
        .find(|s| {
            s.data
                .as_ref()
                .is_some_and(|d| d.typename == "HomeShortsSectionData")
        })
    else {
        return Vector::new();
    };
    section
        .section_items
        .iter()
        .flat_map(|items| items.items.iter())
        .filter_map(|value| match Item::deserialize(value) {
            Ok(item) => parse_item(&item),
            Err(err) => {
                info!("skipping malformed home shortcut: {err}");
                None
            }
        })
        .take(MAX_SHORTCUTS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
      "data": { "home": { "sectionContainer": { "sections": { "items": [
        { "data": { "__typename": "HomeGenericSectionData" },
          "sectionItems": { "items": [] } },
        { "data": { "__typename": "HomeShortsSectionData" },
          "sectionItems": { "items": [
            { "uri": "spotify:playlist:37i9dQZF1EYkqdzj48dyYq",
              "content": { "__typename": "PlaylistResponseWrapper", "data": {
                "__typename": "Playlist", "name": "DJ",
                "images": { "items": [ { "sources": [
                  { "url": "https://i.scdn.co/dj-640", "width": 640, "height": 640 },
                  { "url": "https://i.scdn.co/dj-300", "width": 300, "height": 300 },
                  { "url": "https://i.scdn.co/dj-60", "width": 60, "height": 60 }
                ] } ] } } } },
            { "uri": "spotify:user:someone:collection",
              "content": { "__typename": "UnknownType" } },
            { "uri": "spotify:album:2noRn2Aes5aoNVsU6iWThc",
              "content": { "data": { "__typename": "Album", "name": "Discovery",
                "coverArt": { "sources": [ { "url": "https://i.scdn.co/album" } ] } } } },
            { "uri": "spotify:artist:4tZwfgrHOc3mvqYlEYSvVi",
              "content": { "data": { "__typename": "Artist",
                "profile": { "name": "Daft Punk" },
                "visuals": { "avatarImage": { "sources": [
                  { "url": "https://i.scdn.co/artist", "width": 320, "height": 320 } ] } } } } },
            { "uri": "spotify:track:0DiWol3AO6WpXZgp0goxAV",
              "content": { "data": { "__typename": "Track", "name": "One More Time",
                "albumOfTrack": { "uri": "spotify:album:2noRn2Aes5aoNVsU6iWThc",
                  "name": "Discovery",
                  "coverArt": { "sources": [ { "url": "https://i.scdn.co/album" } ] } } } } },
            { "uri": "spotify:episode:512ojhOuo1ktJprKbVcKyQ",
              "content": { "data": { "__typename": "Episode", "name": "Episode 1",
                "coverArt": { "sources": [ { "url": "https://i.scdn.co/episode" } ] },
                "podcastV2": { "data": { "uri": "spotify:show:5CfCWKI5pZ28U0uOzXkDHe",
                  "name": "A Show" } } } } },
            { "uri": "spotify:concert:x",
              "content": { "data": { "__typename": "Concert", "name": "Skipped" } } },
            { "uri": "spotify:show:5CfCWKI5pZ28U0uOzXkDHe",
              "content": { "data": { "__typename": "Podcast", "name": "A Show",
                "coverArt": { "sources": [ { "url": "https://i.scdn.co/show" } ] } } } },
            { "uri": "spotify:playlist:37i9dQZF1E39vTG3GurFPW",
              "content": { "data": { "__typename": "Playlist", "name": "Daily Mix 1",
                "images": { "items": [ { "sources": [ { "url": "https://i.scdn.co/mix" } ] } ] } } } },
            { "uri": "spotify:playlist:overflow",
              "content": { "data": { "__typename": "Playlist", "name": "Ninth" } } }
          ] } }
      ] } } } }
    }"#;

    fn nav(shortcut: &HomeShortcut) -> &Nav {
        match &shortcut.target {
            ShortcutTarget::Nav(nav) => nav,
            ShortcutTarget::Dj => panic!("{} is the DJ tile", shortcut.name),
        }
    }

    #[test]
    fn parses_shortcuts_section() {
        let response: HomeResponse = serde_json::from_str(FIXTURE).unwrap();
        let shortcuts = parse_home_shortcuts(&response);
        let names: Vec<&str> = shortcuts.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "DJ",
                "Liked Songs",
                "Discovery",
                "Daft Punk",
                "One More Time",
                "Episode 1",
                "A Show",
                "Daily Mix 1"
            ]
        );

        assert_eq!(shortcuts[0].target, ShortcutTarget::Dj);
        assert_eq!(
            shortcuts[0].image.as_deref(),
            Some("https://i.scdn.co/dj-300")
        );
        assert_eq!(nav(&shortcuts[1]), &Nav::SavedTracks);
        assert!(
            matches!(nav(&shortcuts[2]), Nav::AlbumDetail(link, None) if &*link.id == "2noRn2Aes5aoNVsU6iWThc")
        );
        assert!(
            matches!(nav(&shortcuts[3]), Nav::ArtistDetail(link) if &*link.id == "4tZwfgrHOc3mvqYlEYSvVi")
        );
        assert!(
            matches!(nav(&shortcuts[4]), Nav::AlbumDetail(link, None) if &*link.id == "2noRn2Aes5aoNVsU6iWThc")
        );
        assert!(
            matches!(nav(&shortcuts[5]), Nav::ShowDetail(link) if &*link.id == "5CfCWKI5pZ28U0uOzXkDHe")
        );
        assert!(
            matches!(nav(&shortcuts[7]), Nav::PlaylistDetail(link) if &*link.id == "37i9dQZF1E39vTG3GurFPW")
        );
    }

    #[test]
    fn missing_section_is_empty() {
        let response: HomeResponse = serde_json::from_str(
            r#"{"data":{"home":{"sectionContainer":{"sections":{"items":[]}}}}}"#,
        )
        .unwrap();
        assert!(parse_home_shortcuts(&response).is_empty());
    }
}
