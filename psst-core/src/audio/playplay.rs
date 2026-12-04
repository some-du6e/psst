//! Experimental byte-range decryption using a bounded, local helper protocol.
use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Sender},
    thread,
    time::Duration,
};

use parking_lot::Mutex;

use super::decrypt::{AudioDecrypt, AudioKey};

const MAX_CHUNK: usize = 24576;
const TIMEOUT: Duration = Duration::from_secs(15);

pub enum RemoteAudioKey {
    Aes(AudioKey),
    PlayPlay(Decoder),
}

pub enum RemoteAudioDecrypt<T> {
    Aes(AudioDecrypt<T>),
    PlayPlay(PlayPlayDecrypt<T>),
}

impl<T: Read + Seek> RemoteAudioDecrypt<T> {
    pub fn new(key: RemoteAudioKey, reader: T) -> Self {
        match key {
            RemoteAudioKey::Aes(key) => Self::Aes(AudioDecrypt::new(key, reader)),
            RemoteAudioKey::PlayPlay(decoder) => Self::PlayPlay(PlayPlayDecrypt {
                reader,
                decoder: Mutex::new(decoder),
                position: 0,
            }),
        }
    }
}

impl<T: Read + Seek> Read for RemoteAudioDecrypt<T> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Aes(reader) => reader.read(output),
            Self::PlayPlay(reader) => reader.read(output),
        }
    }
}

impl<T: Read + Seek> Seek for RemoteAudioDecrypt<T> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match self {
            Self::Aes(reader) => reader.seek(position),
            Self::PlayPlay(reader) => reader.seek(position),
        }
    }
}

pub struct PlayPlayDecrypt<T> {
    reader: T,
    decoder: Mutex<Decoder>,
    position: u64,
}

impl<T: Read> Read for PlayPlayDecrypt<T> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let mut encrypted = vec![0; output.len().min(MAX_CHUNK)];
        let count = self.reader.read(&mut encrypted)?;
        if count == 0 {
            return Ok(0);
        }
        let mut payload = Vec::with_capacity(count + 8);
        payload.extend(self.position.to_le_bytes());
        payload.extend(&encrypted[..count]);
        let plain = self.decoder.get_mut().exchange(2, payload, count)?;
        output[..count].copy_from_slice(&plain);
        self.position += count as u64;
        Ok(count)
    }
}

impl<T: Seek> Seek for PlayPlayDecrypt<T> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let position = self.reader.seek(position)?;
        if position > i64::MAX as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "byte offset exceeds decoder bound",
            ));
        }
        self.position = position;
        Ok(position)
    }
}

struct Exchange {
    operation: u8,
    payload: Vec<u8>,
    expected: usize,
    response: Sender<io::Result<Vec<u8>>>,
}

pub struct Decoder {
    child: Child,
    sender: Sender<Exchange>,
}

impl Decoder {
    pub fn installed_path() -> Option<PathBuf> {
        let name = if cfg!(windows) {
            "psst-playplay-decoder.exe"
        } else {
            "psst-playplay-decoder"
        };
        let path = std::env::current_exe().ok()?.parent()?.join(name);
        path.is_file().then_some(path)
    }

    pub fn start(path: &Path) -> io::Result<Self> {
        let mut command = Command::new(path);
        command
            .arg("--serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn()?;
        let mut input = child.stdin.take().expect("piped stdin");
        let mut output = child.stdout.take().expect("piped stdout");
        let (sender, requests) = mpsc::channel::<Exchange>();
        if let Err(err) = thread::Builder::new()
            .name("playplay-pipe".into())
            .spawn(move || {
                for request in requests {
                    let result = exchange_frame(&mut input, &mut output, &request);
                    let failed = result.is_err();
                    let _ = request.response.send(result);
                    if failed {
                        break;
                    }
                }
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        Ok(Self { child, sender })
    }

    fn exchange(
        &mut self,
        operation: u8,
        payload: Vec<u8>,
        expected: usize,
    ) -> io::Result<Vec<u8>> {
        if payload.len() > MAX_CHUNK + 8 || expected > MAX_CHUNK {
            return Err(invalid("decoder frame exceeds size bound"));
        }
        let (response, receiver) = mpsc::channel();
        self.sender
            .send(Exchange {
                operation,
                payload,
                expected,
                response,
            })
            .map_err(|_| invalid("decoder worker stopped"))?;
        match receiver.recv_timeout(TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                let _ = self.child.kill();
                let _ = self.child.wait();
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "decoder pipe response timed out",
                ))
            }
        }
    }

    pub fn configuration(&mut self) -> io::Result<(u32, [u8; 16])> {
        let response = self.exchange(4, Vec::new(), 20)?;
        let version = u32::from_le_bytes(response[..4].try_into().unwrap());
        if version != 5 {
            return Err(invalid("unsupported PlayPlay version"));
        }
        Ok((version, response[4..].try_into().unwrap()))
    }

