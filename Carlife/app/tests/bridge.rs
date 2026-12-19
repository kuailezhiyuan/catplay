use super::*;
use crate::{
    carlife_output::session::Host,
    diagnostics::Diagnostics,
    monitor::Monitor,
    proxy_rpc::car_manager::CarManager,
    test_support::{TCP_TEST, renderer},
};
use catplay_carplay::carplay_rx::sink::AirPlayServerShared;
use openlife_md::auth;
use openlife_tcp::{Connection, Listeners, TcpReceiver, TcpSender};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);
// Other HU tests listen on 127.0.0.1 at the same seven protocol ports.
#[cfg(target_os = "linux")]
const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
#[cfg(not(target_os = "linux"))]
const IP: Ipv4Addr = Ipv4Addr::LOCALHOST;

struct Peer(TcpReceiver, TcpSender);

impl Peer {
    fn new(connection: Connection) -> Self {
        let (rx, tx) = connection.split();
        Self(rx, tx)
    }

    async fn send(&mut self, service: u32, timestamp: u32, body: &[u8]) {
        let channel = service >> 16;
        self.1
            .send_confirmed(Chunk {
                channel,
                body: frame::encode(channel, service, timestamp, body),
            })
            .await
            .unwrap();
    }

    async fn next(&mut self) -> Message {
        loop {
            let frame = self.0.recv().await.unwrap().expect("TCP peer closed");
            let message = frame::decode_owned(frame.channel, frame.body).unwrap();
            if message.service_type != VIDEO_HEARTBEAT {
                return message;
            }
        }
    }

    async fn expect(&mut self, service: u32) -> Vec<u8> {
        let message = timeout(LIMIT, self.next())
            .await
            .unwrap_or_else(|e| panic!("waiting for {service:#x}: {e}"));
        assert_eq!(message.service_type, service, "received {message:?}");
        message.body
    }

    async fn check(&mut self, service: u32, timestamp: u32, body: &[u8]) {
        assert_eq!(
            self.next().await,
            Message {
                service_type: service,
                timestamp_ms: (frame::head_len(service >> 16) == 12).then_some(timestamp),
                body: body.to_vec(),
            }
        );
    }

    async fn features(&mut self) {
        self.send(FEATURE_CONFIG_REQUEST, 0, &[]).await;
        let response = proto::decode_feature_config_list(&self.expect(HU_FEATURE_CONFIG_RESPONSE).await);
        assert!(response.features.contains(&("CONNECT_TYPE".to_owned(), 5)));
        assert!(
            response
                .features
                .contains(&("CONTENT_ENCRYPTION".to_owned(), 0))
        );
        assert!(!response.features.iter().any(|(k, _)| k == "USB_MTU"));
        assert_eq!(response.hu_bt_audio_support, Some(false));
    }

    async fn challenge(&mut self) -> String {
        self.send(MATCH_STATUS, 0, &proto::protocol_version_match_status(proto::MATCH))
            .await;
        let mobile = proto::MobileIdentity {
            device: DeviceInfo {
                brand: "Test".into(),
                model: "Phone".into(),
                ..Default::default()
            },
            sdk: "33".into(),
            ..Default::default()
        };
        self.send(MD_INFO, 0, &mobile.encode()).await;
        self.expect(HU_STATISTIC_INFO).await;
        self.expect(HU_INFO).await;
        let challenge = self.expect(HU_AUTHEN_REQUEST).await;
        let nonce = proto::decode_authen_request(&challenge)
            .unwrap()
            .strip_prefix("2.0;")
            .unwrap();
        self.send(MD_AUTHEN_RESULT, 0, &proto::authen_result(true))
            .await;
        auth::answer_md5_v2(&mobile, nonce)
    }

    async fn start(&mut self, answer: &str) {
        self.send(MD_AUTHEN_RESPONSE, 0, &proto::authen_response(answer))
            .await;
        assert_eq!(proto::decode_authen_result(&self.expect(HU_AUTHEN_RESULT).await), Some(true));
        let video = self.expect(HU_VIDEO_ENCODER_INIT).await;
        assert_eq!(
            proto::checked_video_encoder_info(&video),
            Some(VideoEncoderInfo {
                width: 1280,
                height: 720,
                frame_rate: 30
            })
        );
        self.send(VIDEO_ENCODER_INIT_DONE, 0, &video).await;
        self.expect(HU_VIDEO_ENCODER_START).await;
    }

