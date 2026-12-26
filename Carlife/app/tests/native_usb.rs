use super::*;
use openlife_md::service;
use std::sync::mpsc as blocking;
use tokio::time::timeout;

// HU protocol version, with the EA command word lacking OpenLife's channel prefix.
const VERSION: [u8; 20] = [0, 0, 0, 1, 0, 0, 0, 12, 0, 4, 0, 2, 0, 0, 0x80, 1, 8, 2, 16, 0];

fn command() -> Chunk {
    Chunk {
        channel: frame::CMD,
        body: frame::encode(frame::CMD, service::MATCH_STATUS, 0, &[8, 1]),
    }
}

fn wire(mut chunk: Chunk) -> Vec<u8> {
    ea_framing::encode(&mut chunk);
    [frame::outer_head(chunk.channel, chunk.body.len()).as_slice(), &chunk.body].concat()
}

#[test]
fn both_bulk_directions_must_belong_to_one_alternate_setting() {
    use Direction::{In, Out};
    use TransferType::{Bulk, Interrupt};
    assert_eq!(bulk_pair([].into_iter()), None);
    assert_eq!(bulk_pair([(Bulk, In, 0x83), (Interrupt, Out, 3)].into_iter()), None);
    assert_eq!(
        bulk_pair([(Bulk, Out, 5), (Interrupt, In, 0x81), (Bulk, In, 0x86)].into_iter()),
        Some((0x86, 5))
    );
}

#[tokio::test]
async fn idle_and_usb_packet_boundaries_do_not_split_or_merge_messages() {
    let mut packets = [
        Ok(VERSION[..3].to_vec()),
        Err(rusb::Error::Timeout),
        Ok(vec![]),
        Ok(VERSION[3..10].to_vec()),
        Ok([&VERSION[10..], &VERSION].concat()),
        Err(rusb::Error::NoDevice),
    ]
    .into_iter();
    let (mut rx, _tx) = NativeUsb::start(
        move |buf| {
            assert_eq!(buf.len() % 512, 0);
            let packet = packets.next().unwrap()?;
            buf[..packet.len()].copy_from_slice(&packet);
            Ok(packet.len())
        },
        |_| unreachable!(),
    )
    .unwrap()
    .split();
    for _ in 0..2 {
        let received = rx.recv().await.unwrap().unwrap();
        assert_eq!(received.channel, frame::CMD);
        let decoded = frame::decode(received.channel, &received.body).unwrap();
        assert_eq!(decoded.service_type, service::HU_PROTOCOL_VERSION);
        assert_eq!(decoded.body, [8, 2, 16, 0]);
    }
    assert!(rx.recv().await.unwrap_err().to_string().contains("bulk IN"));
}

