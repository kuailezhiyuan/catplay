//! OpenLife's Outlet accepts only Annex-B and a keyframe bit. Carry Android's
//! timestamp with that same picture through queue eviction and IDR recovery.
//! Remove the local user_data_unregistered SEI before tracing or writing Ch2.
use openlife_md::{
    Chunk, frame,
    service::VIDEO_DATA,
    transport::{Sender, Transport, WriteCompletion},
};
use std::io;

// SEI payload type 5, 16-byte application identifier and eight hex digits.
// ASCII avoids start-code emulation at every timestamp, including 0 and wrap.
const PREFIX: &[u8] = b"\0\0\0\x01\x06\x05\x18CatPlay-P2L-PTS!";
const SIZE: usize = PREFIX.len() + 8 + 1;

pub(crate) fn timed_picture(picture: &[u8], timestamp: u32) -> Vec<u8> {
    use std::io::Write;
    let mut data = Vec::with_capacity(picture.len() + SIZE);
    data.extend_from_slice(picture);
    data.extend_from_slice(PREFIX);
    write!(data, "{timestamp:08x}").expect("write into Vec");
    data.push(0x80);
    data
}

fn restore(mut chunk: Chunk) -> Chunk {
    if chunk.channel == frame::VIDEO {
        let msg = frame::decode_ref(frame::VIDEO, &chunk.body).expect("MD video frame");
        if msg.service_type == VIDEO_DATA
            && let Some((data, tag)) = msg.body.split_last_chunk::<SIZE>()
            && let Some(digits) = tag
                .strip_prefix(PREFIX)
                .and_then(|s| s.strip_suffix(&[0x80]))
            && let Ok(text) = std::str::from_utf8(digits)
            && let Ok(timestamp) = u32::from_str_radix(text, 16)
        {
            let size = data.len();
            chunk.body.truncate(frame::head_len(frame::VIDEO) + size);
            chunk.body[..4].copy_from_slice(&(size as u32).to_be_bytes());
            chunk.body[4..8].copy_from_slice(&timestamp.to_be_bytes());
        }
    }
    chunk
}

pub(super) struct VideoTime<T>(pub T);

impl<T: Transport> Transport for VideoTime<T> {
    type Rx = T::Rx;
    type Tx = VideoTime<T::Tx>;

    fn split(self) -> (Self::Rx, Self::Tx) {
        let (rx, tx) = self.0.split();
        (rx, VideoTime(tx))
    }
}

impl<T: Sender> Sender for VideoTime<T> {
    async fn send(&mut self, chunk: Chunk) -> io::Result<()> {
        self.0.send(restore(chunk)).await
    }

    async fn send_confirmed(&mut self, chunk: Chunk) -> io::Result<()> {
        self.0.send_confirmed(restore(chunk)).await
    }

    async fn start_confirmed(&mut self, chunk: Chunk) -> io::Result<WriteCompletion> {
        self.0.start_confirmed(restore(chunk)).await
    }
}