    async fn reset(&mut self) {
        // Independent TCP sockets may interleave. Assert order within each lane.
        let mut lanes = [
            vec![(MIC_RECORD_END, vec![]), (MODULE_STATUS, proto::modules_at_rest())].into_iter(),
            vec![].into_iter(),
            vec![(MEDIA_STOP, vec![])].into_iter(),
            vec![(NAVI_TTS_END, vec![])].into_iter(),
            vec![
                (VR_STOP, vec![]),
                (VR_MODULE_STATUS, proto::module_status(proto::VR_MODULE, proto::MODULE_IDLE)),
            ]
            .into_iter(),
        ];
        for _ in 0..6 {
            let message = self.next().await;
            let channel = (message.service_type >> 16) as usize;
            assert_eq!(lanes[channel - 1].next(), Some((message.service_type, message.body)));
        }
    }
}

struct Output {
    commands: mpsc::UnboundedSender<mpsc::Sender<Command>>,
    video: mpsc::UnboundedSender<(u32, Vec<u8>)>,
    stopped: Arc<AtomicBool>,
}

impl Projection for Output {
    fn acquired(&self, commands: mpsc::Sender<Command>) -> AppResult<()> {
        self.commands.send(commands)?;
        Ok(())
    }

    fn video_sink(&self) -> impl FnMut(u32, Vec<u8>) + Send {
        |timestamp_ms, data| self.video.send((timestamp_ms, data)).unwrap()
    }

    fn stopped(&self) {
        assert!(!self.stopped.swap(true, Ordering::SeqCst));
    }
}

async fn wired() -> (Peer, SessionHandle, tokio::task::JoinHandle<AppResult<()>>) {
    let (car, handle, md) = wired_paused().await;
    (car, handle, tokio::spawn(md))
}

async fn wired_paused() -> (Peer, SessionHandle, impl Future<Output = AppResult<()>> + Unpin) {
    let link = CarManager::with_renderer(Default::default(), renderer());
    let host = Host {
        link: link.clone(),
        shared: AirPlayServerShared::new(),
        monitor: Monitor::new(Diagnostics::new()),
    };
    let listeners = Listeners::bind(openlife_tcp::addresses(Ipv4Addr::LOCALHOST.into(), [0; 7]))
        .await
        .unwrap();
    let addresses = listeners.local_addresses().unwrap();
    let (car, md) = tokio::join!(openlife_tcp::connect(addresses, LIMIT), listeners.accept(LIMIT));
    let mut car = Peer::new(car.unwrap());
    let mut task = Box::pin(async move { host.run_transport(md.unwrap()).await });
    tokio::select! {
        result = &mut task => panic!("MD ended during setup: {result:?}"),
        _ = start_car(&mut car) => {}
    }
    (car, link.session().unwrap(), task)
}

async fn start_car(car: &mut Peer) {
    car.send(HU_PROTOCOL_VERSION, 0, &proto::protocol_version(2, 0))
        .await;
    car.send(HU_STATISTIC_INFO, 0, b"\x22\x0820772104").await;
    while car.next().await.service_type != MODULE_STATUS {}
    car.send(
        HU_VIDEO_ENCODER_INIT,
        0,
        &proto::video_encoder_info(VideoEncoderInfo {
            width: 1280,
            height: 720,
            frame_rate: 30,
        }),
    )
    .await;
    while car.next().await.service_type != VIDEO_ENCODER_INIT_DONE {}
    car.check(FOREGROUND, 0, &[]).await;
    car.send(HU_VIDEO_ENCODER_START, 0, &[]).await;
}

struct Running {
    stop: watch::Sender<AttemptState>,
    acquired: mpsc::UnboundedReceiver<mpsc::Sender<Command>>,
    projected: mpsc::UnboundedReceiver<(u32, Vec<u8>)>,
    stopped: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<AppResult<()>>,
}

