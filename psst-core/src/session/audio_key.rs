use std::{
    collections::HashMap,
    io::{Cursor, Read},
};

use byteorder::{ReadBytesExt, BE};
use crossbeam_channel::Sender;

use crate::{
    audio::decrypt::AudioKey,
    connection::shannon_codec::ShannonMsg,
    error::Error,
    item_id::{FileId, ItemId},
    util::Sequence,
};

pub struct AudioKeyDispatcher {
    sequence: Sequence<u32>,
    pending: HashMap<u32, Sender<Result<AudioKey, Error>>>,
}

impl AudioKeyDispatcher {
    pub fn new() -> Self {
        Self {
            sequence: Sequence::new(0),
            pending: HashMap::new(),
        }
    }

    pub fn enqueue_request(
        &mut self,
        track: ItemId,
        file: FileId,
        callback: Sender<Result<AudioKey, Error>>,
    ) -> ShannonMsg {
        let seq = self.sequence.advance();
        self.pending.insert(seq, callback);
        Self::make_key_request(seq, track, file)
    }

    fn make_key_request(seq: u32, track: ItemId, file: FileId) -> ShannonMsg {
        let mut buf = Vec::new();
        buf.extend(file.0);
        buf.extend(track.to_raw());
        buf.extend(seq.to_be_bytes());
        buf.extend(0_u16.to_be_bytes());
        ShannonMsg::new(ShannonMsg::REQUEST_KEY, buf)
    }

    pub fn handle_aes_key(&mut self, msg: ShannonMsg) {
        let mut payload = Cursor::new(msg.payload);
        let Ok(seq) = payload.read_u32::<BE>() else {
            log::warn!("audio key response has no sequence number");
            return;
        };

        if let Some(tx) = self.pending.remove(&seq) {
            let mut key = [0_u8; 16];
            let result = payload
                .read_exact(&mut key)
                .map(|()| AudioKey(key))
                .map_err(|_| Error::UnexpectedResponse);

            if tx.send(result).is_err() {
                log::warn!("missing receiver for audio key, seq: {seq}");
            }
        } else {
            log::warn!("received unexpected audio key msg, seq: {seq}");
        }
    }

    pub fn handle_aes_key_error(&mut self, msg: ShannonMsg) {
        let mut payload = Cursor::new(msg.payload);
        let Ok(seq) = payload.read_u32::<BE>() else {
            log::warn!("audio key refusal has no sequence number");
            return;
        };

        if let Some(tx) = self.pending.remove(&seq) {
            let err = match payload.read_u16::<BE>() {
                Ok(code) => {
                    log::error!("audio key refused: code={code}, seq={seq}");
                    Error::AudioKeyRejected { code }
                }
                Err(_) => Error::UnexpectedResponse,
            };
            if tx.send(Err(err)).is_err() {
                log::warn!("missing receiver for audio key error, seq: {seq}");
            }
        } else {
            log::warn!("received unknown audio key, seq: {seq}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item_id::ItemIdType;
    use crossbeam_channel::unbounded;

    #[test]
    fn refusal_preserves_the_server_code_and_completes_only_its_request() {
        let mut dispatcher = AudioKeyDispatcher::new();
        let (first_tx, first_rx) = unbounded();
        let (second_tx, second_rx) = unbounded();
        let track = ItemId::new(1, ItemIdType::Track);
        let file = FileId([2; 20]);
        let first = dispatcher.enqueue_request(track, file, first_tx);
        let second = dispatcher.enqueue_request(track, file, second_tx);

        for (request, code, receiver) in [(second, 2_u16, second_rx), (first, 1, first_rx)] {
            let mut response = request.payload[36..40].to_vec();
            response.extend(code.to_be_bytes());
            dispatcher.handle_aes_key_error(ShannonMsg::new(ShannonMsg::AES_KEY_ERROR, response));
            assert!(matches!(
                receiver.try_recv().unwrap(),
                Err(Error::AudioKeyRejected { code: received }) if received == code
            ));
        }
        assert!(dispatcher.pending.is_empty());
    }

    #[test]
    fn truncated_responses_fail_the_request_without_panicking() {
        for cmd in [ShannonMsg::AES_KEY, ShannonMsg::AES_KEY_ERROR] {
            let mut dispatcher = AudioKeyDispatcher::new();
            let (tx, rx) = unbounded();
            let request =
                dispatcher.enqueue_request(ItemId::new(1, ItemIdType::Track), FileId([2; 20]), tx);
            let response = ShannonMsg::new(cmd, request.payload[36..40].to_vec());
            if cmd == ShannonMsg::AES_KEY {
                dispatcher.handle_aes_key(response);
            } else {
                dispatcher.handle_aes_key_error(response);
            }
            assert!(matches!(
                rx.try_recv().unwrap(),
                Err(Error::UnexpectedResponse)
            ));
            assert!(dispatcher.pending.is_empty());
        }
    }

    #[test]
    fn valid_key_response_is_delivered_unchanged() {
        let mut dispatcher = AudioKeyDispatcher::new();
        let (tx, rx) = unbounded();
        let request =
            dispatcher.enqueue_request(ItemId::new(1, ItemIdType::Track), FileId([2; 20]), tx);
        let mut response = request.payload[36..40].to_vec();
        response.extend([3; 16]);
        dispatcher.handle_aes_key(ShannonMsg::new(ShannonMsg::AES_KEY, response));
        assert_eq!(rx.try_recv().unwrap().unwrap().0, [3; 16]);
    }
}
