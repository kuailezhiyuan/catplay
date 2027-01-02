//! Bidirectional newline-delimited JSON IPC between `iphone_probe` and
//! `catplay_carlife_app` over a Linux abstract Unix socket.
//!
//! Only control signals (NowPlaying metadata and HID media keys) and session
//! lifetime cross this socket; CarLife USB data stays directly between
//! `catplay_carlife_app` and the head unit.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io, marker::PhantomData};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
};

pub const NATIVE_SESSION: &str = "\0p2l.carlife.native";
pub const NATIVE_ARTWORK_PATH: &str = "/run/p2l/now-playing-artwork";
pub const MAX_ARTWORK_BYTES: usize = 2 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativePlaybackStatus {
    #[default]
    Stopped,
    Playing,
    Paused,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeNowPlaying {
    pub pid: Option<u64>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub app_name: Option<String>,
    pub app_bundle_id: Option<String>,
    pub duration_ms: Option<u32>,
    pub elapsed_ms: Option<u32>,
    pub playback_status: NativePlaybackStatus,
    pub playback_speed: u16,
    pub alsa_active: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeMediaKey {
    Play,
    Pause,
    PlayPause,
    Next,
    Prev,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppToProbe {
    MediaKeysPassthrough,
    PhoneSession {
        ready: bool,
        playing: bool,
    },
    NowPlaying(NativeNowPlaying),
    Artwork {
        seq: u64,
        path: Option<String>,
    },
    MediaOptions {
        artwork_enabled: bool,
        lyric_marquee: bool,
        lyric_marquee_width: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProbeToApp {
    MediaKey { key: NativeMediaKey },
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(reader: &mut R, limit: usize) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if line.len() + take > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("native bridge message exceeds {limit} bytes"),
                ));
            }
            line.extend_from_slice(&buf[..take]);
            reader.consume(take);
            break;
        }
        let len = buf.len();
        if line.len() + len > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("native bridge message exceeds {limit} bytes"),
            ));
        }
        line.extend_from_slice(buf);
        reader.consume(len);
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("native bridge UTF-8: {error}")))
}

async fn write_json_line<T: Serialize>(writer: &mut OwnedWriteHalf, msg: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(msg)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("encode native bridge message: {error}")))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("outgoing native bridge message exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    writer.write_all(&bytes).await?;
    writer.flush().await
}

pub struct FramedRx<T> {
    reader: BufReader<OwnedReadHalf>,
    _marker: PhantomData<fn() -> T>,
}

impl<T: DeserializeOwned> FramedRx<T> {
    pub async fn recv(&mut self) -> io::Result<Option<T>> {
        loop {
            let Some(text) = read_bounded_line(&mut self.reader, MAX_LINE_BYTES).await? else {
                return Ok(None);
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg = serde_json::from_str::<T>(trimmed)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, format!("decode native bridge message: {error}")))?;
            return Ok(Some(msg));
        }
    }
}

pub struct FramedTx<T> {
    writer: OwnedWriteHalf,
    _marker: PhantomData<fn(&T)>,
}

impl<T: Serialize> FramedTx<T> {
    pub async fn send(&mut self, msg: &T) -> io::Result<()> {
        write_json_line(&mut self.writer, msg).await
    }
}

pub type NativeBridgeServerRx = FramedRx<AppToProbe>;
pub type NativeBridgeServerTx = FramedTx<ProbeToApp>;
pub type NativeBridgeClientRx = FramedRx<ProbeToApp>;
pub type NativeBridgeClientTx = FramedTx<AppToProbe>;

pub struct NativeBridgeListener {
    listener: UnixListener,
}

impl NativeBridgeListener {
    pub fn bind() -> io::Result<Self> {
        Self::bind_named(NATIVE_SESSION)
    }

    pub fn bind_named(addr: &str) -> io::Result<Self> {
        Ok(Self {
            listener: UnixListener::bind(addr)?,
        })
    }

    pub async fn accept(&self) -> io::Result<(NativeBridgeServerRx, NativeBridgeServerTx)> {
        let (stream, _) = self.listener.accept().await?;
        let (read_half, write_half) = stream.into_split();
        Ok((
            FramedRx {
                reader: BufReader::new(read_half),
                _marker: PhantomData,
            },
            FramedTx {
                writer: write_half,
                _marker: PhantomData,
            },
        ))
    }
}

pub fn split_client(stream: UnixStream) -> (NativeBridgeClientRx, NativeBridgeClientTx) {
    let (read_half, write_half) = stream.into_split();
    (
        FramedRx {
            reader: BufReader::new(read_half),
            _marker: PhantomData,
        },
        FramedTx {
            writer: write_half,
            _marker: PhantomData,
        },
    )
}

#[cfg(test)]
#[path = "../../tests/native_bridge.rs"]
mod tests;