async fn android(handle: SessionHandle) -> (Peer, Running) {
    let (stop, cancel) = watch::channel(AttemptState::Running);
    let (commands, acquired) = mpsc::unbounded_channel();
    let (video, projected) = mpsc::unbounded_channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let output = Output {
        commands,
        video,
        stopped: stopped.clone(),
    };
    let addresses = openlife_tcp::default_addresses(IP.into());
    let listeners = Listeners::bind(addresses).await.unwrap();
    let task = tokio::spawn(run(
        1,
        IP,
        handle,
        VideoEncoderInfo {
            width: 1280,
            height: 720,
            frame_rate: 30,
        },
        output,
        cancel,
    ));
    let mut phone = Peer::new(listeners.accept(LIMIT).await.unwrap());
    phone
        .check(HU_PROTOCOL_VERSION, 0, &proto::protocol_version(4, 2))
        .await;
    (
        phone,
        Running {
            stop,
            acquired,
            projected,
            stopped,
            task,
        },
    )
}

#[tokio::test(flavor = "current_thread")]
async fn cancelling_during_tcp_confirmation_recovers_the_writer_and_finishes_input() {
    use openlife_md::input::{KEY_VR_START, Pointer};
    let press = InputEvent::Key(KEY_VR_START);
    let release = InputEvent::Key(KEY_VR_STOP);
    let touch = |action| InputEvent::Packed(PackedTouch::new(action, vec![Pointer { id: 1, x: 7, y: 8 }]).unwrap());
    timeout(LIMIT, async {
        // First cancel with the press in flight, then with the release in flight.
        cancel_during_write(None, press.clone(), Some(release.clone())).await;
        cancel_during_write(Some(press), release, None).await;
        cancel_during_write(Some(touch(0)), touch(1), None).await;
    })
    .await
    .expect("Ch6 handoff with an unconfirmed write");
}

