use std::time::Duration;

use crate::{
    audio::{
        decode::AudioDecoder,
        decrypt::AudioKey,
        normalize::NormalizationLevel,
        playplay::{Decoder, RemoteAudioKey},
        probe::TrackProbe,
    },
    cache::CacheHandle,
    cdn::CdnHandle,
    error::Error,
    item_id::{ItemId, ItemIdType, LocalItemRegistry},
    metadata::{Fetch, ToMediaPath},
    session::SessionService,
};

use librespot_protocol::metadata::{Episode, Track};

use super::{
    file::{AudioFormat, MediaFile, MediaPath},
    PlaybackConfig,
};

pub struct LoadedPlaybackItem {
    pub file: MediaFile,
    pub source: AudioDecoder,
    pub norm_factor: f32,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PlaybackItem {
    pub item_id: ItemId,
    pub norm_level: NormalizationLevel,
}

impl PlaybackItem {
    pub fn load(
        &self,
        session: &SessionService,
        cdn: CdnHandle,
        cache: CacheHandle,
        config: &PlaybackConfig,
    ) -> Result<LoadedPlaybackItem, Error> {
        let path = load_media_path(self.item_id, session, &cache, config)?;
        let (file, source, norm_data) = match self.item_id.id_type {
            ItemIdType::LocalFile => {
                let file = MediaFile::local(path);
                let (source, norm_data) = file.local_audio_source()?;
                (file, source, norm_data)
            }
            ItemIdType::Speech => {
                let file = MediaFile::local(path);
                let source = file.speech_audio_source()?;
                // Spoken lines come mastered for playback at full level.
                return Ok(LoadedPlaybackItem {
                    file,
                    source,
                    norm_factor: 1.0,
                });
            }
            _ => {
                let key = match load_audio_key(&path, session, &cache) {
                    Ok(key) => RemoteAudioKey::Aes(key),
                    Err(Error::AudioKeyRejected { code: 1 })
                        if Decoder::installed_path().is_some() =>
                    {
                        log::info!("legacy audio key refused; trying native PlayPlay decoder");
                        let mut decoder = Decoder::start(&Decoder::installed_path().unwrap())?;
                        let (version, token) = decoder.configuration()?;
                        let license =
                            cdn.request_playplay_license(path.file_id, version, &token)?;
                        decoder.set_license(&license)?;
                        log::info!("native PlayPlay license accepted");
                        RemoteAudioKey::PlayPlay(decoder)
                    }
                    Err(err) => return Err(err),
                };
                // Keep the queue/UI identity, after requesting the actual file owner's key.
                let path = MediaPath {
                    item_id: self.item_id,
                    ..path
                };
                let file = MediaFile::open(path, cdn, cache)?;
                let (source, norm_data) = file.remote_audio_source(key)?;
                (file, source, norm_data)
            }
        };
        let norm_factor = norm_data.factor_for_level(self.norm_level, config.pregain);
        Ok(LoadedPlaybackItem {
            file,
            source,
            norm_factor,
        })
    }
}

fn load_media_path(
    item_id: ItemId,
    session: &SessionService,
    cache: &CacheHandle,
    config: &PlaybackConfig,
) -> Result<MediaPath, Error> {
    match item_id.id_type {
        ItemIdType::Track => {
            load_media_path_from_track_or_alternative(item_id, session, cache, config)
        }
        ItemIdType::Podcast => load_media_path_from_episode(item_id, session, cache, config),
        ItemIdType::LocalFile | ItemIdType::Speech => load_media_path_from_local(item_id),
        ItemIdType::Unknown => unimplemented!(),
    }
}

fn load_media_path_from_track_or_alternative(
    item_id: ItemId,
    session: &SessionService,
    cache: &CacheHandle,
    config: &PlaybackConfig,
) -> Result<MediaPath, Error> {
    let track = load_track(item_id, session, cache)?;
    let country = get_country_code(session, cache);
    select_track_media_path(&track, country.as_deref(), config.bitrate, |alt_id| {
        load_track(alt_id, session, cache)
    })
}

fn select_track_media_path(
    track: &Track,
    country: Option<&str>,
    bitrate: usize,
    load_alternative: impl FnOnce(ItemId) -> Result<Track, Error>,
) -> Result<MediaPath, Error> {
    let path = match country {
        Some(user_country) if track.is_restricted_in_region(user_country) => {
            // The track is regionally restricted and is unavailable.  Let's try to find an
            // alternative track.
            let alt_id = track
                .find_allowed_alternative(user_country)
                .ok_or(Error::MediaFileNotFound)?;
            let alt_track = load_alternative(alt_id)?;
            // The key service needs the ID of the track that owns this file.
            alt_track
                .to_media_path(bitrate)
                .ok_or(Error::MediaFileNotFound)?
        }
        _ => {
            // Either we do not have a country code loaded or the track is available, return
            // it.
            track
                .to_media_path(bitrate)
                .ok_or(Error::MediaFileNotFound)?
        }
    };
    Ok(path)
}

fn load_media_path_from_episode(
    item_id: ItemId,
    session: &SessionService,
    cache: &CacheHandle,
    config: &PlaybackConfig,
) -> Result<MediaPath, Error> {
    let episode = load_episode(item_id, session, cache)?;
    let country = get_country_code(session, cache);
    let path = match country {
        Some(user_country) if episode.is_restricted_in_region(&user_country) => {
            // Episode is restricted, and doesn't have any alternatives.
            return Err(Error::MediaFileNotFound);
        }
        _ => episode
            .to_media_path(config.bitrate)
            .ok_or(Error::MediaFileNotFound)?,
    };
    Ok(path)
}

fn load_media_path_from_local(item_id: ItemId) -> Result<MediaPath, Error> {
    let path = LocalItemRegistry::get(item_id.id).expect("valid local item ID");
    let probe = TrackProbe::new(&path)?;
    Ok(MediaPath {
        item_id,
        file_id: Default::default(),
        file_format: AudioFormat::from_codec(probe.codec),
        // It's possible (though unlikely) that we're unable to determine the track
        // duration from the codec params; in that case, default to 0 and let it
        // be calculated at runtime as we play the track.
        duration: probe.duration.unwrap_or(Duration::from_millis(0)),
    })
}

fn get_country_code(session: &SessionService, cache: &CacheHandle) -> Option<String> {
    if let Some(cached_country_code) = cache.get_country_code() {
        Some(cached_country_code)
    } else {
        let country_code = session.connected().ok()?.get_country_code()?;
        if let Err(err) = cache.save_country_code(&country_code) {
            log::warn!("failed to save country code to cache: {err:?}");
        }
        Some(country_code)
    }
}

fn load_track(
    item_id: ItemId,
    session: &SessionService,
    cache: &CacheHandle,
) -> Result<Track, Error> {
    if let Some(cached_track) = cache.get_track(item_id) {
        Ok(cached_track)
    } else {
        let track = Track::fetch(session, item_id)?;
        if let Err(err) = cache.save_track(item_id, &track) {
            log::warn!("failed to save track to cache: {err:?}");
        }
        Ok(track)
    }
}

fn load_episode(
    item_id: ItemId,
    session: &SessionService,
    cache: &CacheHandle,
) -> Result<Episode, Error> {
    if let Some(cached_episode) = cache.get_episode(item_id) {
        Ok(cached_episode)
    } else {
        let episode = Episode::fetch(session, item_id)?;
        if let Err(err) = cache.save_episode(item_id, &episode) {
            log::warn!("failed to save episode to cache: {err:?}");
        }
        Ok(episode)
    }
}

fn load_audio_key(
    path: &MediaPath,
    session: &SessionService,
    cache: &CacheHandle,
) -> Result<AudioKey, Error> {
    if let Some(cached_key) = cache.get_audio_key(path.item_id, path.file_id) {
        Ok(cached_key)
    } else {
        log::debug!(
            "requesting audio key: track={}, file={}",
            path.item_id.to_base16(),
            path.file_id.to_base16()
        );
        let key = session
            .connected()?
            .get_audio_key(path.item_id, path.file_id)?;
        if let Err(err) = cache.save_audio_key(path.item_id, path.file_id, &key) {
            log::warn!("failed to save audio key to cache: {err:?}");
        }
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_id::FileId;
    use librespot_protocol::metadata::{
        audio_file::Format, restriction::Country_restriction, AudioFile, Restriction,
    };

    fn track(id: u128, file: u8) -> Track {
        Track {
            gid: Some(id.to_be_bytes().to_vec()),
            duration: Some(180_000),
            file: vec![AudioFile {
                file_id: Some(vec![file; 20]),
                format: Some(Format::OGG_VORBIS_320.into()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn restricted_track() -> Track {
        Track {
            restriction: vec![Restriction {
                country_restriction: Some(Country_restriction::CountriesForbidden("CR".into())),
                ..Default::default()
            }],
            alternative: vec![track(2, 22)],
            ..track(1, 11)
        }
    }

    #[test]
    fn alternative_key_request_uses_the_file_owners_track_id() {
        let path = select_track_media_path(&restricted_track(), Some("CR"), 320, |id| {
            assert_eq!(id, ItemId::new(2, ItemIdType::Track));
            Ok(track(2, 22))
        })
        .unwrap();

        assert_eq!(path.item_id, ItemId::new(2, ItemIdType::Track));
        assert_eq!(path.file_id, FileId([22; 20]));

        let (tx, _rx) = crossbeam_channel::unbounded();
        let request = crate::session::audio_key::AudioKeyDispatcher::new().enqueue_request(
            path.item_id,
            path.file_id,
            tx,
        );
        assert_eq!(&request.payload[..20], &[22; 20]);
        assert_eq!(&request.payload[20..36], &2_u128.to_be_bytes());
    }

    #[test]
    fn available_track_keeps_its_own_file_without_loading_an_alternative() {
        let path = select_track_media_path(&restricted_track(), Some("US"), 320, |_| {
            panic!("available track must not load an alternative")
        })
        .unwrap();

        assert_eq!(path.item_id, ItemId::new(1, ItemIdType::Track));
        assert_eq!(path.file_id, FileId([11; 20]));
    }

    #[test]
    fn restricted_track_without_an_alternative_still_fails() {
        let mut track = restricted_track();
        track.alternative.clear();
        let result = select_track_media_path(&track, Some("CR"), 320, |_| {
            panic!("there is no alternative to load")
        });

        assert!(matches!(result, Err(Error::MediaFileNotFound)));
    }
}
