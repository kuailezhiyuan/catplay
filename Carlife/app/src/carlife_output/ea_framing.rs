//! The native EA link multiplexes the same channels as AOA. In EA the
//! envelope supplies the channel and the last two header bytes name the command.
use openlife_md::{Chunk, frame, service};
use std::io;

pub(super) fn decode(chunk: &mut Chunk) -> io::Result<()> {
    let size = frame::head_len(chunk.channel);
    let header = chunk
        .body
        .get_mut(..size)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "truncated CarLife EA header"))?;
    header[size - 4..size - 2].copy_from_slice(&(chunk.channel as u16).to_be_bytes());
    Ok(())
}

// Called after OpenLife has validated the complete outgoing message. Media
// already carries the channel and low command word in the expected positions.
pub(super) fn encode(chunk: &mut Chunk) {
    if matches!(chunk.channel, frame::CMD | frame::TOUCH) {
        let command = u32::from_be_bytes(chunk.body[4..8].try_into().unwrap());
        let field: u16 = match command {
            service::FEATURE_CONFIG_REQUEST => 1,
            service::MATCH_STATUS | service::MEDIA_PROGRESS_BAR | service::MD_AUTHEN_RESULT => 2,
            _ => 3,
        };
        chunk.body[2..4].copy_from_slice(&field.to_be_bytes());
    }
}

#[cfg(test)]
#[path = "../../tests/ea_framing.rs"]
mod tests;