async fn cancel_during_write(before: Option<InputEvent>, in_flight: InputEvent, cleanup: Option<InputEvent>) {
    use std::task::{Context, Waker};
    let listeners = Listeners::bind(openlife_tcp::addresses(IP.into(), [0; 7]))
        .await
        .unwrap();
    let addresses = listeners.local_addresses().unwrap();
    let (connection, peer) = tokio::try_join!(openlife_tcp::connect(addresses, LIMIT), listeners.accept(LIMIT)).unwrap();
    let mut peer = Peer::new(peer);
    let (reader, tx) = connection.split();
    let (reader, keep_reader) = HuHalf::new(reader);
    let (mut writer, mut returned) = HuHalf::new(PhoneWriter {
        tx,
        pending_input: None,
        touch: None,
        voice: false,
    });
    let packet = |event: &InputEvent| Chunk {
        channel: frame::TOUCH,
        body: frame::encode(frame::TOUCH, event.service_type(), 0, &event.encode()),
    };
    if let Some(event) = before {
        writer.send_confirmed(packet(&event)).await.unwrap();
        peer.check(event.service_type(), 0, &event.encode()).await;
    }
    let chunk = packet(&in_flight);
    let mut pending = Box::pin(async move {
        let _reader = reader;
        writer.send_confirmed(chunk).await
    });
    // The current-thread TCP worker cannot confirm until this test yields.
    assert!(
        pending
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(pending);
    let writer = returned
        .try_recv()
        .expect("writer must be returned synchronously");
    let mut finish = Box::pin(writer.finish_input());
    assert!(
        finish
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending(),
        "closed before confirming {in_flight:?}"
    );
    finish.await.unwrap();
    drop(keep_reader);
    peer.check(in_flight.service_type(), 0, &in_flight.encode())
        .await;
    if let Some(event) = cleanup {
        peer.check(event.service_type(), 0, &event.encode()).await;
    }
    assert!(peer.0.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn two_tcp_links_preserve_early_controls_audio_and_recording_until_cancel() {
    let _serial = TCP_TEST.lock().await;
    timeout(Duration::from_secs(12), exercise())
        .await
        .expect("two TCP links");
}

async fn exercise() {
    let (mut car, handle, md) = wired().await;
    let (mut rejected, mut bridge) = android(handle.clone()).await;
    let addresses = openlife_tcp::default_addresses(IP.into());
    rejected.features().await;
    rejected.send(MIC_RECOG_START, 0, &[]).await;
    let listeners = Listeners::bind(addresses).await.unwrap();
    rejected
        .send(MATCH_STATUS, 0, &proto::protocol_version_match_status(0))
        .await;
    assert!(rejected.0.recv().await.unwrap().is_none());
    let mut phone = Peer::new(listeners.accept(LIMIT).await.unwrap());
    phone
        .check(HU_PROTOCOL_VERSION, 0, &proto::protocol_version(4, 0))
        .await;
    let answer = phone.challenge().await;
    phone.features().await;
    let mut mixed = proto::module_statuses(&[(proto::PHONE_MODULE, 1), (proto::MUSIC_MODULE, 2), (97, 77)]);
    mixed.extend_from_slice(&[0x78, 0x01]); // Unknown protobuf field must survive as well.
    let media = proto::media_info(
        &openlife_md::now_playing::Track {
            song: Some("test".into()),
            ..Default::default()
        },
        &[],
        "test",
    );
    phone.send(MODULE_STATUS, 0, &mixed).await;
    phone.send(MEDIA_INFO, 0, &media).await;
    assert!(bridge.acquired.is_empty());
    phone.start(&answer).await;
    let commands = bridge.acquired.recv().await.unwrap();
    car.check(MODULE_STATUS, 0, &mixed).await;
    car.check(MEDIA_INFO, 0, &media).await;
    phone.send(VIDEO_DATA, 712, &[0, 0, 0, 1, 0x65]).await;
    assert_eq!(bridge.projected.recv().await.unwrap(), (712, vec![0, 0, 0, 1, 0x65]));

    phone.send(DATA_SUBSCRIBE_DONE, 0, &[]).await;
    phone.send(MIC_RECOG_START, 0, &[]).await;
    car.check(MIC_RECOG_START, 0, &[]).await;
    for (service, ts, data) in [
        (MEDIA_INIT, 0, proto::media_init(44100, 2)),
        (MEDIA_STOP, 0, vec![]),
        (MEDIA_INIT, 0, proto::media_init(44100, 2)),
        (MEDIA_DATA, 123, vec![1, 2, 3, 4]),
        (MEDIA_DATA_ENCODE, 124, vec![9, 8]),
        (MEDIA_STOP, 125, vec![]),
        (MEDIA_STOP, 126, vec![]),
        (NAVI_TTS_INIT, 0, proto::media_init(16000, 1)),
        (NAVI_TTS_DATA, 234, vec![3, 4]),
        (NAVI_TTS_INTERRUPT, 235, vec![]),
        (NAVI_TTS_FEED_END, 236, vec![]),
        (NAVI_TTS_END, 237, vec![]),
        (VR_MODULE_STATUS, 0, proto::module_status(4, 1)),
        (VR_INIT, 0, proto::media_init(16000, 1)),
        (VR_DATA, 345, vec![5, 6]),
        (VR_STOP, 346, vec![]),
    ] {
        phone.send(service, ts, &data).await;
        car.check(service, ts, &data).await;
    }
    for (service, ts, body) in [
        (HU_MODULE_CONTROL, 0, vec![8, 3, 16, 1]),
        (HU_PAUSE_MEDIA, 0, vec![]),
        (0x0003_8001, 400, vec![11, 12]), // Opaque Ch3 response.
        (NAVI_TTS_DONE, 456, vec![]),
        (VR_AUDIO_DONE, 567, vec![]),
        (VR_MIC_DATA, 678, vec![7, 8, 9, 10]),
    ] {
        car.send(service, ts, &body).await;
        phone.check(service, ts, &body).await;
    }
    phone.send(MIC_RECORD_END, 0, &[]).await;
    car.check(MIC_RECORD_END, 0, &[]).await;
    // A later response on the same TCP lane must arrive without the revoked sample.
    car.send(VR_MIC_DATA, 679, &[11, 12]).await;
    car.send(VR_AUDIO_DONE, 680, &[]).await;
    phone.check(VR_AUDIO_DONE, 680, &[]).await;
    commands.send(Command::Pause).await.unwrap();
    phone.expect(HU_VIDEO_ENCODER_PAUSE).await;
    commands.send(Command::Resume).await.unwrap();
    phone.expect(HU_VIDEO_ENCODER_START).await;

    use openlife_md::{InputEvent, input::*};
    let points = vec![Pointer { id: 3, x: 12, y: 34 }];
    let down = InputEvent::Packed(PackedTouch::new(0, points.clone()).unwrap());
    let mut both = points.clone();
    both.push(Pointer { id: 7, x: 56, y: 78 });
    let second_down = InputEvent::Packed(PackedTouch::new(0x105, both.clone()).unwrap());
    let second_up = InputEvent::Packed(PackedTouch::new(0x106, both).unwrap());
    let voice = InputEvent::Key(KEY_VR_START);
    for event in [down, second_down, second_up, voice] {
        commands.send(Command::Input(event.clone())).await.unwrap();
        phone.check(event.service_type(), 0, &event.encode()).await;
    }
    // Cancellation must skip commands the HU has not yet taken, including MIC.
    commands
        .try_send(Command::RawFrame(Chunk {
            channel: frame::VR,
            body: frame::encode(frame::VR, VR_MIC_DATA, 999, &[12, 13]),
        }))
        .unwrap();
    bridge.stop.send(AttemptState::Superseded).unwrap();
    for event in [
        InputEvent::Packed(PackedTouch::new(3, points).unwrap()),
        InputEvent::Key(KEY_VR_STOP),
    ] {
        phone.check(event.service_type(), 0, &event.encode()).await;
    }
    bridge.task.await.unwrap().unwrap();
    assert!(bridge.stopped.load(Ordering::SeqCst));
    assert!(commands.is_closed());
    assert!(phone.0.recv().await.unwrap().is_none());
    car.reset().await;
    let next = handle.acquire_native().await.unwrap();
    next.release().await.unwrap();
    car.reset().await;
    drop(car);
    md.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelled_after_md_grant_waits_for_the_unread_session_to_reset() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (mut car, handle, mut md) = wired_paused().await;
        let (mut phone, mut bridge) = android(handle.clone()).await;
        let answer = phone.challenge().await;
        phone.start(&answer).await;
        phone.send(VIDEO_DATA, 1, &[1]).await;
        bridge.projected.recv().await.unwrap();

        // Poll MD on this thread, then cancel without yielding to the HU task.
        // MD owns the lanes, but the bridge has not read its grant yet.
        tokio::select! {
            biased;
            result = &mut md => panic!("MD ended during takeover: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(matches!(
            handle.try_send(openlife_md::HostCommand::Microphone(false)),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        bridge.stop.send(AttemptState::Superseded).unwrap();
        assert!(phone.0.recv().await.unwrap().is_none());
        assert!(bridge.acquired.is_empty());
        assert!(bridge.stopped.load(Ordering::SeqCst));
        assert!(!bridge.task.is_finished(), "MD has not run the reset yet");

        let md = tokio::spawn(md);
        bridge.task.await.unwrap().unwrap();
        let next = handle.acquire_native().await.unwrap();
        car.reset().await;
        next.release().await.unwrap();
        car.reset().await;
        drop(car);
        md.await.unwrap().unwrap();
    })
    .await
    .expect("cancel between grant and delivery");
}

#[tokio::test]
async fn queue_overflow_stops_hu_but_drains_the_submitted_request() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (mut car, handle, md) = wired_paused().await;
        let (mut phone, bridge) = android(handle).await;
        let answer = phone.challenge().await;
        phone.start(&answer).await;
        for _ in 0..=QUEUE_FRAMES {
            phone.send(MEDIA_STOP, 0, &[]).await;
        }
        assert!(phone.0.recv().await.unwrap().is_none());
        assert!(bridge.stopped.load(Ordering::SeqCst));
        assert!(!bridge.task.is_finished(), "MD has not answered the request");

        let md = tokio::spawn(md);
        let error = bridge.task.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("queue"), "{error:?}");
        assert!(bridge.acquired.is_empty());
        assert!(bridge.stopped.load(Ordering::SeqCst));
        car.reset().await;
        drop(car);
        md.await.unwrap().unwrap();
    })
    .await
    .expect("queue overflow during takeover");
}