    pub fn set_license(&mut self, license: &[u8]) -> io::Result<()> {
        let (key, extra) = parse_license(license)?;
        let mut payload = key.to_vec();
        payload.extend(extra);
        self.exchange(1, payload, 0)?;
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn exchange_frame(
    input: &mut impl Write,
    output: &mut impl Read,
    request: &Exchange,
) -> io::Result<Vec<u8>> {
    input.write_all(&((request.payload.len() + 1) as u32).to_le_bytes())?;
    input.write_all(&[request.operation])?;
    input.write_all(&request.payload)?;
    input.flush()?;
    let mut header = [0; 5];
    output.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header[..4].try_into().unwrap()) as usize;
    if header[4] != 0 || length != request.expected + 1 || length > MAX_CHUNK + 1 {
        return Err(invalid(
            "decoder rejected request or returned an invalid frame",
        ));
    }
    let mut response = vec![0; request.expected];
    output.read_exact(&mut response)?;
    Ok(response)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn request_body(version: u32, token: &[u8; 16], seconds: u64) -> Vec<u8> {
    fn varint(mut value: u64, out: &mut Vec<u8>) {
        while value > 127 {
            out.push(value as u8 | 128);
            value >>= 7;
        }
        out.push(value as u8);
    }
    let mut out = vec![8];
    varint(version.into(), &mut out);
    out.extend([18, 16]);
    out.extend(token);
    // Field 3 is an optional cache_id. A device ID is not a cached-license identifier.
    out.extend([32, 1, 40, 1, 48]);
    varint(seconds, &mut out);
    out
}

fn read_varint(raw: &[u8], position: &mut usize) -> io::Result<u64> {
    let mut result = 0;
    for shift in (0..70).step_by(7) {
        let byte = *raw
            .get(*position)
            .ok_or_else(|| invalid("truncated license varint"))?;
        *position += 1;
        if shift == 63 && byte > 1 {
            return Err(invalid("overflowing license varint"));
        }
        result |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(result);
        }
    }
    Err(invalid("overlong license varint"))
}

fn parse_license(raw: &[u8]) -> io::Result<([u8; 16], [u8; 4])> {
    if raw.len() > 65536 {
        return Err(invalid("license exceeds size bound"));
    }
    let (mut position, mut key, mut extra) = (0, None, None);
    while position < raw.len() {
        let tag = read_varint(raw, &mut position)?;
        let (field, wire) = (tag >> 3, tag & 7);
        if field == 0 || field > 0x1fffffff || ((field == 1 || field == 2) && wire != 2) {
            return Err(invalid("invalid license field"));
        }
        let skip = match wire {
            0 => {
                read_varint(raw, &mut position)?;
                0
            }
            1 => 8,
            5 => 4,
            2 => {
                let length = usize::try_from(read_varint(raw, &mut position)?)
                    .map_err(|_| invalid("license length overflow"))?;
                let end = position
                    .checked_add(length)
                    .ok_or_else(|| invalid("license length overflow"))?;
                let data = raw
                    .get(position..end)
                    .ok_or_else(|| invalid("truncated license field"))?;
                if field == 1 {
                    if key.is_some() {
                        return Err(invalid("duplicate license key"));
                    }
                    key = Some(
                        data.try_into()
                            .map_err(|_| invalid("invalid license key length"))?,
                    );
                } else if field == 2 {
                    if extra.is_some() {
                        return Err(invalid("duplicate license companion"));
                    }
                    extra = Some(
                        data.try_into()
                            .map_err(|_| invalid("invalid license companion length"))?,
                    );
                }
                length
            }
            _ => return Err(invalid("unsupported license field type")),
        };
        position = position
            .checked_add(skip)
            .filter(|&end| end <= raw.len())
            .ok_or_else(|| invalid("truncated license response"))?;
    }
    Ok((
        key.ok_or_else(|| invalid("missing license key"))?,
        extra.ok_or_else(|| invalid("missing license companion"))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn license_request_omits_cache_id_without_a_cached_license() {
        // version=5, token=16 bytes, interactive audio track, timestamp=128 seconds.
        let mut expected = vec![8, 5, 18, 16];
        expected.extend([0x42; 16]);
        expected.extend([32, 1, 40, 1, 48, 128, 1]);
        assert_eq!(request_body(5, &[0x42; 16], 128), expected);
    }

    fn license() -> Vec<u8> {
        let mut raw = vec![10, 16];
        raw.extend(0..16);
        raw.extend([18, 4, 1, 2, 3, 4]);
        raw
    }

    #[test]
    fn license_rejects_truncation_duplicates_and_overflow() {
        let raw = license();
        assert_eq!(
            parse_license(&raw).unwrap(),
            (std::array::from_fn(|i| i as u8), [1, 2, 3, 4])
        );
        for length in 0..raw.len() {
            assert!(parse_license(&raw[..length]).is_err());
        }
        let mut duplicate = raw;
        duplicate.extend([18, 4, 0, 0, 0, 0]);
        assert!(parse_license(&duplicate).is_err());
        assert!(parse_license(&[0xff; 11]).is_err());
        assert!(parse_license(&[0; 65537]).is_err());
    }

    #[test]
    fn pipe_response_is_bounded_before_allocation() {
        let (tx, _) = mpsc::channel();
        let request = Exchange {
            operation: 4,
            payload: Vec::new(),
            expected: 20,
            response: tx,
        };
        for response in [vec![255; 5], vec![1, 0, 0, 0, 0], vec![21, 0, 0, 0, 1]] {
            assert!(
                exchange_frame(&mut Vec::new(), &mut io::Cursor::new(response), &request).is_err()
            );
        }
    }
}
