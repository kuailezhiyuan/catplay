use super::*;

#[test]
fn ea_channel_and_low_command_word_define_the_service() {
    let mut chunk = Chunk {
        channel: frame::CMD,
        body: vec![0, 4, 0, 2, 0, 0, 0x80, 1, 8, 2, 16, 0],
    };
    decode(&mut chunk).unwrap();
    frame::validate_inner(chunk.channel, &chunk.body).unwrap();
    let message = frame::decode(chunk.channel, &chunk.body).unwrap();
    assert_eq!(message.service_type, service::HU_PROTOCOL_VERSION);
    assert_eq!(message.body, [8, 2, 16, 0]);
    chunk.body.truncate(7);
    assert_eq!(decode(&mut chunk).unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn ea_control_fields_and_media_layout() {
    for (service, field) in [
        (service::FEATURE_CONFIG_REQUEST, 1),
        (service::MATCH_STATUS, 2),
        (service::MEDIA_PROGRESS_BAR, 2),
        (service::MD_AUTHEN_RESULT, 2),
        (service::VIDEO_ENCODER_INIT_DONE, 3),
    ] {
        let mut chunk = Chunk {
            channel: frame::CMD,
            body: frame::encode(frame::CMD, service, 0, &[8, 1]),
        };
        encode(&mut chunk);
        assert_eq!(&chunk.body[..4], &[0, 2, 0, field]);
        assert_eq!(&chunk.body[4..8], &service.to_be_bytes());
        assert_eq!(&chunk.body[8..], &[8, 1]);
    }
    let video = frame::encode(frame::VIDEO, service::VIDEO_DATA, 0x12345678, &[0, 0, 0, 1, 0x65]);
    let mut chunk = Chunk {
        channel: frame::VIDEO,
        body: video.clone(),
    };
    encode(&mut chunk);
    assert_eq!(chunk.body, video);
    chunk.body[8..10].fill(0);
    decode(&mut chunk).unwrap();
    assert_eq!(chunk.body, video);
}