#[tokio::test]
async fn hu_failure_during_takeover_still_reports_a_closed_md() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (car, handle, md) = wired_paused().await;
        let (mut phone, mut bridge) = android(handle).await;
        let answer = phone.challenge().await;
        phone.start(&answer).await;
        phone.send(VIDEO_DATA, 1, &[1]).await;
        bridge.projected.recv().await.unwrap();
        phone.send(MATCH_STATUS, 0, &[]).await;
        assert!(phone.0.recv().await.unwrap().is_none());
        assert!(!bridge.task.is_finished());
        assert!(bridge.stopped.load(Ordering::SeqCst));

        drop(md);
        let error = bridge.task.await.unwrap().unwrap_err();
        assert_eq!(error.downcast_ref::<NativeError>(), Some(&NativeError::Closed));
        assert!(bridge.acquired.is_empty());
        drop(car);
    })
    .await
    .expect("HU failed before MD answered");
}

#[tokio::test]
async fn failed_authentication_stops_without_trying_another_version_or_acquiring_native() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (car, handle, md) = wired().await;
        let (mut phone, bridge) = android(handle).await;
        phone.challenge().await;
        phone
            .send(MD_AUTHEN_RESPONSE, 0, &proto::authen_response("wrong"))
            .await;
        assert_eq!(proto::decode_authen_result(&phone.expect(HU_AUTHEN_RESULT).await), Some(false));
        let error = bridge.task.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("invalid MD challenge response"), "{error:?}");
        assert!(bridge.acquired.is_empty());
        assert!(!bridge.stopped.load(Ordering::SeqCst));
        drop(car);
        md.await.unwrap().unwrap();
    })
    .await
    .expect("strict authentication");
}