#[tokio::test]
async fn malformed_envelopes_and_inner_lengths_fail_before_delivery() {
    let mut mismatch = VERSION.to_vec();
    mismatch[9] += 1;
    for packet in [frame::outer_head(frame::CMD, frame::MAX_MESSAGE as usize).to_vec(), mismatch] {
        let (incoming, packets) = mpsc::channel(1);
        incoming.send(Ok(packet.into())).await.unwrap();
        drop(incoming);
        let mut rx = Rx {
            packets,
            pending: Bytes::new(),
        };
        assert_eq!(rx.recv().await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}

#[tokio::test]
async fn writes_complete_only_after_the_body_and_do_not_block_input() {
    let (entered, waiting) = oneshot::channel();
    let (resume, gate) = blocking::channel();
    let mut entered = Some(entered);
    let mut input = Some(VERSION);
    let (mut rx, mut tx) = NativeUsb::start(
        move |buf| {
            let packet = input.take().ok_or(rusb::Error::NoDevice)?;
            buf[..packet.len()].copy_from_slice(&packet);
            Ok(packet.len())
        },
        move |buf| {
            if buf.len() > frame::OUTER_HEAD {
                entered.take().unwrap().send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            Ok(buf.len())
        },
    )
    .unwrap()
    .split();
    let mut done = tx.start_confirmed(command()).await.unwrap().into_pending().unwrap();
    waiting.await.unwrap();
    assert!(timeout(Duration::from_millis(10), &mut done).await.is_err());
    assert_eq!(rx.recv().await.unwrap().unwrap().channel, frame::CMD);
    resume.send(()).unwrap();
    done.await.unwrap();
}

#[tokio::test]
async fn short_writes_and_dropped_confirmation_preserve_order_and_transfer_limit() {
    let video = Chunk {
        channel: frame::VIDEO,
        body: frame::encode(frame::VIDEO, service::VIDEO_DATA, 100, &vec![0x55; TRANSFER * 2]),
    };
    let expected = [wire(video.clone()), wire(command())].concat();
    let (output, written) = blocking::channel();
    let (_rx, mut tx) = NativeUsb::start(
        |_| Err(rusb::Error::NoDevice),
        move |buf| {
            assert!(buf.len() <= TRANSFER);
            let n = buf.len().min(1023);
            output.send(buf[..n].to_vec()).unwrap();
            Ok(n)
        },
    )
    .unwrap()
    .split();
    drop(tx.start_confirmed(video).await.unwrap());
    tx.send_confirmed(command()).await.unwrap();
    let parts: Vec<_> = written.try_iter().collect();
    assert_eq!(parts[0].len(), frame::OUTER_HEAD);
    assert_eq!(parts.concat(), expected);
}

#[tokio::test]
async fn invalid_frame_never_reaches_usb_and_failed_write_closes_the_lane() {
    let mut calls = 0;
    let (_rx, mut tx) = NativeUsb::start(
        |_| Err(rusb::Error::NoDevice),
        move |buf| {
            calls += 1;
            match calls {
                1 => Ok(buf.len()),
                2 => Ok(0),
                _ => unreachable!(),
            }
        },
    )
    .unwrap()
    .split();
    let mut invalid = command();
    invalid.body.pop();
    assert_eq!(tx.send(invalid).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(tx.send_confirmed(command()).await.unwrap_err().kind(), io::ErrorKind::WriteZero);
    assert_eq!(tx.send(command()).await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
}

#[tokio::test]
async fn closing_session_stops_workers_after_the_current_transfer() {
    let (entered, waiting) = oneshot::channel();
    let (resume, gate) = blocking::channel();
    let (reads, mut read_closed) = mpsc::channel::<()>(1);
    let (writes, mut write_closed) = mpsc::channel(2);
    let mut entered = Some(entered);
    let (rx, mut tx) = NativeUsb::start(
        move |_| {
            assert!(!reads.is_closed());
            thread::sleep(Duration::from_millis(1));
            Err(rusb::Error::Timeout)
        },
        move |buf| {
            writes.blocking_send(buf.len()).unwrap();
            if let Some(entered) = entered.take() {
                entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            Ok(buf.len())
        },
    )
    .unwrap()
    .split();
    let done = tx.start_confirmed(command()).await.unwrap();
    waiting.await.unwrap();
    drop((rx, tx, done));
    resume.send(()).unwrap();
    timeout(Duration::from_secs(1), async {
        assert_eq!(read_closed.recv().await, None);
        assert_eq!(write_closed.recv().await, Some(frame::OUTER_HEAD));
        assert_eq!(write_closed.recv().await, None);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn honda_native_bulk_negotiates_video_and_touch_without_music_focus() {
    use crate::{
        carlife_output::session::Host, config::Config, diagnostics::Diagnostics, monitor::Monitor, proxy_rpc::car_manager::CarManager,
    };
    use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
    use openlife_md::{InputEvent, media::Media, proto};
    use std::sync::atomic::Ordering;

    let (hu, reads) = blocking::channel::<Vec<u8>>();
    let (writes, packets) = mpsc::channel(8);
    let mut replies = Rx {
        packets,
        pending: Bytes::new(),
    };
    let transport = NativeUsb::start(
        move |buf| match reads.recv_timeout(READ_POLL) {
            Ok(data) => {
                buf[..data.len()].copy_from_slice(&data);
                Ok(data.len())
            }
            Err(blocking::RecvTimeoutError::Timeout) => Err(rusb::Error::Timeout),
            Err(blocking::RecvTimeoutError::Disconnected) => Err(rusb::Error::NoDevice),
        },
        move |buf| {
            writes
                .blocking_send(Ok(Bytes::copy_from_slice(buf)))
                .map_err(|_| rusb::Error::NoDevice)?;
            Ok(buf.len())
        },
    )
    .unwrap();
    struct NoopAlsa;
    impl crate::audio::usb_alsa::AlsaBackend for NoopAlsa {
        fn probe_rate(&self) -> Option<u32> {
            None
        }
        fn open(&self, _requested_rate: u32) -> Result<Box<dyn crate::audio::usb_alsa::AlsaStream>, String> {
            Err("unused".into())
        }
    }
    let link = CarManager::new(Config::default());
    link.set_usb_alsa_media(crate::audio::usb_alsa::UsbAlsaMedia::start_with_backend(Arc::new(NoopAlsa)));
    let diagnostics = Diagnostics::new();
    diagnostics.set_debug(true);
    let host = Host {
        native_usb: true,
        link: link.clone(),
        monitor: Monitor::new(diagnostics.clone()),
        shared: AirPlayServerShared::new(),
    };
    let send = |command: u32, payload: &[u8]| {
        let channel = command >> 16;
        let mut body = frame::encode(channel, command, 0, payload);
        body[4..6].fill(0);
        hu.send([frame::outer_head(channel, body.len()).as_slice(), &body].concat())
            .unwrap();
    };
    async fn expect(replies: &mut Rx, command: u32) -> Vec<u8> {
        loop {
            let chunk = frame::read_chunk(replies).await.unwrap().unwrap();
            assert_ne!(chunk.channel, frame::MEDIA);
            let msg = frame::decode(chunk.channel, &chunk.body).unwrap();
            if msg.service_type == command {
                if command == service::MATCH_STATUS {
                    assert_eq!(&chunk.body[2..4], &[0, 2]);
                }
                return msg.body;
            }
        }
    }
    let check = async {
        hu.send(VERSION.to_vec()).unwrap();
        expect(&mut replies, service::MATCH_STATUS).await;
        let info = expect(&mut replies, service::MD_INFO).await;
        assert_eq!(proto::decode_mobile_identity(&info).unwrap().device.os, "iOS");
        send(service::HU_VIDEO_ENCODER_INIT, &[8, 128, 10, 16, 208, 5, 24, 30]);
        expect(&mut replies, service::VIDEO_ENCODER_INIT_DONE).await;
        send(service::HU_VIDEO_ENCODER_START, &[]);
        while !link.0.video_enabled.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        // The phone can play before the HU reports a channel, or with no report at all.
        let sink = link.0.outlet.sink();
        sink.media(Media::Format { rate: 44100, channels: 2 });
        sink.media(Media::Pcm {
            timestamp_ms: 0,
            data: vec![1; 4096],
        });
        let initial = expect(&mut replies, service::MODULE_STATUS).await;
        assert!(proto::decode_module_statuses(&initial).contains(&(3, 0)));
        for statistic in [None, Some(b"\x22\x0812345678"), Some(b"\x22\x0820772104")] {
            if let Some(body) = statistic {
                send(service::HU_STATISTIC_INFO, body);
            }
            send(service::HU_MODULE_CONTROL, &[8, 3, 16, 1]);
            assert_eq!(expect(&mut replies, service::MODULE_STATUS).await, proto::module_status(3, 0));
        }
        let idr = Bytes::from_static(&[0, 0, 0, 1, 0x65, 1]);
        link.record_phone(1);
        link.phone_screen_started(1, 1);
        link.phone_video(1, 1, idr.clone(), 1, true);
        assert_eq!(expect(&mut replies, service::VIDEO_DATA).await, idr);
        let down = InputEvent::Action {
            touch: proto::TouchAction { action: 0, x: 10, y: 12 },
            second: None,
        };
        send(down.service_type(), &down.encode());
        while diagnostics.status()["touch"]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(diagnostics.status()["touch"][0]["msg_id"], down.service_type());
    };
    tokio::select! {
        result = host.run_transport(transport) => panic!("native session ended early: {result:?}"),
        result = timeout(Duration::from_secs(4), check) => result.expect("native handshake, video and touch"),
    }
}