#[tokio::test]
async fn invalid_match_status_ends_the_first_handshake() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (car, handle, md) = wired().await;
        for body in [vec![], vec![8, 0, 16], proto::protocol_version_match_status(2)] {
            let (mut phone, bridge) = android(handle.clone()).await;
            phone.send(MATCH_STATUS, 0, &body).await;
            let error = bridge.task.await.unwrap().unwrap_err();
            assert!(error.to_string().contains("invalid Android MATCH_STATUS"), "{error:?}");
            assert!(bridge.acquired.is_empty());
        }
        drop(car);
        md.await.unwrap().unwrap();
    })
    .await
    .expect("invalid status must not trigger another dial");
}

#[test]
fn a_queued_idr_after_md_exit_cannot_start_projection() {
    let (commands, _commands) = mpsc::unbounded_channel();
    let (video, received) = mpsc::unbounded_channel();
    let output = Output {
        commands,
        video,
        stopped: Arc::default(),
    };
    let (ready, _ready) = oneshot::channel();
    let (failure, mut failed) = oneshot::channel();
    let (tx, _frames) = mpsc::channel(1);
    let mut emit = phone_events(&output, ready, failure, tx);
    emit(Event::Control(Message {
        service_type: MD_EXIT,
        timestamp_ms: None,
        body: vec![],
    }));
    emit(Event::Video {
        timestamp_ms: 1,
        data: vec![0, 0, 0, 1, 0x65, 1],
    });
    assert!(failed.try_recv().unwrap().to_string().contains("ended"));
    assert!(received.is_empty());
}

#[tokio::test]
async fn pending_frames_have_independent_frame_and_byte_limits() {
    let (tx, mut rx) = mpsc::channel(2);
    let bytes = Arc::new(Semaphore::new(64));
    let audio = |len| Message {
        service_type: MEDIA_DATA,
        timestamp_ms: Some(1),
        body: vec![0; len],
    };
    enqueue(&tx, &bytes, audio(32)).unwrap();
    assert!(
        enqueue(&tx, &bytes, audio(16))
            .unwrap_err()
            .to_string()
            .contains("byte limit")
    );
    drop(rx.recv().await.unwrap());
    assert_eq!(bytes.available_permits(), 64);
    for _ in 0..2 {
        enqueue(&tx, &bytes, audio(1)).unwrap();
    }
    assert!(
        enqueue(&tx, &bytes, audio(1))
            .unwrap_err()
            .to_string()
            .contains("queue")
    );
}

#[tokio::test]
async fn cancelling_busy_takeover_does_not_wait_for_or_release_the_other_owner() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (mut car, handle, md) = wired().await;
        let current = handle.acquire_native().await.unwrap();
        let (mut phone, mut bridge) = android(handle.clone()).await;
        let answer = phone.challenge().await;
        phone.start(&answer).await;
        phone.send(VIDEO_DATA, 1, &[1]).await;
        bridge.projected.recv().await.unwrap();
        bridge.stop.send(AttemptState::Superseded).unwrap();
        bridge.task.await.unwrap().unwrap();
        assert!(bridge.acquired.is_empty());
        assert!(!bridge.stopped.load(Ordering::SeqCst));
        assert_eq!(handle.acquire_native().await.unwrap_err(), NativeError::Busy);
        current.release().await.unwrap();
        car.reset().await;
        drop(car);
        md.await.unwrap().unwrap();
    })
    .await
    .expect("cancel while another Native owner holds the lanes");
}

#[tokio::test]
async fn busy_native_keeps_hu_responsive_and_car_disconnect_retains_the_native_error() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (mut car, handle, md) = wired().await;
        let previous = handle.acquire_native().await.unwrap();
        let (mut phone, mut bridge) = android(handle).await;
        let answer = phone.challenge().await;
        phone.start(&answer).await;
        phone.features().await;
        let headers = vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1];
        phone.send(VIDEO_DATA, 701, &headers).await;
        assert_eq!(bridge.projected.recv().await.unwrap(), (701, headers));
        assert!(bridge.acquired.is_empty());

        previous.release().await.unwrap();
        car.reset().await;
        let commands = bridge.acquired.recv().await.unwrap();
        drop(car);
        md.await.unwrap().unwrap();
        let error = bridge.task.await.unwrap().unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<NativeError>(),
                Some(NativeError::Closed | NativeError::RecoveryFailed)
            ),
            "{error:?}"
        );
        assert!(bridge.stopped.load(Ordering::SeqCst));
        assert!(commands.is_closed());
    })
    .await
    .expect("waiting for Native and car disconnect");
}

#[tokio::test]
async fn version_rejections_exhaust_only_the_standard_plaintext_versions() {
    let _serial = TCP_TEST.lock().await;
    timeout(LIMIT, async {
        let (car, handle, md) = wired().await;
        let (mut phone, bridge) = android(handle).await;
        let mismatch = proto::protocol_version_match_status(0);
        for (major, minor) in [(4, 0), (3, 0), (2, 0)] {
            let listeners = Listeners::bind(openlife_tcp::default_addresses(IP.into()))
                .await
                .unwrap();
            phone.send(MATCH_STATUS, 0, &mismatch).await;
            phone = Peer::new(listeners.accept(LIMIT).await.unwrap());
            phone
                .check(HU_PROTOCOL_VERSION, 0, &proto::protocol_version(major, minor))
                .await;
            phone.features().await;
        }
        phone.send(MATCH_STATUS, 0, &mismatch).await;
        let error = bridge.task.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("protocol version mismatch"), "{error:?}");
        assert!(bridge.acquired.is_empty());
        drop(car);
        md.await.unwrap().unwrap();
    })
    .await
    .expect("bounded version negotiation");
}

// Exercise the actual MD select loop, including its shutdown path. Use a second
// loopback address only inside this fixture, after checking the AP restriction.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn manager_polls_both_transports_through_switch_and_shutdown() {
    use crate::{
        config::{CarLifeTransport, Config},
        test_support::TestHu,
        web::SourceRequest,
    };
    use openlife_md::{InputEvent, PackedTouch, Pointer};
    let _serial = TCP_TEST.lock().await;
    let hu_ip = Ipv4Addr::new(127, 0, 0, 3);
    let dir = std::env::temp_dir().join(format!("bridge-driver-{}", std::process::id()));
    let link = CarManager::with_renderer(
        Config {
            carlife_transport: CarLifeTransport::TcpListen,
            carlife_tcp_bind: hu_ip.into(),
            persist_dir: dir.clone(),
            ..Default::default()
        },
        renderer(),
    );
    let mut pref = link.install_sources(false).unwrap();
    let monitor = Monitor::new(Diagnostics::new());
    let (_actions, rx) = mpsc::channel(4);
    let (shutdown, stop) = watch::channel(false);
    let manager = link.clone();
    let driver = tokio::spawn(async move {
        manager
            .run(AirPlayServerShared::new(), monitor, rx, stop)
            .await
    });
    let connect_hu = async || {
        let mut car = TestHu::connect_at(hu_ip).await;
        car.send(HU_PROTOCOL_VERSION, &proto::protocol_version(2, 0))
            .await;
        car.send(HU_STATISTIC_INFO, b"\x22\x0820772104").await;
        car.expect(MODULE_STATUS).await;
        car.send(
            HU_VIDEO_ENCODER_INIT,
            &proto::video_encoder_info(VideoEncoderInfo {
                width: 1280,
                height: 720,
                frame_rate: 30,
            }),
        )
        .await;
        car.expect(VIDEO_ENCODER_INIT_DONE).await;
        car.send(HU_VIDEO_ENCODER_START, &[]).await;
        car.expect(VIDEO_DATA).await;
        car
    };
    timeout(Duration::from_secs(16), async {
        let mut car = connect_hu().await;
        let ip = IP;
        assert!(link.choose(SourceRequest::Connect { ip }).is_err());
        for round in 1..=3 {
            let listeners = Listeners::bind(openlife_tcp::default_addresses(ip.into()))
                .await
                .unwrap();
            link.select_loopback_phone(ip);
            let mut phone = Peer::new(listeners.accept(LIMIT).await.unwrap());
            phone
                .check(HU_PROTOCOL_VERSION, 0, &proto::protocol_version(4, 2))
                .await;
            let answer = phone.challenge().await;
            phone.send(MIC_RECOG_START, 0, &[]).await;
            phone.start(&answer).await;
            car.expect(MIC_RECOG_START).await;
            let idr = vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 1, 0, 0, 0, 1, 0x65, round + 10];
            phone.send(VIDEO_DATA, 91, &idr).await;
            loop {
                let frame = car.expect(VIDEO_DATA).await;
                if frame.body == idr {
                    assert_eq!(frame.timestamp_ms, Some(91));
                    break;
                }
            }
            let delta = [0, 0, 0, 1, 0x41, round];
            for timestamp in [u32::MAX, 0] {
                phone.send(VIDEO_DATA, timestamp, &delta).await;
                let frame = car.expect(VIDEO_DATA).await;
                assert_eq!(frame.body, delta);
                assert_eq!(frame.timestamp_ms, Some(timestamp));
            }
            assert_eq!(link.source_status().unwrap()["phase"], "streaming");
            assert_eq!(*pref.borrow_and_update(), Some(crate::sources::Mode::Carlife));
            let touch = InputEvent::Packed(PackedTouch::new(0, vec![Pointer { id: 3, x: 36, y: 61 }]).unwrap());
            for event in [touch, InputEvent::Key(openlife_md::input::KEY_SEEK_ADD)] {
                car.send(event.service_type(), &event.encode()).await;
                loop {
                    let msg = phone.next().await;
                    if msg.service_type == HU_VIDEO_ENCODER_RESET {
                        continue;
                    }
                    assert_eq!(InputEvent::decode(msg.service_type, &msg.body), Some(event));
                    break;
                }
            }
            if round == 2 {
                drop(car);
                while link.ready() {
                    sleep(Duration::from_millis(5)).await;
                }
                assert_eq!(link.source_status().unwrap()["phase"], "offline");
                while phone.0.recv().await.unwrap().is_some() {}
                car = connect_hu().await;
                assert_eq!(link.source_status().unwrap()["phase"], "discovery");
                assert!(!link.invites());
                assert_eq!(link.source_status().unwrap()["passthrough"], false);
                link.choose(SourceRequest::Cancel {}).unwrap();
                continue;
            }
            if round == 1 {
                link.choose(SourceRequest::Carplay {}).unwrap();
                link.choose(SourceRequest::Standby {}).unwrap();
            } else {
                shutdown.send_replace(true);
            }
            for id in [MIC_RECORD_END, VR_STOP, NAVI_TTS_END, MEDIA_STOP, VR_MODULE_STATUS, MODULE_STATUS] {
                car.expect(id).await;
            }
            if round == 1 {
                while link.source_status().unwrap()["phase"] != "standby" {
                    sleep(Duration::from_millis(5)).await;
                }
                assert!(link.ready());
                assert!(!link.invites());
            }
        }
        driver.await.unwrap().unwrap();
    })
    .await
    .expect("driver should reconnect and complete both releases");
    std::fs::remove_dir_all(dir).unwrap();
}
